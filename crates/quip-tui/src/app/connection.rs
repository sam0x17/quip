//! The progress row while the daemon does not answer, and while a turn waits
//! before its model request: the state, how long it has lasted, and what the
//! user can do, as `Updating Quip to 1e0240e8… (9s)` or `Queued (2
//! ahead)… (5s • esc to interrupt)`.

use super::App;
use crate::network::ConnectionView;
use quip_runtime::daemon_state::{DaemonTransition, elapsed_label};
use quip_types::{RunLease, TURN_WAIT_GRACE_MS, TurnPreview, TurnWait, queue_wait_label};
use std::{mem::Discriminant, time::Duration};

/// When the attached run's current wait was first seen, by its kind, so a
/// changing queue position or pool constraint keeps its elapsed time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct WaitSeen(Option<(Discriminant<TurnWait>, u64)>);

impl App {
    fn since(&self, since_ms: u64) -> String {
        elapsed_label(Duration::from_millis(
            self.clock.now_ms().saturating_sub(since_ms),
        ))
    }

    /// The progress row while the daemon does not answer, with the role of
    /// its spinner. Past the state's patience the row says the daemon is
    /// unavailable, and the status line says what to do.
    pub(super) fn connection_progress(&self) -> Option<(&'static str, String)> {
        if self.anonymous.active()
            && let Some(since) = self.anonymous.wait_since_ms
        {
            return Some((
                "warning",
                format!("Waiting for the anonymous chat… ({})", self.since(since)),
            ));
        }
        let view: &ConnectionView = self.connection.as_ref()?;
        if self
            .paths
            .as_ref()
            .is_some_and(quip_runtime::RuntimePaths::is_remote)
        {
            let key = self.keymap.display(crate::keymap::Action::AppSshLogin);
            let hint = if self.ssh_keybindings.is_none() || key.is_empty() {
                String::new()
            } else {
                format!(" · {key} sign in")
            };
            return Some((
                "warning",
                format!(
                    "Reconnecting over SSH… ({}{hint})",
                    self.since(view.since_ms)
                ),
            ));
        }
        if view.transition == DaemonTransition::AwaitingActivation {
            return Some(("warning", view.label()));
        }
        let elapsed = self.since(view.since_ms);
        let waited = Duration::from_millis(self.clock.now_ms().saturating_sub(view.since_ms));
        if !view.draining && waited >= view.verification.patience(&view.transition) {
            return Some((
                "error",
                format!("The Quip daemon is unavailable ({elapsed} · reconnecting)"),
            ));
        }
        let detail = if self.pending {
            " · your prompt is sent when it is back"
        } else {
            ""
        };
        Some(("warning", format!("{}… ({elapsed}{detail})", view.label())))
    }

    /// Puts a run's provider notices in the transcript, once per run
    /// attempt however many previews carry them, even when the run ended
    /// before its preview arrived: the daemon counts a notice as shown once
    /// this client has it (CP §3.4).
    pub(super) fn run_notices(&mut self, lease: RunLease, notices: &[String]) {
        let (shown_for, shown) = &mut self.preview_notices;
        if *shown_for != Some(lease) {
            *shown_for = Some(lease);
            shown.clear();
        }
        for notice in notices {
            if !shown.contains(notice) {
                shown.push(notice.clone());
                self.transcript.add_notice(notice.clone(), false);
            }
        }
    }

    /// Notes when the attached run's wait began, from a new preview.
    pub(super) fn note_wait(&mut self, preview: &TurnPreview) {
        let kind = preview.wait.as_ref().map(std::mem::discriminant);
        self.wait_seen = match (kind, self.wait_seen.0) {
            (Some(kind), Some((seen, since))) if seen == kind => WaitSeen(Some((seen, since))),
            // The daemon names a wait once it has lasted its grace.
            (Some(kind), _) => WaitSeen(Some((
                kind,
                self.clock.now_ms().saturating_sub(TURN_WAIT_GRACE_MS),
            ))),
            (None, _) => WaitSeen(None),
        };
    }

    /// The chat's model while the attached run waits for the engine to
    /// load it, which can mean unloading another chat's model first. A wait
    /// for the GPU says so instead.
    pub(super) fn loading_model(&self) -> Option<&str> {
        let waiting = self.preview.as_ref()?.wait == Some(TurnWait::Model);
        if !waiting || self.gpu_wait.is_some() || !self.is_working() {
            return None;
        }
        // The last reply can predate a model switch. Until the bound
        // profile arrives the progress line already explains the wait.
        Some(&self.effective_profile()?.model)
    }

    /// The progress row for what the attached run waits for before its
    /// model request, if the daemon names a wait this build knows.
    pub(super) fn wait_progress(&self, width: u16) -> Option<String> {
        use unicode_width::UnicodeWidthStr;
        let preview = self.preview.as_ref()?;
        // Leave three columns for the spinner and its surrounding spaces.
        let fits = |line: &str| line.width() + 3 <= usize::from(width);
        if preview.phase == quip_types::TurnPhase::Generating
            && let Some(input) = preview.prefill
            && input.total > 0
            && input.processed <= input.total
        {
            use super::{models::grouped, probe::clock};
            let age = self.clock.now_ms().saturating_sub(input.updated_at) / 1000;
            let progress = |label: &str| self.turn_label(label, None, width);
            // Once the label is as short as it can get, omit an overlong
            // shortcut so the action is never cut off.
            let fallback = |label: &str| {
                let line = progress(label);
                if fits(&line) { line } else { label.to_owned() }
            };
            if input.processed == input.total {
                return Some(fallback("Prompt read · waiting for reply"));
            }
            let percent = u128::from(input.processed) * 100 / u128::from(input.total);
            let timing = if age >= 15 {
                format!(" · no new tokens for {}", clock(age))
            } else if let Some(eta) = input
                .eta_seconds
                .and_then(|seconds| seconds.checked_sub(age))
                .filter(|eta| *eta > 0)
            {
                format!(" · ETA {}", clock(eta))
            } else {
                String::new()
            };
            let done = grouped(input.processed);
            let total = grouped(input.total);
            let full = progress(&format!(
                "Reading prompt {percent}%{timing} · {done} / {total} tokens"
            ));
            if fits(&full) {
                return Some(full);
            }
            let compact = progress(&format!("Prompt {percent}%{timing} · {done}/{total}"));
            if fits(&compact) {
                return Some(compact);
            }
            return Some(fallback(&format!("Prompt {percent}%{timing}")));
        }
        let wait = preview.wait?;
        let elapsed = self
            .wait_seen
            .0
            .map_or_else(|| "0s".to_owned(), |(_, since)| self.since(since));
        let progress = |label: &str| self.turn_label(&format!("{label}…"), Some(&elapsed), width);
        let label = match wait {
            TurnWait::Queued { ahead, waiting_for } => {
                if waiting_for.is_some() {
                    let detail = progress(&queue_wait_label(ahead, waiting_for));
                    if fits(&detail) {
                        return Some(detail);
                    }
                }
                queue_wait_label(ahead, None)
            }
            TurnWait::Engine => "Waiting for the engine".into(),
            TurnWait::Model if self.gpu_wait.is_some() => "Waiting for the GPU".into(),
            TurnWait::Model => "Loading the model".into(),
            TurnWait::CodexCalibration => "Checking Codex compatibility".into(),
            TurnWait::Unknown => return None,
        };
        Some(progress(&label))
    }
}

#[cfg(test)]
mod tests {
    use super::super::render::Clock;
    use super::*;
    use crate::network::Update;
    use quip_types::*;

    const NOW: u64 = 1_800_000_000_000;

    fn app() -> App {
        let mut app = super::super::tests::attached();
        app.clock = Clock::Fixed {
            since_start: Duration::ZERO,
            now_ms: NOW,
        };
        app.status.clear();
        app
    }

    /// The inline document, whose last rows are the dock.
    fn document(app: &mut App) -> String {
        app.inline_document(100, 30)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn outage(transition: DaemonTransition, seconds: u64) -> Update {
        Update::Connection(Some(ConnectionView {
            transition,
            since_ms: NOW - seconds * 1000,
            draining: false,
            verification: Default::default(),
        }))
    }

    #[test]
    fn ssh_shortcuts_use_the_local_keybindings_without_changing_the_tunnel_paths() {
        use crate::{
            keymap::{Action, Platform},
            presentation::{Directories, load_in},
        };
        let root = tempfile::tempdir().unwrap();
        let local = root.path().join("local");
        std::fs::create_dir(&local).unwrap();
        let file = local.join("keybindings.toml");
        std::fs::write(
            &file,
            "[app.ssh]\nlogin = \"f9\"\n[app.session]\ncopyRemoteDraft = \"f10\"",
        )
        .unwrap();
        let mut paths =
            quip_runtime::RuntimePaths::new(root.path(), root.path().join("tunnel")).unwrap();
        let read = |paths: &quip_runtime::RuntimePaths, keys: Option<&std::path::Path>| {
            let dirs = Directories::new(paths, keys);
            load_in(
                dirs,
                None,
                &Default::default(),
                Platform::default(),
                &[],
                |_| None,
                root.path(),
            )
            .keybindings
        };
        assert!(read(&paths, Some(&local)).path.is_none());
        paths.remote = true;
        let mut app = app();
        app.paths = Some(paths.clone());
        app.update(outage(DaemonTransition::NoService, 4));
        assert!(!app.connection_progress().unwrap().1.contains("sign in"));
        assert!(read(&paths, None).path.is_none());
        app.ssh_keybindings = Some(local);
        let bindings = read(&paths, app.ssh_keybindings.as_deref());
        assert_eq!(bindings.path.as_ref(), Some(&file));
        app.apply_keybindings(bindings);
        assert!(app.connection_progress().unwrap().1.contains("F9 sign in"));
        assert_eq!(app.keymap.display(Action::AppCopyRemoteDraft), "F10");
        std::fs::write(&file, "[app.ssh]\nlogin = []").unwrap();
        app.apply_keybindings(read(&paths, app.ssh_keybindings.as_deref()));
        assert!(!app.connection_progress().unwrap().1.contains("sign in"));
        assert_eq!(app.keymap.display(Action::AppCopyRemoteDraft), "F7");
        assert_eq!(app.paths.as_ref().unwrap().config, paths.config);
    }

    #[test]
    fn an_anonymous_wait_preserves_the_draft_and_status_until_reply_or_disconnect() {
        let mut app = app();
        app.anonymous.id = Some(app.session.as_ref().unwrap().id);
        app.editor.set_text("unfinished draft").unwrap();
        app.status = "Notice".into();
        app.update(Update::AnonymousWait(Some(NOW - 3000)));
        assert!(document(&mut app).contains("Waiting for the anonymous chat… (3s)"));
        assert!(!app.pending);
        app.update(Update::AnonymousWait(None));
        assert_eq!(app.connection_progress(), None);
        assert_eq!(app.editor.text(), "unfinished draft");
        assert_eq!(app.status, "Notice");
        app.update(Update::AnonymousWait(Some(NOW - 3000)));
        app.update(Update::AnonymousLost);
        assert_eq!(app.connection_progress(), None);
    }

    #[test]
    fn the_progress_row_says_what_the_service_does_while_the_daemon_is_away() {
        let mut app = app();
        assert_eq!(app.connection_progress(), None);
        app.update(outage(
            DaemonTransition::Updating {
                revision: Some("1e0240e8".into()),
            },
            9,
        ));
        assert_eq!(
            app.connection_progress(),
            Some(("warning", "Updating Quip to 1e0240e8… (9s)".into()))
        );
        app.pending = true;
        assert_eq!(
            app.connection_progress().unwrap().1,
            "Updating Quip to 1e0240e8… (9s · your prompt is sent when it is back)"
        );
        app.pending = false;
        app.update(outage(DaemonTransition::Restarting, 72));
        assert_eq!(
            app.connection_progress().unwrap().1,
            "Restarting the daemon… (1m 12s)"
        );
        // A daemon that drains to stop is restarting, whatever the records say.
        app.update(Update::Connection(Some(ConnectionView {
            transition: DaemonTransition::NoService,
            since_ms: NOW - 2_000,
            draining: true,
            verification: Default::default(),
        })));
        assert_eq!(
            app.connection_progress().unwrap().1,
            "Restarting the daemon… (2s)"
        );
        // Past the state's patience the row turns into an error.
        app.update(outage(DaemonTransition::Restarting, 151));
        assert_eq!(
            app.connection_progress(),
            Some((
                "error",
                "The Quip daemon is unavailable (2m 31s · reconnecting)".into()
            ))
        );
        app.update(Update::Connection(None));
        assert_eq!(app.connection_progress(), None);
    }

    #[test]
    fn model_verification_and_the_following_launch_keep_the_progress_row_alive_on_mac() {
        use std::{fs::File, os::unix::fs::OpenOptionsExt};
        let root = tempfile::tempdir().unwrap();
        let paths = quip_runtime::RuntimePaths::new(root.path(), root.path()).unwrap();
        let lock = File::options()
            .create_new(true)
            .mode(0o600)
            .write(true)
            .open(paths.config.join("model-startup-verification.lock"))
            .unwrap();
        lock.try_lock().unwrap();
        let mut app = app();
        let Update::Connection(Some(mut view)) = outage(DaemonTransition::Starting, 120) else {
            unreachable!()
        };
        view.verification
            .observe(&paths, &view.transition, Duration::from_secs(119));
        app.update(Update::Connection(Some(view.clone())));
        drop(lock);
        if cfg!(target_os = "macos") {
            assert_eq!(
                app.connection_progress().unwrap().1,
                "Verifying local models… (2m 0s)"
            );
            view.verification
                .observe(&paths, &view.transition, Duration::from_secs(120));
            app.update(Update::Connection(Some(view)));
            assert_eq!(
                app.connection_progress().unwrap().1,
                "Starting the daemon… (2m 0s)"
            );
        } else {
            assert_eq!(app.connection_progress().unwrap().0, "error");
        }
    }

    #[test]
    fn a_published_update_names_the_operator_until_activation_begins() {
        let mut app = app();
        app.update(outage(DaemonTransition::AwaitingActivation, 0));
        assert!(document(&mut app).contains("Awaiting activation by the approving operator"));
        app.update(outage(DaemonTransition::Updating { revision: None }, 2));
        let dock = document(&mut app);
        assert!(dock.contains("Updating Quip") && !dock.contains("Awaiting activation"));
    }

    /// The owner's report after the first fix, drawn: Enter during an
    /// update sends the prompt and the background capacity read, and the
    /// worker, with no daemon to reach, answers them. The dock shows the
    /// update and the waiting prompt, and nothing shows the connection
    /// error.
    #[tokio::test]
    async fn enter_during_an_update_shows_the_update_and_no_connection_error() {
        let directory = tempfile::Builder::new()
            .prefix("quip-ui-")
            .tempdir_in("/tmp")
            .unwrap();
        let paths =
            quip_runtime::RuntimePaths::new(directory.path(), directory.path().join("config"))
                .unwrap();
        let mut app = app();
        // The worker stamps the outage with the wall clock.
        app.clock = Clock::Fixed {
            since_start: Duration::ZERO,
            now_ms: quip_runtime::now_ms(),
        };
        app.paths = Some(paths.clone());
        app.editor.set_text("during the update").unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        app.event(
            crossterm::event::Event::Key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Enter,
                crossterm::event::KeyModifiers::NONE,
            )),
            &tx,
        );
        let actions: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert!(
            actions
                .iter()
                .any(|action| matches!(action, crate::network::Action::Submit { .. }))
        );
        assert!(
            actions
                .iter()
                .any(|action| matches!(action, crate::network::Action::CapacityCheck))
        );
        let session = app.session.clone().unwrap();
        let branch = app.branch.clone().unwrap();
        let (updates, pending) =
            crate::network::during_an_update(paths, session, branch, actions).await;
        assert!(pending);
        for update in updates {
            app.update(update);
        }
        let dock = document(&mut app);
        assert!(
            dock.contains("Updating Quip to 1e0240e8… (0s · your prompt is sent when it is back)"),
            "{dock}"
        );
        assert!(
            !dock.contains("os error") && !dock.contains("could not connect"),
            "{dock}"
        );
        // The status line keeps the terminal's own word for the prompt.
        assert_eq!(app.status, "Submitting prompt...");
    }

    #[test]
    fn the_connection_state_is_drawn_above_the_editor() {
        let mut app = app();
        app.update(outage(DaemonTransition::Starting, 4));
        let dock = document(&mut app);
        assert!(dock.contains("Starting the daemon… (4s)"), "{dock}");
    }

    fn running_app() -> App {
        let mut app = app();
        let run = super::super::tests::running(&app);
        app.update(Update::Run(Some(run)));
        app
    }

    fn preview_with(app: &App, wait: Option<TurnWait>) -> TurnPreview {
        TurnPreview {
            steerable: true,
            settled_tools: None,
            cache_apart: None,
            lease: app.run.as_ref().unwrap().lease(),
            stream_id: "stream".into(),
            revision: 1,
            phase: TurnPhase::WaitingForModel,
            text: String::new(),
            thinking: String::new(),
            tools: Vec::new(),
            usage: TokenUsage::default(),
            truncated: false,
            notices: Vec::new(),
            text_offset: 0,
            thinking_offset: 0,
            settings_keys: None,
            summarized_bytes: None,
            prefill: None,
            wait,
        }
    }

    #[test]
    fn a_late_preview_carries_the_issuing_models_cache_accounting() {
        let mut app = running_app();
        let mut preview = preview_with(&app, None);
        preview.phase = TurnPhase::Generating;
        preview.usage = TokenUsage {
            input: 14,
            output: 41,
            cache_read: 4096,
            cache_write: 322,
            generation: None,
        };
        preview.cache_apart = Some(true);
        app.update(Update::Preview(preview.clone()));
        let shown = super::super::tests::drawn_screen(&mut app, 160, 24);
        assert!(shown.contains("CH92.4%"), "{shown}");
        preview.stream_id = "second".into();
        preview.revision += 1;
        preview.cache_apart = Some(false);
        preview.usage.input = 5120;
        preview.usage.cache_write = 0;
        app.update(Update::Preview(preview));
        let shown = super::super::tests::drawn_screen(&mut app, 160, 24);
        assert!(shown.contains("CH80.0%"), "{shown}");
    }

    #[test]
    fn a_million_token_prompt_keeps_the_interrupt_key_visible_at_eighty_columns() {
        let mut app = running_app();
        let mut preview = preview_with(&app, None);
        preview.phase = TurnPhase::Generating;
        preview.prefill = Some(PreviewPrefill {
            processed: 1_000_000,
            total: 1_015_380,
            eta_seconds: Some(30),
            updated_at: NOW,
        });
        app.update(Update::Preview(preview));
        assert!(
            app.wait_progress(140)
                .unwrap()
                .ends_with("(esc to interrupt, ctrl+d to close without stopping)")
        );
        for (age, timing) in [(0, "ETA 0:30"), (18_000, "no new tokens for 0:18")] {
            app.clock = Clock::Fixed {
                since_start: Duration::ZERO,
                now_ms: NOW + age,
            };
            let rows = app.inline_document(80, 24);
            let line = rows
                .iter()
                .map(ToString::to_string)
                .find(|row| row.contains(timing))
                .unwrap();
            assert!(
                line.contains("98%") && line.contains("esc to interrupt)"),
                "{line}"
            );
            if age == 0 {
                assert!(line.contains("1,000,000/1,015,380"), "{line}");
            }
        }
    }

    #[test]
    fn prompt_progress_expires_without_new_counts_and_clears_on_reply() {
        let mut app = running_app();
        let mut preview = preview_with(&app, None);
        preview.phase = TurnPhase::Generating;
        let counts = PreviewPrefill {
            processed: 60_000,
            total: 240_000,
            eta_seconds: Some(140),
            updated_at: NOW,
        };
        preview.prefill = Some(counts);
        app.update(Update::Preview(preview.clone()));
        let dock = document(&mut app);
        assert!(
            dock.contains("Reading prompt 25% · ETA 2:20 · 60,000 / 240,000 tokens"),
            "{dock}"
        );
        app.clock = Clock::Fixed {
            since_start: Duration::ZERO,
            now_ms: NOW + 18_000,
        };
        let dock = document(&mut app);
        assert!(
            dock.contains("no new tokens for 0:18") && !dock.contains("ETA"),
            "{dock}"
        );
        preview.prefill = Some(PreviewPrefill {
            processed: counts.total,
            ..counts
        });
        app.update(Update::Preview(preview.clone()));
        assert!(document(&mut app).contains("Prompt read · waiting for reply"));
        preview.prefill = None;
        preview.text.push_str("reply");
        app.update(Update::Preview(preview));
        assert!(app.wait_progress(100).is_none());
        assert!(!document(&mut app).contains("Reading prompt"));
    }

    #[test]
    fn a_queued_turn_keeps_its_position_and_time_as_pool_constraints_change() {
        let mut app = running_app();
        let queued = |app: &App, waiting_for| {
            preview_with(
                app,
                Some(TurnWait::Queued {
                    ahead: 2,
                    waiting_for,
                }),
            )
        };
        app.update(Update::Preview(queued(&app, Some(PoolWait::SharedContext))));
        let dock = document(&mut app);
        assert!(
            dock.contains("Queued (2 ahead) · waiting for shared context… (0s"),
            "{dock}"
        );
        app.clock = Clock::Fixed {
            since_start: Duration::ZERO,
            now_ms: NOW + 5_000,
        };
        app.update(Update::Preview(queued(
            &app,
            Some(PoolWait::AdmissionLimit),
        )));
        let dock = document(&mut app);
        assert!(
            dock.contains("Queued (2 ahead) · waiting for room under the reduced limit… (5s"),
            "{dock}"
        );
        assert!(!dock.contains("shared context"));
        assert_eq!(app.wait_progress(40).unwrap(), "Queued (2 ahead)… (5s)");
        app.update(Update::Preview(queued(&app, None)));
        assert_eq!(
            app.wait_progress(60).unwrap(),
            "Queued (2 ahead)… (5s • esc to interrupt)"
        );
        app.update(Update::Preview(preview_with(&app, None)));
        assert_eq!(app.wait_progress(100), None);
    }

    #[test]
    fn a_turn_names_what_it_waits_for_and_since_when() {
        let mut app = running_app();
        let preview = preview_with(&app, Some(TurnWait::queued(2)));
        app.update(Update::Preview(preview));
        assert_eq!(
            app.wait_progress(100).unwrap(),
            "Queued (2 ahead)… (0s • esc to interrupt, ctrl+d to close without stopping)"
        );
        assert_eq!(
            app.wait_progress(60).unwrap(),
            "Queued (2 ahead)… (0s • esc to interrupt)"
        );
        // The position moves; the wait keeps its start.
        app.clock = Clock::Fixed {
            since_start: Duration::ZERO,
            now_ms: NOW + 5_000,
        };
        app.update(Update::Preview(preview_with(
            &app,
            Some(TurnWait::queued(0)),
        )));
        assert_eq!(
            app.wait_progress(100).unwrap(),
            "Queued… (5s • esc to interrupt, ctrl+d to close without stopping)"
        );
        app.update(Update::Preview(preview_with(&app, Some(TurnWait::Model))));
        assert_eq!(
            app.wait_progress(100).unwrap(),
            "Loading the model… (0s • esc to interrupt, ctrl+d to close without stopping)"
        );
        // History can refer to a different model from the one loading.
        app.model = Some("previous-reply".into());
        let mut state = super::super::tests::model_state(&app);
        app.chat_models_update(state.session_id, None, None, Some("busy".into()));
        let dock = document(&mut app);
        assert!(dock.contains("Loading the model…"), "{dock}");
        assert!(dock.contains("/model to retry"), "{dock}");
        assert!(!dock.contains("previous-reply"), "{dock}");
        assert!(!dock.contains(" • loading "), "{dock}");
        state.display.model = "qwen-standard".into();
        super::super::tests::chat_model_update(&mut app, &state, None);
        let dock = document(&mut app);
        assert!(dock.contains(" • loading qwen-standard"), "{dock}");
        assert!(!dock.contains("previous-reply") && !dock.contains("/model to retry"));
        app.update(Update::GpuWait(Some("GPU 0 is in use by pid 4242".into())));
        assert_eq!(
            app.wait_progress(100).unwrap(),
            "Waiting for the GPU… (0s • esc to interrupt, ctrl+d to close without stopping)"
        );
        let dock = document(&mut app);
        assert!(!dock.contains(" • loading "), "{dock}");
        app.update(Update::Preview(preview_with(&app, Some(TurnWait::Engine))));
        assert_eq!(
            app.wait_progress(100).unwrap(),
            "Waiting for the engine… (0s • esc to interrupt, ctrl+d to close without stopping)"
        );
        let dock = document(&mut app);
        assert!(dock.contains("Waiting for the engine… (0s"), "{dock}");
        app.update(Update::Preview(preview_with(
            &app,
            Some(TurnWait::CodexCalibration),
        )));
        assert_eq!(
            app.wait_progress(100).unwrap(),
            "Checking Codex compatibility… (0s • esc to interrupt, ctrl+d to close without stopping)"
        );
        assert!(document(&mut app).contains("Checking Codex compatibility…"));
        app.update(Update::Preview(preview_with(&app, None)));
        assert_eq!(app.wait_progress(100), None);
        let dock = document(&mut app);
        assert!(dock.contains("Working"), "{dock}");
    }
}
