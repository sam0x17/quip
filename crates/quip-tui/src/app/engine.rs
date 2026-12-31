//! Host-wide engine control is independent of the attached turn and its queue.

use super::{
    App,
    dialog::{Body, Frame, SelectItem, Selector, SelectorKey},
};
use crate::{
    keymap::Action::{AppClear, TuiSelectCancel},
    network::{Action, RestartFailure},
};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind};
use quip_runtime::RuntimePaths;
use quip_types::{Run, RunLease, RunState};
use ratatui::text::Line;
use tokio::sync::mpsc;

const WAITING: &str = "Waiting for the engine restart to finish…";

/// The loader's saved diagnosis and its short caption. A long queue, a load
/// still advancing and a missed status poll are not evidence of a stall.
/// Leave the diagnosis in history and replace the shell advice in the dock.
pub(super) fn load_failure(run: &Run) -> Option<(&str, &'static str)> {
    if run.state != RunState::Blocked {
        return None;
    }
    let reason = run.reason.as_deref()?.trim();
    let stalled = reason.starts_with("llama.cpp reported no progress loading ");
    let timeout = reason.starts_with("llama.cpp did not finish loading ");
    if (stalled || timeout)
        && let Some((cause, _)) =
            reason.split_once(". Quip could not confirm that the worker stopped.")
    {
        let diagnosis = if stalled {
            "Load stalled. Worker may still be running."
        } else {
            "Load timed out. Worker may still be running."
        };
        return Some((cause, diagnosis));
    }
    stalled.then_some((reason, "Model loading stalled."))
}

#[derive(Default)]
pub(super) enum Restart {
    #[default]
    Idle,
    Confirm {
        selector: Selector,
        visible: bool,
    },
    Pending,
    /// The blocked run can still be in the journal after an engine restart.
    /// Do not suggest another restart for that same attempt.
    Handled {
        lease: RunLease,
        advice: Option<String>,
    },
}

impl Restart {
    pub(super) fn open(&self) -> bool {
        matches!(self, Self::Confirm { .. })
    }

    pub(super) fn visible(&mut self, shown: bool) {
        if let Self::Confirm { visible, .. } = self {
            *visible = shown;
        }
    }

    pub(super) fn cancel(&mut self) {
        if self.open() {
            *self = Self::Idle;
        }
    }
}

impl App {
    fn gpu_host(&self) -> &'static str {
        if self.paths.as_ref().is_some_and(RuntimePaths::is_remote) {
            "the remote GPU host"
        } else {
            "this computer"
        }
    }

    /// Also works on reattach, when there is no live transition to observe.
    pub(super) fn engine_recovery(&self) -> Option<String> {
        let run = self.run.as_ref()?;
        let (_, diagnosis) = load_failure(run)?;
        if self.connection.is_some() || self.switching || self.upgrade_required {
            return None;
        }
        match self.restart {
            Restart::Handled { lease, ref advice } if lease == run.lease() => {
                return advice.clone();
            }
            Restart::Pending => return Some(WAITING.into()),
            _ => {}
        }
        Some(format!(
            "{diagnosis} If healthy, use /run-resume. If still stuck, try /engine restart.\nIf the GPU driver stays stuck, save work and reboot {}.",
            self.gpu_host()
        ))
    }

    pub(super) fn engine_arguments(&self, text: &str) -> Option<Vec<SelectItem>> {
        let prefix = text.trim_start();
        ("restart".starts_with(prefix) && prefix != "restart").then(|| {
            vec![SelectItem::new(
                "restart",
                "restart",
                "Interrupt local inference and restart the engine",
            )]
        })
    }

    pub(super) fn confirm_engine_restart(&mut self) {
        if matches!(self.restart, Restart::Pending) {
            self.status = WAITING.into();
            return;
        }
        if self.connection.is_some() || self.switching || self.upgrade_required {
            self.status = "Wait for Quip to reconnect before restarting the engine.".into();
            return;
        }
        let host = if self.paths.as_ref().is_some_and(RuntimePaths::is_remote) {
            "the remote host"
        } else {
            "this host"
        };
        self.input.menu.close();
        self.status.clear();
        self.restart = Restart::Confirm {
            selector: Selector::new(
                "Restart the inference engine?",
                vec!["Cancel".into(), "Restart engine".into()],
            )
            .with_description(format!(
                "This interrupts all active and queued local inference on {host}. The computer stays on."
            )),
            visible: false,
        };
    }

    pub(super) fn restart_rows(
        &mut self,
        width: u16,
        height: u16,
        first: usize,
    ) -> Option<Vec<Line<'static>>> {
        let Restart::Confirm { selector, .. } = &self.restart else {
            return None;
        };
        let room = usize::from(height.saturating_sub(4));
        let mut rows = selector.render_with(width, &self.keymap);
        if rows.len() > room {
            rows.retain(|row| row.width() != 0);
        }
        if rows.len() > room || rows.iter().any(|row| row.width() > usize::from(width)) {
            let cancel = self.keymap.text(TuiSelectCancel);
            let hint = format!("Enlarge the terminal to review restart.  {cancel} to cancel");
            return Some(
                Frame::new("Engine restart", Body::Text(&hint)).render_within(width, room),
            );
        }
        if self.search.is_none() && self.flashes.is_empty() {
            self.view.restart_start = Some(first);
        }
        Some(rows)
    }

    pub(super) fn restart_key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) {
        if key.kind != KeyEventKind::Press {
            return;
        }
        if key.code == KeyCode::Esc
            || self.keymap.matches(AppClear, &key)
            || self.keymap.matches(TuiSelectCancel, &key)
        {
            self.restart.cancel();
            return;
        }
        let Restart::Confirm {
            selector,
            visible: true,
        } = &mut self.restart
        else {
            return;
        };
        match selector.key_with(key, &self.keymap) {
            SelectorKey::Confirm if selector.selected_index() == 1 => {
                self.restart = Restart::Idle;
                if self.send(actions, Action::RestartEngine) {
                    self.restart = Restart::Pending;
                    self.notice("Restarting the inference engine…".into());
                }
            }
            SelectorKey::Confirm | SelectorKey::Cancel => self.restart.cancel(),
            // A buffered Enter cannot confirm until the new choice is drawn.
            SelectorKey::Moved => self.restart.visible(false),
            SelectorKey::ToggleTools => self.toggle_tool_output(),
            SelectorKey::Ignored => {}
        }
    }

    pub(super) fn engine_restarted(&mut self, result: Result<(), RestartFailure>) {
        let stalled = self
            .run
            .as_ref()
            .filter(|run| load_failure(run).is_some())
            .map(Run::lease);
        if self.status == WAITING {
            self.status.clear();
        }
        let advice = match result {
            Ok(()) => {
                self.notice(
                    "Quip reports the inference engine restarted. Use /run-resume in any interrupted chat to continue."
                        .into(),
                );
                None
            }
            Err(RestartFailure::WorkerExitUnconfirmed(diagnosis)) => {
                let host = self.gpu_host();
                let mut message = format!(
                    "Engine restart failed. {diagnosis} Check the GPU driver. If it stays stuck, save work and reboot {host}."
                );
                let mut follow_up = format!(
                    "After reboot, check `quip engine status` on {host}.\nRun `quip engine start` there only if the engine is still stopped."
                );
                if stalled.is_some() {
                    follow_up.push_str(" Once running, use /run-resume.");
                } else {
                    // Without a blocked turn the dock has no recovery hint.
                    message.push(' ');
                    message.push_str(&follow_up);
                }
                self.transcript.add_error(message);
                Some(follow_up)
            }
            Err(RestartFailure::Other(message)) => {
                self.transcript.add_error(message);
                Some("Check `quip engine status` on the connected host before retrying.".into())
            }
        };
        self.restart = match stalled {
            Some(lease) => Restart::Handled { lease, advice },
            None => Restart::Idle,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::{
            completion,
            frame_trace::Frames,
            models::tests::{flat, notices},
            tests::{attached, drawn_screen as compose, key, running},
        },
        editor::QueuedText,
        network::Update,
    };
    use crossterm::event::{Event, KeyModifiers};
    use quip_types::{GoalId, NodeId, QueuedDraftId, QueuedInputKind, QueuedInputPreview};

    fn draw(app: &mut App, height: u16) -> String {
        let mut text = String::new();
        let (tx, _rx) = mpsc::channel(8);
        app.draw_tick(&tx, &mut Frames::new(None), true, |app, _, _| {
            text = compose(app, 80, height);
            Ok(())
        })
        .unwrap();
        flat(&text)
    }

    fn press(app: &mut App, code: KeyCode, tx: &mpsc::Sender<Action>) {
        assert!(!app.key(key(code, KeyModifiers::NONE), tx));
    }

    const STALL: &str = "llama.cpp reported no progress loading qwen for 300 seconds";

    #[test]
    fn a_stalled_load_offers_one_restart_hint_until_restart_or_resume() {
        let mut app = attached();
        let mut run = running(&app);
        run.state = RunState::Waiting;
        run.attempt_started_at = Some(1);
        app.update(Update::Run(Some(run.clone())));
        assert!(!draw(&mut app, 24).contains("/engine restart"));
        run.state = RunState::Blocked;
        run.reason = Some(STALL.into());
        for _ in 0..2 {
            app.update(Update::Run(Some(run.clone())));
            let text = draw(&mut app, 24);
            assert!(
                text.contains("Model loading stalled. If healthy, use /run-resume. If still stuck, try /engine restart."),
                "{text}"
            );
            assert_eq!(text.matches("/engine restart").count(), 1, "{text}");
            assert_eq!(text.matches("/run-resume").count(), 1, "{text}");
            assert!(
                text.contains("save work and reboot this computer"),
                "{text}"
            );
        }
        assert_eq!(notices(&mut app).join(" ").matches(STALL).count(), 1);
        app.restart = Restart::Pending;
        let text = draw(&mut app, 24);
        assert!(text.contains(WAITING), "{text}");
        assert!(!text.contains("/engine restart"));
        app.update(Update::EngineRestarted(Ok(())));
        app.update(Update::Run(Some(run.clone())));
        let text = draw(&mut app, 24);
        assert!(!text.contains("/engine restart"), "{text}");
        assert!(text.contains("/run-resume"));
        run.epoch += 1;
        app.update(Update::Run(Some(run.clone())));
        assert!(draw(&mut app, 24).contains("/engine restart"));
        run.state = RunState::Running;
        app.update(Update::Run(Some(run)));
        assert!(!draw(&mut app, 24).contains("/engine restart"));
    }

    #[test]
    fn a_saved_unconfirmed_unload_names_the_remote_gpu_host() {
        let mut app = attached();
        let mut paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
        paths.remote = true;
        app.paths = Some(paths);
        let mut run = running(&app);
        run.state = RunState::Blocked;
        run.reason = Some(format!(
            "{STALL}. Quip could not confirm that the worker stopped. Check the GPU and retry with /run-resume."
        ));
        app.update(Update::Attached {
            ephemeral: false,
            session: Box::new(app.session.clone().unwrap()),
            branch: app.branch.clone().unwrap(),
            nodes: Vec::new(),
            run: Some(run),
            summaries: Vec::new(),
            names: Default::default(),
        });
        let text = draw(&mut app, 12);
        assert!(
            text.contains("Load stalled. Worker may still be running."),
            "{text}"
        );
        assert!(
            text.contains("If healthy, use /run-resume. If still stuck, try /engine restart."),
            "{text}"
        );
        assert!(
            text.contains("save work and reboot the remote GPU host"),
            "{text}"
        );
        assert!(!text.contains("reboot this computer"));
        app.update(Update::EngineRestarted(Err(
            RestartFailure::WorkerExitUnconfirmed(
                "Quip still cannot confirm that all llama.cpp workers exited.",
            ),
        )));
        let message = notices(&mut app).join(" ");
        assert!(
            message.contains("save work and reboot the remote GPU host"),
            "{message}"
        );
        let text = draw(&mut app, 24);
        assert!(
            text.contains("check `quip engine status` on the remote GPU host"),
            "{text}"
        );
        assert!(
            text.contains("Run `quip engine start` there only if the engine is still stopped."),
            "{text}"
        );
        assert!(!text.contains("/engine restart"));
        assert!(text.contains("Once running, use /run-resume."), "{text}");
        assert_eq!(text.matches("/run-resume").count(), 1, "{text}");
        assert!(!text.contains("outcome unknown"), "{text}");
    }

    #[test]
    fn engine_restart_reports_the_stopped_router_without_a_blocked_turn() {
        let mut app = App::default();
        app.update(Update::EngineRestarted(Err(RestartFailure::WorkerExitUnconfirmed(
            "The llama.cpp router stopped, but Quip could not confirm that all workers exited. Automatic loading is off.",
        ))));
        let text = notices(&mut app).join(" ");
        assert!(
            text.contains("Engine restart failed. The llama.cpp router stopped"),
            "{text}"
        );
        assert!(text.contains("Automatic loading is off."), "{text}");
        assert!(
            text.contains("save work and reboot this computer"),
            "{text}"
        );
        assert!(
            text.contains("check `quip engine status` on this computer"),
            "{text}"
        );
        assert!(
            text.contains("only if the engine is still stopped"),
            "{text}"
        );
        assert!(!text.contains("outcome unknown"), "{text}");
        assert!(!text.contains("/run-resume"), "{text}");
        assert!(matches!(app.restart, Restart::Idle));
    }

    #[test]
    fn engine_restart_lost_reply_never_suggests_start_or_reboot() {
        let mut app = attached();
        let mut run = running(&app);
        run.state = RunState::Blocked;
        run.reason = Some(STALL.into());
        app.update(Update::Run(Some(run)));
        app.update(Update::EngineRestarted(Err(RestartFailure::Other(
            "Engine restart outcome unknown.".into(),
        ))));
        let text = draw(&mut app, 24);
        assert!(text.contains("outcome unknown"), "{text}");
        assert!(text.contains("quip engine status"), "{text}");
        assert!(!text.contains("quip engine start"), "{text}");
        assert!(!text.contains("reboot"), "{text}");
        assert!(!text.contains("/engine restart"), "{text}");
        assert!(!text.contains("/run-resume"), "{text}");
    }

    #[test]
    fn a_slow_or_busy_engine_is_not_a_stall() {
        let mut app = attached();
        let mut run = running(&app);
        run.state = RunState::Blocked;
        for reason in [
            "llama.cpp did not finish loading qwen within 3600 seconds",
            "llama.cpp stopped responding while loading qwen",
            "llama.cpp reported an unreadable status for qwen",
            "GPU busy",
            quip_types::ENGINE_DISABLED_RUN_REASON,
        ] {
            run.reason = Some(reason.into());
            app.update(Update::Run(Some(run.clone())));
            let text = draw(&mut app, 24);
            assert!(!text.contains("/engine restart"), "{reason}: {text}");
            assert!(!text.contains("reboot"), "{reason}: {text}");
        }
        run.reason = Some(
            "llama.cpp did not finish loading qwen within 3600 seconds. Quip could not confirm that the worker stopped.".into(),
        );
        app.update(Update::Run(Some(run)));
        let text = draw(&mut app, 24);
        assert!(
            text.contains("Load timed out. Worker may still be running."),
            "{text}"
        );
        assert!(!text.contains("loading stalled"));
    }

    #[test]
    fn engine_command_offers_restart_and_never_assumes_consent() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(8);
        assert!(completion::is_builtin("engine"));
        assert!(
            completion::COMMANDS
                .iter()
                .any(|(name, hint)| { *name == "engine" && hint.contains("restart") })
        );
        assert_eq!(
            app.argument_items("engine", "re").unwrap()[0].value,
            "restart"
        );
        assert!(app.argument_items("engine", "restart").is_none());
        for text in ["/engine", "/engine stop", "/engine restart --force"] {
            app.command(text, &tx);
            assert_eq!(app.status, "Usage: /engine restart");
            assert!(!app.restart.open());
        }
        for code in [KeyCode::Enter, KeyCode::Esc] {
            app.command("/engine restart", &tx);
            let text = draw(&mut app, 24);
            assert!(text.contains("→ Cancel"), "{text}");
            assert!(text.contains("all active and queued local inference on this host"));
            assert!(text.contains("The computer stays on."));
            press(&mut app, code, &tx);
            assert!(!app.restart.open());
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn engine_restart_during_a_turn_requires_a_visible_choice_and_keeps_the_queue() {
        let mut app = attached();
        let mut run = running(&app);
        run.state = RunState::Waiting;
        app.run = Some(run.clone());
        app.update(Update::InputQueue {
            branch_id: run.branch_id,
            items: vec![QueuedInputPreview {
                images: Vec::new(),
                observer_reply: false,
                reply_during_tool: None,
                waiting_for_workspace: false,
                id: Some(NodeId::new()),
                kind: QueuedInputKind::Steering,
                goal_id: None,
                preview: "Keep this queued".into(),
            }],
        });
        let queue = app.input_queue.clone().unwrap();
        let (tx, mut rx) = mpsc::channel(8);
        app.pending = true;
        for ch in "/engine restart".chars() {
            press(&mut app, KeyCode::Char(ch), &tx);
        }
        press(&mut app, KeyCode::Enter, &tx);
        assert!(app.restart.open());
        press(&mut app, KeyCode::Down, &tx);
        press(&mut app, KeyCode::Enter, &tx);
        assert!(draw(&mut app, 24).contains("→ Cancel"));
        press(&mut app, KeyCode::Down, &tx);
        press(&mut app, KeyCode::Enter, &tx);
        assert!(draw(&mut app, 24).contains("→ Restart engine"));
        app.event(Event::Resize(80, 8), &tx);
        assert!(draw(&mut app, 8).contains("Enlarge the terminal"));
        press(&mut app, KeyCode::Enter, &tx);
        app.event(Event::Resize(80, 24), &tx);
        assert!(draw(&mut app, 24).contains("→ Restart engine"));
        app.event(Event::Paste("restart\n".to_owned()), &tx);
        let mut repeat = key(KeyCode::Enter, KeyModifiers::NONE);
        repeat.kind = KeyEventKind::Repeat;
        app.key(repeat, &tx);
        assert!(app.editor.is_empty());
        assert!(rx.try_recv().is_err());
        press(&mut app, KeyCode::Enter, &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::RestartEngine)));
        app.command("/engine restart", &tx);
        assert!(matches!(app.restart, Restart::Pending));
        app.update(Update::EngineRestarted(Ok(())));
        assert!(matches!(app.restart, Restart::Idle));
        assert!(notices(&mut app).join(" ").contains("/run-resume"));
        assert!(app.pending);
        assert_ne!(app.status, WAITING);
        assert_eq!(app.input_queue, Some(queue));
        assert_eq!(app.run, Some(run));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn engine_restart_identifies_a_remote_host_and_cancels_on_escape() {
        let mut app = attached();
        let mut paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
        paths.remote = true;
        app.paths = Some(paths);
        let run = running(&app);
        app.run = Some(run.clone());
        let (tx, mut rx) = mpsc::channel(8);
        app.command("/engine restart", &tx);
        assert!(draw(&mut app, 24).contains("on the remote host"));
        press(&mut app, KeyCode::Down, &tx);
        assert!(draw(&mut app, 24).contains("→ Restart engine"));
        app.event(Event::FocusLost, &tx);
        press(&mut app, KeyCode::Enter, &tx);
        app.event(Event::FocusGained, &tx);
        press(&mut app, KeyCode::Enter, &tx);
        assert!(app.restart.open());
        press(&mut app, KeyCode::Esc, &tx);
        assert!(!app.restart.open());
        assert_eq!(app.run, Some(run));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn engine_restart_keeps_the_queue_edit_behind_a_recalled_command_on_unknown_outcome() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(8);
        let source = QueuedDraftId {
            goal_id: GoalId::new(),
            input_id: NodeId::new(),
        };
        app.editor.record_history("/engine restart");
        app.editor
            .set_draft("unfinished edit", Some(QueuedText::Borrowed(source)))
            .unwrap();
        app.editor.history_previous();
        press(&mut app, KeyCode::Enter, &tx);
        assert!(draw(&mut app, 24).contains("→ Cancel"));
        press(&mut app, KeyCode::Down, &tx);
        assert!(draw(&mut app, 24).contains("→ Restart engine"));
        press(&mut app, KeyCode::Enter, &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::RestartEngine)));
        app.update(Update::EngineRestarted(Err(RestartFailure::Other(
            "Engine restart outcome unknown.".into(),
        ))));
        let text = notices(&mut app).join(" ");
        assert!(text.contains("outcome unknown"), "{text}");
        assert!(!text.contains("/run-resume"));
        assert!(matches!(app.restart, Restart::Idle));
        assert_eq!(app.editor.text(), "unfinished edit");
        assert_eq!(app.editing_queued(), Some(source));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn engine_restart_does_not_create_a_chat_or_claim_success_after_a_failure() {
        let mut app = App::default();
        let (tx, mut rx) = mpsc::channel(8);
        app.command("/engine restart", &tx);
        draw(&mut app, 24);
        press(&mut app, KeyCode::Down, &tx);
        draw(&mut app, 24);
        press(&mut app, KeyCode::Enter, &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::RestartEngine)));
        app.update(Update::EngineRestarted(Err(RestartFailure::Other(
            "Engine is busy.".into(),
        ))));
        let text = notices(&mut app).join(" ");
        assert!(text.contains("Engine is busy."), "{text}");
        assert!(!text.contains("/run-resume"));
        assert!(matches!(app.restart, Restart::Idle));
        assert!(app.session.is_none());
        assert!(rx.try_recv().is_err());
    }
}
