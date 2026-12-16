//! The active attempt and this chat's detached shell commands.
use super::*;

impl App {
    pub(in crate::app) fn elapsed_label(seconds: u64) -> String {
        match seconds {
            0..60 => format!("{seconds}s"),
            60..3600 => format!("{}m {:02}s", seconds / 60, seconds % 60),
            _ => format!(
                "{}h {:02}m {:02}s",
                seconds / 3600,
                seconds / 60 % 60,
                seconds % 60
            ),
        }
    }

    pub(super) fn working_label(&self, width: u16) -> String {
        let since = self
            .run
            .as_ref()
            .and_then(|run| run.attempt_started_at)
            .or(self.run_seen_at);
        let seconds = since.map_or(0, |start| self.clock.now_ms().saturating_sub(start) / 1000);
        let elapsed = Self::elapsed_label(seconds);
        let key = match self.keymap.text(AppInterrupt) {
            "escape" => "esc",
            other => other,
        };
        let available = usize::from(width.saturating_sub(3));
        if !key.is_empty() {
            let full = format!("Working ({elapsed} • {key} to interrupt)");
            if full.width() <= available {
                return full;
            }
        }
        format!("Working ({elapsed})")
    }

    /// Return a decorated top rule when the status fits on the editor.
    /// Modals without an editor and longer statuses need their own rows.
    pub(super) fn layout_progress(
        &self,
        dock: &mut Vec<Line<'static>>,
        progress: Option<(&str, String)>,
        width: u16,
    ) -> Option<Line<'static>> {
        let count = self.mailbox.as_ref().map_or(0, |summary| {
            // Legacy daemons return only the first two previews.
            (summary.running_jobs as usize).max(summary.jobs.len())
        });
        if count == 0 && progress.is_none() {
            return None;
        }
        let width = usize::from(width);
        let mut line = progress.map(|(spinner, message)| {
            super::super::tree::summary::progress_row(self.spinner(), spinner, message)
        });
        if count > 0 {
            let plural = if count == 1 { "" } else { "s" };
            let label = format!("{count} background terminal{plural} running");
            let full = format!("{label} · /ps to view · /stop to close");
            let compact = format!("{count} terminal{plural} · /ps · /stop");
            if let Some(row) = &mut line
                && row.width() + 3 + full.width() <= width
            {
                row.spans
                    .push(Span::styled(format!(" · {full}"), role("dim")));
            } else {
                if let Some(row) = line.take() {
                    dock.push(clip_line(row, width));
                }
                let text = if full.width() < width { full } else { compact };
                dock.push(clip_line(
                    Line::styled(format!(" {text}"), role("dim")),
                    width,
                ));
                dock.push(Line::raw(""));
                return None;
            }
        }
        let mut row = line?;
        // The spinner already starts with a space. Leave two strokes
        // on each side and one space between the message and the rule.
        let used = row.width() + 3;
        if !self.mcp.is_open() && self.reload.is_none() && used + 2 <= width {
            let style = self.border_style();
            row.spans.insert(0, Span::styled("──", style));
            row.spans.push(Span::styled(
                format!(" {}", "─".repeat(width - used)),
                style,
            ));
            return Some(row);
        }
        dock.push(clip_line(row, width));
        dock.push(Line::raw(""));
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::{attached, running};
    use crate::network::Update;
    use quip_types::MailboxSummary;

    #[test]
    fn working_uses_the_editor_rule_without_moving_the_draft() {
        for (width, height) in [(80, 24), (120, 40)] {
            let mut app = attached();
            app.editor.set_text("next question").unwrap();
            let idle = app.surface(width, height);
            let run = running(&app);
            app.update(Update::Run(Some(run)));
            let live = app.surface(width, height);
            assert_eq!(live.cursor, idle.cursor);
            assert_eq!(live.dock.len(), idle.dock.len());
            let editor = usize::from(live.cursor.unwrap().1);
            assert_eq!(live.dock[editor], idle.dock[editor]);
            assert!(live.dock[editor].to_string().contains("next question"));
            let upper = &live.dock[editor - 1];
            assert_eq!(upper.width(), usize::from(width));
            assert!(upper.to_string().starts_with("── "));
            assert!(
                upper
                    .to_string()
                    .contains(" Working (0s • esc to interrupt) ─")
            );
            assert_eq!(live.dock[editor + 1], idle.dock[editor + 1]);
        }
    }

    #[test]
    fn a_narrow_rule_falls_back_without_clipping_the_interrupt_hint() {
        let app = attached();
        let mut dock = Vec::new();
        let label = app.working_label(34);
        assert!(label.contains("esc to interrupt"));
        let width = u16::try_from(label.width() + 3).unwrap();
        let message = || Some(("accent", label.clone()));
        assert!(app.layout_progress(&mut dock, message(), width).is_none());
        assert!(dock[0].to_string().ends_with(&label));
        assert_eq!(dock[1].width(), 0);
        dock.clear();
        let rule = app
            .layout_progress(&mut dock, message(), width + 5)
            .unwrap();
        assert_eq!(rule.width(), usize::from(width + 5));
        assert!(rule.to_string().ends_with(" ──"));
        assert!(dock.is_empty());
    }

    #[test]
    fn elapsed_follows_the_attempt_through_waits_and_reattach() {
        let mut app = attached();
        let mut run = running(&app);
        run.attempt_started_at = Some(1_000);
        for (now_ms, expected) in [
            (500, "0s"),
            (60_999, "59s"),
            (61_000, "1m 00s"),
            (3_604_000, "1h 00m 03s"),
            (103_564_000, "28h 46m 03s"),
        ] {
            app.clock = Clock::Fixed {
                since_start: Duration::ZERO,
                now_ms,
            };
            app.update(Update::Run(Some(run.clone())));
            assert_eq!(
                app.working_label(120),
                format!("Working ({expected} • esc to interrupt)")
            );
            run.state = RunState::Waiting;
        }
        assert_eq!(app.working_label(30), "Working (28h 46m 03s)");
        run.attempt_started_at = None;
        run.epoch += 1;
        app.update(Update::Run(Some(run.clone())));
        app.clock = Clock::Fixed {
            since_start: Duration::ZERO,
            now_ms: 103_569_000,
        };
        app.update(Update::Run(Some(run)));
        assert_eq!(app.working_label(120), "Working (5s • esc to interrupt)");
    }

    #[test]
    fn controls_wrap_as_a_unit_and_outlive_the_turn_but_not_the_jobs() {
        let mut app = attached();
        app.mailbox = Some(Box::new(MailboxSummary {
            running_jobs: 3,
            ..Default::default()
        }));
        let mut dock = Vec::new();
        let rule = app
            .layout_progress(&mut dock, Some(("accent", app.working_label(120))), 120)
            .unwrap();
        assert_eq!(rule.width(), 120);
        assert!(dock.is_empty());
        assert!(rule.to_string().contains("Working (0s • esc to interrupt) · 3 background terminals running · /ps to view · /stop to close"));
        dock.clear();
        assert!(
            app.layout_progress(&mut dock, Some(("accent", app.working_label(80))), 80)
                .is_none()
        );
        assert!(dock[0].to_string().contains("esc to interrupt"));
        assert!(dock[1].to_string().ends_with("/stop to close"));
        assert!(dock.iter().all(|row| row.width() <= 80));
        dock.clear();
        app.mailbox.as_mut().unwrap().running_jobs = 1;
        assert!(app.layout_progress(&mut dock, None, 80).is_none());
        assert_eq!(
            dock[0].to_string(),
            " 1 background terminal running · /ps to view · /stop to close"
        );
        dock.clear();
        app.mailbox = None;
        assert!(app.layout_progress(&mut dock, None, 80).is_none());
        assert!(dock.is_empty());
    }
}
