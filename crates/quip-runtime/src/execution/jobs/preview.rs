//! Terminal-only output, read on demand without consuming the job's capture.
use super::{Arc, Detached, JobMonitor, SecretRedactor};
use quip_types::{BackgroundJob, SessionId};
use std::os::unix::fs::FileExt;

pub(super) struct Preview {
    read: Box<dyn Fn() -> (Vec<u8>, bool) + Send + Sync>,
    secrets: Arc<SecretRedactor>,
}

impl Preview {
    pub(super) fn new(job: &mut Detached, secrets: Arc<SecretRedactor>) -> Arc<Self> {
        let read: Box<dyn Fn() -> (Vec<u8>, bool) + Send + Sync> = match job {
            Detached::Spooled(job) => {
                let file = job.monitor_reader();
                Box::new(move || {
                    let Ok(meta) = file.metadata() else {
                        return Default::default();
                    };
                    let offset = meta.len().saturating_sub(8192);
                    let mut bytes = vec![0; (meta.len() - offset) as usize];
                    if file.read_exact_at(&mut bytes, offset).is_err() {
                        return Default::default();
                    }
                    (bytes, offset > 0)
                })
            }
            Detached::Piped(job) => Box::new(job.watch_tail()),
        };
        Arc::new(Self { read, secrets })
    }

    fn lines(&self) -> Vec<String> {
        let (bytes, cut) = (self.read)();
        if bytes.is_empty() || bytes.contains(&0) {
            return Vec::new();
        }
        let text = String::from_utf8_lossy(&bytes);
        let safe = self.secrets.redact_excerpt(&text, cut, true);
        let plain = terminal_lines(&safe);
        // Adjacent visible fragments can form another protected value after
        // a colour change or a carriage-return rewrite.
        let safe = self.secrets.redact_excerpt(&plain, cut, true);
        let mut lines: Vec<_> = safe
            .lines()
            .rev()
            .map(str::trim_end)
            .filter(|line| !line.is_empty())
            .take(12)
            .map(|line| line.chars().take(256).collect())
            .collect();
        lines.reverse();
        lines
    }
}

impl JobMonitor {
    pub(in crate::execution) async fn add_previews(
        &self,
        session: SessionId,
        rows: &mut [BackgroundJob],
    ) {
        if rows.is_empty() {
            return;
        }
        let readers: Vec<_> = {
            let jobs = self.jobs.lock().expect("job table");
            rows.iter()
                .enumerate()
                .filter_map(|(index, row)| {
                    let job = jobs.get(&row.id)?;
                    if job.session != session {
                        return None;
                    }
                    Some((index, job.live.as_ref()?.preview.clone()?))
                })
                .collect()
        };
        if readers.is_empty() {
            return;
        }
        // Neither the table lock nor the store worker spans any file I/O.
        if let Ok(previews) = tokio::task::spawn_blocking(move || {
            readers
                .into_iter()
                .map(|(i, preview)| (i, preview.lines()))
                .collect::<Vec<_>>()
        })
        .await
        {
            for (i, lines) in previews {
                rows[i].last_line = lines.last().cloned();
                rows[i].recent_lines = lines;
            }
        }
    }
}

// Shell output is untrusted. Treat CR progress updates as replacements,
// preserve CRLF, and discard escape sequences including OSC hyperlinks.
fn terminal_lines(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut start = 0;
    let mut rewrite = false;
    while let Some(ch) = chars.next() {
        match ch {
            '\x1b' => match chars.next() {
                Some('[') => {
                    chars.by_ref().find(|c| ('@'..='~').contains(c));
                }
                Some(']' | 'P' | '^' | '_' | 'X') => {
                    while let Some(c) = chars.next() {
                        if c == '\x07' || (c == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            },
            '\n' => {
                output.push(ch);
                start = output.len();
                rewrite = false;
            }
            '\r' => rewrite = true,
            '\x08' if output.len() > start => {
                output.pop();
            }
            '\t' => output.push(' '),
            '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => {}
            c if c.is_control() => {}
            c => {
                if rewrite {
                    output.truncate(start);
                    rewrite = false;
                }
                output.push(c);
            }
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_output_replaces_carriage_returns_and_strips_terminal_commands() {
        let output = terminal_lines(
            "start\r\n\x1b[1mold 9%\r\x1b[KCompiling quip\x1b[0m\n\x1b]8;;file:///tmp/test\x1b\\visible\x1b]8;;\x07\u{202e}\r",
        );
        assert_eq!(output, "start\nCompiling quip\nvisible");
    }

    #[test]
    fn live_job_output_filters_before_clipping_and_bounds_the_preview() {
        let value = "private-fixture-token";
        let secrets = SecretRedactor::new([("JOB_API_TOKEN", value)], &Default::default());
        let preview = Preview {
            read: Box::new(move || {
                (
                    format!(
                        "{}{}\nprivate-\x1b[32mfixture-token\n{value}\nCompiling example",
                        "line\n".repeat(20),
                        "🎶".repeat(500)
                    )
                    .into_bytes(),
                    true,
                )
            }),
            secrets: Arc::new(secrets),
        };
        let lines = preview.lines();
        assert_eq!(lines.len(), 12);
        assert!(
            lines
                .iter()
                .all(|l| l.chars().count() <= 256 && !l.contains("fixture"))
        );
        assert_eq!(lines.last().unwrap(), "Compiling example");
    }
}
