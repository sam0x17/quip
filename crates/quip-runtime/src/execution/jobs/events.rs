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
                break;
            }
            line.push(ch);
        }
        let normalized = line != output;
        self.bytes.clear();
        self.clipped = false;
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

pub(super) struct Events {
    input: Arc<std::fs::File>,
    label: String,
    secrets: Arc<SecretRedactor>,
    lines: Lines,
    count: u32,
}

impl Events {
    pub(super) fn new(
        input: Arc<std::fs::File>,
        label: String,
        secrets: Arc<SecretRedactor>,
    ) -> Self {
        Self {
            input,
            label,
            secrets,
            lines: Lines::default(),
            count: 0,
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
        let line = line.to_owned();
        if let Ok(true) = jobs
            .journal
            .call(move |store| store.monitor_event(job, offset, &label, &line, crate::now_ms()))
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
