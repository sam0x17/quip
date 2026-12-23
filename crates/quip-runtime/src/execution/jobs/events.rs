//! Forward complete lines of a bounded monitor without taking the model slot.
//! A second reader on the original private spool never consumes output or
//! participates in the spooler's lock. Keep only one bounded excerpt in memory.
use super::*;
use std::{io, os::unix::fs::FileExt};

const LINE_BYTES: usize = 2048;
const EVENT_BUDGET: u32 = 120;
const PER_READ: usize = 32 * 1024;

#[derive(Default)]
struct Lines {
    offset: u64,
    bytes: Vec<u8>,
    clipped: bool,
    omitted_text: bool,
}

impl Lines {
    fn push(&mut self, byte: u8) -> bool {
        self.offset += 1;
        if byte == b'\n' {
            return true;
        }
        if self.bytes.len() < LINE_BYTES {
            self.bytes.push(byte);
        } else {
            self.clipped = true;
            self.omitted_text |= !byte.is_ascii_whitespace() && !byte.is_ascii_control();
        }
        false
    }

    fn take(&mut self, secrets: &SecretRedactor, unfinished: bool) -> String {
        let input = String::from_utf8_lossy(&self.bytes);
        // A delimiter can itself occur inside a credential. Filter before
        // removing controls or cutting a label for presentation.
        let output = secrets.redact_line(&input);
        let mut line = String::new();
        let mut shortened = self.clipped || unfinished;
        for ch in output.chars() {
            let ch = if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                ch
            };
            if line.len() + ch.len_utf8() > LINE_BYTES - '…'.len_utf8() {
                shortened = true;
                // The ellipsis can displace the first visible character
                // even when the whole input fit in the read buffer.
                if line.trim().is_empty() {
                    self.omitted_text |= output
                        .chars()
                        .any(|c| !c.is_whitespace() && !c.is_control());
                }
                break;
            }
            line.push(ch);
        }
        let normalized = line != output;
        self.bytes.clear();
        self.clipped = false;
        // Avoid cutting into an unknown credential after a long stretch
        // of padding. Retain the event without exposing the omitted bytes.
        if std::mem::take(&mut self.omitted_text) && line.trim().is_empty() {
            return "Reading beyond preview limit. See saved output when the monitor ends.".into();
        }
        // Replacing a control with a space may itself form a known value.
        if normalized {
            let checked = secrets.redact_line(&line);
            if checked != line {
                return "<redacted>".into();
            }
        }
        if shortened && !line.trim().is_empty() {
            line.push('…');
        }
        line
    }
}

/// Compare only filtered, bounded readings from the same job. The first
/// healthy sample establishes the baseline. The original line, including
/// any receipt clock, always reaches the transcript.
#[derive(Default)]
struct Changes {
    previous: Option<String>,
    failure: Option<String>,
}

impl Changes {
    fn alert(&mut self, line: &str) -> bool {
        let sample = without_clock(line);
        // An unsuccessful scheduled command can emit both an ordinary
        // sample and a process failure. Compare those independently.
        if sample.starts_with("Monitor check failed (") {
            if self.failure.as_deref() == Some(sample) {
                return false;
            }
            self.failure = Some(sample.to_owned());
            return true;
        }
        if sample == "Monitor command exited successfully after a failure." {
            return self.failure.take().is_some();
        }
        let alert = match &self.previous {
            Some(previous) => previous != sample,
            None => problem(sample),
        };
        if self.previous.as_deref() != Some(sample) {
            self.previous = Some(sample.to_owned());
        }
        alert
    }
}

// A producer may include its own UTC minute as in "02:55Z 23/23".
// Skip only a valid leading clock with a value after it.
fn without_clock(line: &str) -> &str {
    let Some((clock, sample)) = line.split_once(char::is_whitespace) else {
        return line;
    };
    if matches!(
        clock.as_bytes(),
        [
            b'0'..=b'2',
            b'0'..=b'9',
            b':',
            b'0'..=b'5',
            b'0'..=b'9',
            b'Z'
        ]
    ) && &clock[..2] < "24"
        && !sample.trim().is_empty()
    {
        sample.trim_start()
    } else {
        line
    }
}

fn problem(sample: &str) -> bool {
    // A marker covers application-specific problems even on the first tick.
    if sample.starts_with('!') || sample.starts_with("Reading beyond preview limit.") {
        return true;
    }
    let word = sample
        .split([' ', ':', '[', ']'])
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    [
        "error",
        "failed",
        "fatal",
        "critical",
        "warning",
        "unhealthy",
        "down",
        "degraded",
        "timeout",
    ]
    .iter()
    .any(|marker| word.eq_ignore_ascii_case(marker))
}

pub(super) struct Events {
    input: Arc<std::fs::File>,
    label: String,
    secrets: Arc<SecretRedactor>,
    lines: Lines,
    count: u32,
    changes: Option<Changes>,
}

impl Events {
    pub(super) fn new(
        input: Arc<std::fs::File>,
        label: String,
        secrets: Arc<SecretRedactor>,
        report_each: bool,
    ) -> Self {
        Self {
            input,
            label,
            secrets,
            lines: Lines::default(),
            count: 0,
            changes: (!report_each).then(Changes::default),
        }
    }

    /// Return false when the monitor has to stop. Never wait for the model.
    async fn send(&mut self, jobs: &JobMonitor, job: JobId, unfinished: bool) -> bool {
        let text = self.lines.take(&self.secrets, unfinished);
        let line = text.trim();
        if line.is_empty() {
            return true;
        }
        let label = self.label.clone();
        let offset = self.lines.offset;
        let wake = self.changes.as_mut().is_none_or(|c| c.alert(line));
        let line = line.to_owned();
        if let Ok(true) = jobs
            .journal
            .call(move |store| {
                let now = crate::now_ms();
                if wake {
                    store.monitor_event(job, offset, &label, &line, now)
                } else {
                    store.quiet_monitor_event(job, offset, &label, &line, now)
                }
            })
            .await
        {
            jobs.signal.notify_one();
            self.count += 1;
            self.count < EVENT_BUDGET
        } else {
            false
        }
    }

    // The reader owns its own cursor. Never follow a path a second time.
    async fn drain(
        &mut self,
        jobs: &JobMonitor,
        job: JobId,
        end: Option<&JobEnd>,
        kill: &Cancellation,
        release: &Cancellation,
    ) -> io::Result<bool> {
        let mut buffer = vec![0; PER_READ];
        loop {
            let n = self.input.read_at(&mut buffer, self.lines.offset)?;
            if n == 0 {
                return if let Some(end) = end
                    && !self.lines.bytes.is_empty()
                {
                    Ok(self
                        .send(
                            jobs,
                            job,
                            end.timed_out || end.killed || !end.notes.is_empty(),
                        )
                        .await)
                } else {
                    Ok(true)
                };
            }
            for &byte in &buffer[..n] {
                if self.lines.push(byte) {
                    if kill.is_cancelled() || release.is_cancelled() {
                        return Ok(true);
                    }
                    if !self.lines.bytes.is_empty() && !self.send(jobs, job, false).await {
                        return Ok(false);
                    }
                }
            }
            if end.is_none() || kill.is_cancelled() || release.is_cancelled() {
                return Ok(true);
            }
            tokio::task::yield_now().await;
        }
    }

    pub(super) async fn follow(
        mut self,
        jobs: &JobMonitor,
        job: JobId,
        kill: &Cancellation,
        release: &Cancellation,
        task: &mut JoinHandle<Option<JobEnd>>,
    ) -> std::result::Result<Option<JobEnd>, tokio::task::JoinError> {
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut limited = false;
        let mut result = loop {
            tokio::select! {
                biased;
                result = &mut *task => break result,
                _ = release.cancelled() => return task.await,
                _ = kill.cancelled() => return task.await,
                _ = tick.tick() => {
                    if !matches!(self.drain(jobs, job, None, kill, release).await, Ok(true)) {
                        limited = true;
                        kill.cancel();
                        break task.await;
                    }
                }
            }
        };
        if let Ok(Some(end)) = &mut result
            && !release.is_cancelled()
            && (limited
                || (!kill.is_cancelled()
                    && !matches!(
                        self.drain(jobs, job, Some(end), kill, release).await,
                        Ok(true)
                    )))
        {
            end.notes.push(if self.count >= EVENT_BUDGET {
                format!("Monitor stopped at its limit of {EVENT_BUDGET} events.")
            } else {
                "Monitor stopped because Quip could not deliver an event.".into()
            });
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_monitor_alerts_on_changes_and_recovery_without_repeating_the_same_problem() {
        let mut changes = Changes::default();
        assert!(!changes.alert("02:55Z 23/23"));
        assert!(!changes.alert("02:56Z  23/23"));
        assert!(changes.alert("02:57Z ! 22/23"));
        assert!(!changes.alert("02:58Z ! 22/23"));
        assert!(changes.alert("23/23"));
        assert!(!changes.alert("23/23"));
        assert!(changes.alert("24/24"));
        assert!(changes.alert("24:01Z 24/24"));
        assert_eq!(without_clock("12:61Z ok"), "12:61Z ok");
        assert_eq!(without_clock("12:34Z"), "12:34Z");
    }

    #[test]
    fn repeated_diagnostics_and_exit_codes_only_alert_on_change() {
        let mut changes = Changes::default();
        for first in [true, false] {
            assert_eq!(changes.alert("! offline"), first);
            assert_eq!(
                changes.alert("Monitor check failed (exit status: 1)"),
                first
            );
        }
        assert!(changes.alert("Monitor command exited successfully after a failure."));
        assert!(changes.alert("Monitor check failed (exit status: 1)"));
        assert!(changes.alert("ok"));
        assert!(!changes.alert("ok"));
    }

    #[test]
    fn a_first_problem_wakes_even_without_a_previous_sample() {
        for sample in [
            "! quota low",
            "Monitor check failed (exit status: 1)",
            "ERROR: no reply",
            "23:59Z [failed]",
        ] {
            assert!(Changes::default().alert(sample), "{sample}");
        }
        assert!(!Changes::default().alert("errors=0"));
    }

    fn feed(lines: &mut Lines, bytes: &[u8], secrets: &SecretRedactor) -> Vec<(u64, String)> {
        let mut out = Vec::new();
        for &byte in bytes {
            if lines.push(byte) {
                let text = lines.take(secrets, false);
                if !text.trim().is_empty() {
                    out.push((lines.offset, text.trim().to_owned()));
                }
            }
        }
        out
    }

    #[test]
    fn readings_survive_partial_writes_and_repeat_at_distinct_offsets() {
        let mut buffer = Lines::default();
        let secrets = SecretRedactor::default();
        assert!(feed(&mut buffer, b"\n \t\n2", &secrets).is_empty());
        let events = feed(&mut buffer, b"3/23\r\n23/23\n", &secrets);
        assert_eq!(events, [(11, "23/23".to_owned()), (17, "23/23".to_owned())]);
        feed(&mut buffer, b"done", &secrets);
        assert_eq!(buffer.take(&secrets, false), "done");
    }

    #[test]
    fn a_reading_after_a_full_line_of_padding_still_generates_one_observation() {
        let mut buffer = Lines::default();
        let secrets = SecretRedactor::default();
        let spaces = vec![b' '; LINE_BYTES * 2];
        assert!(feed(&mut buffer, &spaces, &secrets).is_empty());
        assert!(feed(&mut buffer, b"\t\r\n", &secrets).is_empty());
        assert!(feed(&mut buffer, &spaces, &secrets).is_empty());
        let events = feed(&mut buffer, b"7/7\n\nnormal\n", &secrets);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].0, (2 * spaces.len() + 7) as u64);
        assert!(events[0].1.starts_with("Reading beyond preview limit"));
        assert!(!events[0].1.contains("7/7"));
        assert_eq!(events[1].1, "normal");
    }

    #[test]
    fn a_reading_in_the_space_reserved_for_the_ellipsis_is_not_lost() {
        let mut buffer = Lines::default();
        let secrets = SecretRedactor::default();
        let padding = " ".repeat(LINE_BYTES - '…'.len_utf8());
        for tail in ["7/7", "  7", "✓"] {
            let input = format!("{padding}{tail}\n");
            let events = feed(&mut buffer, input.as_bytes(), &secrets);
            assert_eq!(events.len(), 1);
            assert!(events[0].1.starts_with("Reading beyond preview limit"));
        }
        let blank = format!("{padding} \t\r\n");
        assert!(feed(&mut buffer, blank.as_bytes(), &secrets).is_empty());
    }

    #[test]
    fn reading_fragments_and_replaced_controls_cannot_reconstruct_secrets() {
        let mut buffer = Lines::default();
        let secrets = SecretRedactor::new(
            [
                ("EXAMPLE_TOKEN", "abc\nq\n12"),
                ("OTHER_API_KEY", "check value"),
            ],
            &Default::default(),
        );
        assert!(feed(&mut buffer, b"prefix a", &secrets).is_empty());
        let events = feed(&mut buffer, b"bc\nq\n12 suffix\ncheck\tvalue\n", &secrets);
        assert_eq!(events.len(), 4);
        assert!(events.iter().all(|(_, line)| line == "<redacted>"));
    }

    #[test]
    fn readings_are_single_line_bounded_and_filtered_before_clipping() {
        let mut buffer = Lines::default();
        let secrets = SecretRedactor::new(
            [("FIXTURE_API_TOKEN", "sample-key-123456789")],
            &Default::default(),
        );
        let events = feed(
            &mut buffer,
            "ok\u{2028}sample-key-123456789\u{1b}\n".as_bytes(),
            &secrets,
        );
        assert_eq!(events[0].1, "ok <redacted:FIXTURE_API_TOKEN>");
        let chunk = "z".repeat(LINE_BYTES - 10) + "sample-key-123456789";
        assert!(feed(&mut buffer, chunk.as_bytes(), &secrets).is_empty());
        assert_eq!(buffer.bytes.len(), LINE_BYTES);
        let events = feed(&mut buffer, b"\nhealthy\n", &secrets);
        assert!(events[0].1.len() <= LINE_BYTES);
        assert!(events[0].1.ends_with('…'));
        assert!(!events[0].1.contains("sample"));
        assert_eq!(events[1].1, "healthy");
    }
}
