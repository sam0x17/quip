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
        self.turn_label("Working", Some(&elapsed), width)
    }

    /// The first interrupt dismisses a focused panel, menu or selection.
    fn interrupt_blocked(&self) -> bool {
        self.menu_shown()
            || self.search.is_some()
            || self.restoring_inputs
            || self.attachments.reading
            || self.agent_panel.focus.is_some()
            || self.focus.is_some()
            || (self.fullscreen
                && (self.editor.selection().is_some() || self.has_visible_transcript_selection()))
    }

    pub(in crate::app) fn cancel_hint(&self) -> String {
        if self.interrupt_blocked() {
            return String::new();
        }
        self.keymap.hints.instruction(AppInterrupt, "cancel")
    }

    pub(super) fn turn_interrupt_hint(&self) -> &str {
        if self.tree.is_some() || self.interrupt_blocked() {
            return "";
        }
        match self.keymap.text(AppInterrupt) {
            "escape" => "esc",
            other => other,
        }
    }

    pub(in crate::app) fn turn_label(
        &self,
        label: &str,
        elapsed: Option<&str>,
        width: u16,
    ) -> String {
        let status = |controls: &str| match (elapsed, controls.is_empty()) {
            (Some(time), false) => format!("{label} ({time} • {controls})"),
            (Some(time), true) => format!("{label} ({time})"),
            (None, false) => format!("{label} ({controls})"),
            (None, true) => label.to_owned(),
        };
        // A dialog can replace the editor while the turn continues behind it.
        if self.dialog_open() || self.search.is_some() || self.restoring_inputs {
            return status("");
        }
        let interrupt = self.turn_interrupt_hint();
        let mut controls = String::new();
        if !interrupt.is_empty() {
            controls = format!("{interrupt} to interrupt");
        }
        let exit = self.keymap.text(AppExit);
        if !self.anonymous.active()
            && self.editor.is_empty()
            && self.attachments.is_empty()
            && !exit.is_empty()
        {
            let separator = if controls.is_empty() { "" } else { ", " };
            let both = status(&format!(
                "{controls}{separator}{exit} to close without stopping"
            ));
            // Leave room for the editor rule, so a hint never moves the draft.
            if both.width() + 8 <= usize::from(width) {
                return both;
            }
        }
        let short = status(&controls);
        if elapsed.is_none() || short.width() + 3 <= usize::from(width) {
            return short;
        }
        status("")
    }

    pub(super) fn background_job_count(&self) -> usize {
        self.mailbox.as_ref().map_or(0, |summary| {
            // Legacy daemons return only the first two previews.
            (summary.running_jobs as usize).max(summary.jobs.len())
        })
    }

    /// Return a decorated top rule when the status fits on the editor.
    /// Modals without an editor and longer statuses need their own rows.
    pub(super) fn layout_progress(
        &self,
        dock: &mut Vec<Line<'static>>,
        progress: Option<(&str, String)>,
        width: u16,
    ) -> Option<Line<'static>> {
        let count = self.background_job_count();
        if count == 0 && progress.is_none() {
            return None;
        }
        let width = usize::from(width);
        let mut line = progress.map(|(spinner, message)| {
            super::super::tree::summary::progress_row(self.spinner(), spinner, message)
        });
        if count > 0 {
            // A turn has its own exit shortcut. Once it finishes the jobs
            // can still be running, and /stop would kill all of them.
            let detach = line.is_none()
                && self.session.is_some()
                && !self.ephemeral
                && !self.anonymous.active()
                && !self.switching
                && !self.dialog_open()
                && !self.interrupt_blocked()
                && self.editor.is_empty()
                && self.attachments.is_empty();
            let full = job_controls(count, detach, width.saturating_sub(1));
            if let Some(row) = &mut line
                && row.width() + 3 + full.width() <= width
            {
                row.spans
                    .push(Span::styled(format!(" · {full}"), role("dim")));
            } else {
                if let Some(row) = line.take() {
                    dock.push(clip_line(row, width));
                }
                dock.push(clip_line(
                    Line::styled(format!(" {full}"), role("dim")),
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

/// Drop whole hints when space is tight. Never show /stop without its scope.
fn job_controls(count: usize, detach: bool, width: usize) -> String {
    let (plural, object) = if count == 1 {
        ("", "it")
    } else {
        ("s", "them")
    };
    let label = format!("{count} background terminal{plural}");
    let full = if detach {
        format!("{label} · /close keeps {object} running · /ps view · /stop ends all")
    } else {
        format!("{label} running · /ps to view · /stop ends all")
    };
    if full.width() <= width {
        return full;
    }
    let mut compact = format!("{count} job{plural}");
    for hint in [
        detach.then_some("/close to detach"),
        Some("/ps"),
        Some("/stop ends all"),
    ]
    .into_iter()
    .flatten()
    {
        if compact.width() + 3 + hint.width() <= width {
            compact.push_str(" · ");
            compact.push_str(hint);
        }
    }
    compact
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
                format!(
                    "Working ({expected} • esc to interrupt, ctrl+d to close without stopping)"
                )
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
        assert_eq!(
            app.working_label(120),
            "Working (5s • esc to interrupt, ctrl+d to close without stopping)"
        );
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
            .layout_progress(&mut dock, Some(("accent", app.working_label(160))), 160)
            .unwrap();
        assert_eq!(rule.width(), 160);
        assert!(dock.is_empty());
        assert!(rule.to_string().contains("Working (0s • esc to interrupt, ctrl+d to close without stopping) · 3 background terminals running · /ps to view · /stop ends all"));
        dock.clear();
        assert!(
            app.layout_progress(&mut dock, Some(("accent", app.working_label(80))), 80)
                .is_none()
        );
        assert!(dock[0].to_string().contains("esc to interrupt"));
        assert!(dock[1].to_string().ends_with("/stop ends all"));
        assert!(dock.iter().all(|row| row.width() <= 80));
        dock.clear();
        app.mailbox.as_mut().unwrap().running_jobs = 1;
        assert!(app.layout_progress(&mut dock, None, 80).is_none());
        assert_eq!(
            dock[0].to_string(),
            " 1 background terminal · /close keeps it running · /ps view · /stop ends all"
        );
        dock.clear();
        app.mailbox = None;
        assert!(app.layout_progress(&mut dock, None, 80).is_none());
        assert!(dock.is_empty());
    }

    #[test]
    fn saved_jobs_explain_detaching_and_never_clip_a_command() {
        let mut app = attached();
        // A legacy summary has only the previews.
        app.mailbox = Some(Box::new(MailboxSummary {
            jobs: vec![quip_types::BackgroundJob {
                id: quip_types::JobId::new(),
                label: "fixture".into(),
                started_at: 1,
            }],
            ..Default::default()
        }));
        let row = |app: &App, width| {
            let mut dock = Vec::new();
            assert!(app.layout_progress(&mut dock, None, width).is_none());
            assert!(dock[0].width() <= usize::from(width));
            dock[0].to_string()
        };
        assert!(row(&app, 80).contains("/close keeps it running"));
        app.mailbox.as_mut().unwrap().running_jobs = 3;
        for width in [80, 100, 120] {
            let text = row(&app, width);
            assert_eq!(
                text,
                " 3 background terminals · /close keeps them running · /ps view · /stop ends all"
            );
        }
        for width in 1..=120 {
            let text = row(&app, width);
            for word in text.split_whitespace().filter(|word| word.starts_with('/')) {
                assert!(
                    matches!(word, "/close" | "/ps" | "/stop"),
                    "{width}: {text}"
                );
            }
            if text.contains("/stop") {
                assert!(text.ends_with("/stop ends all"), "{width}: {text}");
            }
        }
        assert!(row(&app, 40).contains("/close to detach"));
        app.editor.set_text("unsent").unwrap();
        assert!(!row(&app, 80).contains("/close"));
        app.editor.clear();
        app.ephemeral = true;
        assert!(!row(&app, 80).contains("/close"));
        app.ephemeral = false;
        app.anonymous.id = Some(app.session.as_ref().unwrap().id);
        assert!(!row(&app, 80).contains("/close"));
    }

    #[test]
    fn detach_hint_returns_after_a_queue_without_attachments_is_restored() {
        let mut app = attached();
        let branch = app.branch.as_ref().unwrap().id;
        app.restore_after_pause(branch, vec![]);
        assert!(app.working_label(100).contains("ctrl+d to close"));
        let item = quip_types::QueuedInput {
            id: quip_types::NodeId::new(),
            kind: quip_types::QueuedInputKind::Steering,
            text: "queued message".into(),
            expanded: None,
            attachments: vec![],
        };
        app.restore_after_pause(branch, vec![item]);
        assert!(!app.working_label(100).contains("to close"));
        app.editor.clear();
        assert!(app.working_label(100).contains("ctrl+d to close"));
    }

    #[test]
    fn detach_hint_follows_the_local_keymap_and_only_appears_when_available() {
        let mut app = attached();
        let mac = crate::keymap::Platform {
            darwin: true,
            ..Default::default()
        };
        app.set_keymap(crate::keymap::Keymap::defaults(mac));
        assert_eq!(
            app.working_label(80),
            "Working (0s • esc to interrupt, ctrl+d to close without stopping)"
        );
        assert_eq!(app.working_label(48), "Working (0s • esc to interrupt)");
        app.editor.set_text("draft").unwrap();
        assert!(!app.working_label(100).contains("to close"));
        app.editor.set_text("").unwrap();
        app.set_keymap(crate::keymap::Keymap::test_bindings(&[(AppExit, "f2")]));
        assert!(
            app.working_label(100)
                .contains("f2 to close without stopping")
        );
        app.set_keymap(crate::keymap::Keymap::test_bindings(&[(AppExit, "")]));
        assert!(!app.working_label(100).contains("to close"));
    }

    #[test]
    fn restored_bang_uses_the_prompt_border() {
        let mut app = attached();
        let ordinary = app.border_style();
        app.editor
            .set_draft("  !example", Some(crate::editor::QueuedText::Literal))
            .unwrap();
        assert_eq!(app.border_style(), ordinary);
        app.editor.set_text("  !example").unwrap();
        assert_eq!(app.border_style(), role("bashMode"));
    }
}
