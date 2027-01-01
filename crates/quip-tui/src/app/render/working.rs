//! The active attempt and this chat's detached shell commands.
use super::*;
use quip_types::{MonitorProgress, models::human_duration};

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
        // Manual summaries take priority over the editor's paste key.
        if self.compaction.is_some() || self.branch_summary_working() {
            return self.keymap.hints.instruction(AppInterrupt, "cancel");
        }
        match self.chat_interrupt() {
            "" => String::new(),
            key => format!(" ({key} to cancel)"),
        }
    }

    pub(super) const STEER_NOW: &str = "interrupt and send now";

    fn chat_hints(&self) -> &crate::keymap::ChatHints {
        self.keymap.chat_hints(
            self.fullscreen,
            self.connection.is_some() && self.ssh_keybindings.is_some(),
            self.switching,
        )
    }

    fn chat_interrupt(&self) -> &str {
        if self.tree.is_some()
            || self.saved.open()
            || self.stream.open()
            || self.interrupt_blocked()
        {
            return "";
        }
        &self.chat_hints().interrupt
    }

    pub(super) fn turn_interrupt_hint(&self) -> &str {
        match self.chat_interrupt() {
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
            let action = if self.can_steer_now() {
                Self::STEER_NOW
            } else {
                "interrupt"
            };
            controls = format!("{interrupt} to {action}");
        }
        let exit = &self.chat_hints().exit;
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
            let compact = status(&format!("{controls}{separator}{exit} to detach"));
            if compact.width() + 8 <= usize::from(width) {
                return compact;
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

    fn monitor(&self) -> Option<&MonitorProgress> {
        self.mailbox
            .as_ref()?
            .monitor
            .as_ref()
            .filter(|monitor| monitor.count > 0)
    }

    /// Share the timer clock. A monitor alone never puts the editor into
    /// working mode or starts animation, network requests or model turns.
    pub(in crate::app) fn refresh_monitor_clock(&self) -> bool {
        self.screen == Screen::Chat
            && !self.is_working()
            && !self.switching
            && !self.dialog_open()
            && self.connection.is_none()
            && self
                .monitor()
                .is_some_and(|monitor| self.clock.now_ms() < monitor.timeout_at)
    }

    /// Return a decorated top rule when the status fits on the editor.
    /// Modals without an editor and longer statuses need their own rows.
    pub(super) fn layout_progress(
        &self,
        dock: &mut Vec<Line<'static>>,
        progress: Option<(&str, String)>,
        width: u16,
        rule_width: u16,
    ) -> Option<Line<'static>> {
        let monitor = self.monitor();
        let count = self
            .background_job_count()
            .max(monitor.map_or(0, |m| m.count as usize));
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
            if let Some(monitor) = monitor {
                // Keep the row stable while the countdown changes digits.
                // A concurrent turn keeps its own controls on the editor rule.
                let text = monitor_controls(
                    monitor,
                    count - monitor.count as usize,
                    self.connection.is_none().then(|| self.clock.now_ms()),
                    detach,
                    width.saturating_sub(3),
                );
                let row = Line::from(vec![
                    Span::styled(" ● ", role("accent")),
                    Span::styled(text, role("dim")),
                ]);
                dock.push(clip_line(row, width));
            } else {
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
        }
        let mut row = line?;
        // The spinner already starts with a space. Leave two strokes
        // on each side and one space between the message and the rule.
        let used = row.width() + 3;
        // Standalone activity rows can use every column. Only the line
        // embedded in the editor border shares space with the logo.
        let beside_logo = usize::from(rule_width) < width;
        let rule_width = usize::from(rule_width);
        if !self.mcp.is_open() && self.reload.is_none() && used + 2 <= rule_width {
            let style = self.input_border(beside_logo);
            row.spans.insert(0, Span::styled("──", style));
            row.spans.push(Span::styled(
                format!(" {}", "─".repeat(rule_width - used)),
                style,
            ));
            return Some(row);
        }
        dock.push(clip_line(row, width));
        dock.push(Line::raw(""));
        None
    }
}

/// A scheduled tick is an estimate. The command can skip a slot if it is
/// still busy. Only the age of a received reading indicates actual output.
fn monitor_controls(
    monitor: &MonitorProgress,
    other_jobs: usize,
    now: Option<u64>,
    detach: bool,
    width: usize,
) -> String {
    let Some(now) = now else {
        return truncate("Monitor status unavailable", width, "…");
    };
    let name = if monitor.count > 1 {
        format!("{} monitors", monitor.count)
    } else {
        "Monitoring".into()
    };
    let jobs = if other_jobs > 0 {
        let plural = if other_jobs == 1 { "" } else { "s" };
        format!(" + {other_jobs} job{plural}")
    } else {
        String::new()
    };
    let id = if monitor.count > 1 {
        format!(" · {}", agents::short(monitor.job))
    } else {
        String::new()
    };
    let (last, next) = monitor_timing(monitor, now);
    let mut status = format!("{name}{jobs}{id} · {last} · {next}");
    if status.width() > width {
        let brief = next.replace(" in ", " ");
        let short = last.strip_prefix("last ").unwrap_or(&last);
        // A wide job count or a clipped ID can otherwise hide the clock
        // entirely. Keep the selected ID intact while there is room.
        status = [
            format!("{name}{jobs}{id} · {short} · {brief}"),
            format!("{name}{jobs}{id} · {brief}"),
            format!("{name}{id} · {brief}"),
        ]
        .into_iter()
        .find(|text| text.width() <= width)
        .unwrap_or_else(|| truncate(&format!("{name} · {brief}"), width, "…"));
    }
    for hint in [
        Some("/ps"),
        detach.then_some("/close to detach"),
        Some("/stop ends all"),
    ]
    .into_iter()
    .flatten()
    {
        if status.width() + 3 + hint.width() <= width {
            status.push_str(" · ");
            status.push_str(hint);
        }
    }
    status
}

fn monitor_timing(monitor: &MonitorProgress, now: u64) -> (String, String) {
    if now < monitor.started_at || monitor.last_reading_at.is_some_and(|at| at > now) {
        return ("clock mismatch".into(), "timing unavailable".into());
    }
    let left = monitor.timeout_at.saturating_sub(now);
    if left == 0 {
        return ("time elapsed".into(), "awaiting completion".into());
    }
    let last = monitor.last_reading_at.map_or_else(
        || "waiting for output".to_owned(),
        |at| format!("last {} ago", human_duration((now - at) / 1000)),
    );
    let countdown = |ms: u64| human_duration(ms.div_ceil(1000));
    let next = if monitor.every_seconds == Some(0) {
        "timing unavailable".into()
    } else if let Some(seconds) = monitor.every_seconds {
        let period = u64::from(seconds) * 1000;
        let due = period - (now - monitor.started_at) % period;
        if due < left {
            format!("next in {}", countdown(due))
        } else {
            format!("ends in {}", countdown(left))
        }
    } else {
        format!("stream · {} left", countdown(left))
    };
    (last, next)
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

    fn monitor() -> MonitorProgress {
        MonitorProgress {
            job: quip_types::JobId::new(),
            count: 1,
            started_at: 1_000,
            timeout_at: 181_000,
            every_seconds: Some(60),
            last_reading_at: Some(3_000),
        }
    }

    #[test]
    fn monitor_countdown_follows_scheduled_ticks_and_reports_observed_output_separately() {
        let mut check = monitor();
        let text = |m: &MonitorProgress, now| monitor_controls(m, 0, now, false, 100);
        assert!(text(&check, Some(13_999)).contains("last 10s ago · next in 48s"));
        // A skipped tick does not reset the age of the last actual reading.
        assert!(text(&check, Some(61_000)).contains("last 58s ago · next in 1m 00s"));
        let end = text(&check, Some(121_000));
        assert!(end.contains("ends in 1m 00s") && !end.contains("next"));
        assert!(text(&check, Some(181_000)).contains("awaiting completion"));
        assert!(text(&check, Some(2_000)).contains("clock mismatch"));
        assert_eq!(text(&check, None), "Monitor status unavailable");
        check.last_reading_at = None;
        assert!(text(&check, Some(1_000)).contains("waiting for output · next in 1m 00s"));
        check.every_seconds = None;
        let stream = text(&check, Some(1_000));
        assert!(stream.contains("waiting for output · stream · 3m 00s left"));
        assert!(!stream.contains("next"));
        check.last_reading_at = Some(3_000);
        assert!(text(&check, Some(5_999)).contains("last 2s ago · stream"));
    }

    #[test]
    fn monitor_controls_fit_with_other_jobs_and_keep_the_working_rule() {
        let mut app = attached();
        let mut check = monitor();
        app.clock = Clock::Fixed {
            since_start: Duration::ZERO,
            now_ms: 13_000,
        };
        assert!(!app.refresh_monitor_clock());
        app.mailbox = Some(Box::new(MailboxSummary {
            monitor: Some(check),
            running_jobs: 1,
            ..Default::default()
        }));
        assert!(app.refresh_monitor_clock());
        for width in 1..=120 {
            let mut dock = Vec::new();
            assert!(app.layout_progress(&mut dock, None, width, width).is_none());
            assert_eq!(dock.len(), 1);
            assert!(dock[0].width() <= usize::from(width));
            let text = dock[0].to_string();
            if width >= 45 {
                assert!(text.contains("last 10s ago · next in 48s"), "{text}");
            }
            if width >= 80 {
                assert!(text.contains("/ps · /close to detach"));
            }
            if text.contains("/stop") {
                assert!(text.ends_with("/stop ends all"));
            }
        }
        check.count = 2;
        let summary = app.mailbox.as_mut().unwrap();
        summary.monitor = Some(check);
        summary.running_jobs = 3;
        app.editor.set_text("still typing").unwrap();
        app.update(Update::Run(Some(running(&app))));
        assert!(!app.refresh_monitor_clock());
        let mut dock = Vec::new();
        let rule = app
            .layout_progress(
                &mut dock,
                Some(("accent", app.working_label(100))),
                100,
                100,
            )
            .unwrap();
        assert!(rule.to_string().contains("esc to interrupt"));
        let text = dock[0].to_string();
        assert!(text.contains(&format!(
            "2 monitors + 1 job · {}",
            agents::short(check.job)
        )));
        assert!(text.contains("next in 48s") && !text.contains("/close"));
        assert_eq!(app.editor.text(), "still typing");
    }

    #[test]
    fn narrow_working_turns_keep_the_clock_as_monitors_change() {
        let mut app = attached();
        app.editor.set_text("draft").unwrap();
        let mut run = running(&app);
        run.attempt_started_at = Some(13_000);
        app.update(Update::Run(Some(run)));
        let mut show = |check: MonitorProgress, now_ms| {
            app.clock = Clock::Fixed {
                since_start: Duration::ZERO,
                now_ms,
            };
            app.update(Update::MailboxSummary {
                session_id: app.session.as_ref().unwrap().id,
                summary: Some(Box::new(MailboxSummary {
                    monitor: Some(check),
                    running_jobs: check.count + 1,
                    ..Default::default()
                })),
            });
            let surface = app.surface(40, 24);
            let editor = usize::from(surface.cursor.unwrap().1);
            assert!(surface.dock[editor].to_string().contains("draft"));
            let mut rows = surface.dock[..editor].iter().map(ToString::to_string);
            let row = rows.find(|row| row.contains("2 monitors")).unwrap();
            assert!(row.width() <= 40);
            assert!(rows.any(|line| line.contains("Working") && line.contains("esc to interrupt")));
            row
        };
        let mut first = monitor();
        first.count = 2;
        let row = show(first, 13_000);
        assert!(row.contains(&format!(
            "2 monitors · {} · next 48s",
            agents::short(first.job)
        )));
        let mut second = monitor();
        second.count = 2;
        second.last_reading_at = None;
        let row = show(second, 14_000);
        assert!(row.contains(&format!(
            "2 monitors · {} · next 47s",
            agents::short(second.job)
        )));
        second.every_seconds = None;
        assert!(show(second, 15_000).contains("stream · 2m 46s left"));
        let ended = show(second, second.timeout_at);
        assert!(ended.contains("awaiting completion") && !ended.contains("next"));
    }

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
        assert!(
            app.layout_progress(&mut dock, message(), width, width)
                .is_none()
        );
        assert!(dock[0].to_string().ends_with(&label));
        assert_eq!(dock[1].width(), 0);
        dock.clear();
        let rule = app
            .layout_progress(&mut dock, message(), width + 5, width + 5)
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
            .layout_progress(
                &mut dock,
                Some(("accent", app.working_label(160))),
                160,
                160,
            )
            .unwrap();
        assert_eq!(rule.width(), 160);
        assert!(dock.is_empty());
        assert!(rule.to_string().contains("Working (0s • esc to interrupt, ctrl+d to close without stopping) · 3 background terminals running · /ps to view · /stop ends all"));
        dock.clear();
        assert!(
            app.layout_progress(&mut dock, Some(("accent", app.working_label(80))), 80, 80)
                .is_none()
        );
        assert!(dock[0].to_string().contains("esc to interrupt"));
        assert!(dock[1].to_string().ends_with("/stop ends all"));
        assert!(dock.iter().all(|row| row.width() <= 80));
        dock.clear();
        app.mailbox.as_mut().unwrap().running_jobs = 1;
        assert!(app.layout_progress(&mut dock, None, 80, 80).is_none());
        assert_eq!(
            dock[0].to_string(),
            " 1 background terminal · /close keeps it running · /ps view · /stop ends all"
        );
        dock.clear();
        app.mailbox = None;
        assert!(app.layout_progress(&mut dock, None, 80, 80).is_none());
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
                last_line: None,
                recent_lines: vec![],
            }],
            ..Default::default()
        }));
        let row = |app: &App, width| {
            let mut dock = Vec::new();
            assert!(app.layout_progress(&mut dock, None, width, width).is_none());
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
        assert_eq!(app.input_border(true), role("bashMode"));
    }
}
