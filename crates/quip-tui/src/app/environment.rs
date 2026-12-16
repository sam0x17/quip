//! `/env`, a hidden built-in: the chat's environment snapshot, and `/env
//! refresh`, which binds the chat to this terminal's environment from its
//! next turn. The worker compares the snapshot with this process's
//! environment; only counts reach the transcript.

use super::{App, dialog::SelectItem};
use crate::network::{Action, EnvironmentReport};
use tokio::sync::mpsc;

/// `/env refresh` in an ephemeral chat, which keeps its environment in the
/// daemon's memory.
pub(super) const EPHEMERAL_REFRESH: &str =
    "Environment refresh is unavailable for ephemeral chats.";

impl App {
    /// Resolve relative paths from where this client started, even for a
    /// saved chat opened from another project. Check the path off the UI.
    pub(super) fn move_command(
        &mut self,
        text: &str,
        argument: &str,
        actions: &mpsc::Sender<Action>,
    ) -> bool {
        let Some(chat) = self.session.as_ref() else {
            self.status = "Open a chat before using /move.".into();
            return false;
        };
        if self.ephemeral && self.fresh.id.is_none() {
            self.status = "Only saved chats can be moved.".into();
            return false;
        }
        if chat.parent_id.is_some() {
            self.status = "An agent's workspace is assigned by its parent chat.".into();
            return false;
        }
        let path = match argument.chars().next() {
            None => self.launch_cwd.clone(),
            Some(quote @ ('"' | '\'')) => {
                let Some(path) = argument[1..].strip_suffix(quote).filter(|p| !p.is_empty()) else {
                    self.status = "Use /move or /move followed by a directory.".into();
                    return false;
                };
                self.launch_cwd.join(quip_runtime::normalize_path(path))
            }
            _ => self.launch_cwd.join(quip_runtime::normalize_path(argument)),
        };
        let action = Action::Move {
            session_id: chat.id,
            revision: chat.metadata_revision,
            path,
            draft: text.into(),
        };
        if !self.send_with_command(actions, action, Some(text)) {
            return false;
        }
        self.pending = true;
        self.status = "Moving chat…".into();
        true
    }

    /// Runs `/env` with `argument`. Returns false when nothing could be sent,
    /// so the command stays in the editor.
    pub(super) fn environment_command(
        &mut self,
        argument: &str,
        actions: &mpsc::Sender<Action>,
    ) -> bool {
        let Some(id) = self.session.as_ref().map(|session| session.id) else {
            self.notice("No chat attached.".into());
            return true;
        };
        match argument {
            "" if self.ephemeral => {
                self.status.clear();
                self.transcript.show_ephemeral_environment();
                self.scroll.scroll_to_end();
            }
            "" => {
                self.pending = self.send(actions, Action::ShowEnvironment(id));
                return self.pending;
            }
            "refresh" if self.ephemeral => {
                self.status = if self.fresh.id == Some(id) {
                    "Quip will capture this terminal's environment when you save the chat.".into()
                } else {
                    EPHEMERAL_REFRESH.into()
                };
            }
            "refresh" => {
                if !self.send(actions, Action::RefreshEnvironment(id)) {
                    return false;
                }
                self.pending = true;
                self.status = "Refreshing the environment...".into();
            }
            _ => self.status = "Usage: /env [refresh]".into(),
        }
        true
    }

    /// The argument completions for `/env `: `refresh` while the text is a
    /// prefix of it.
    pub(super) fn environment_arguments(&self, text: &str) -> Option<Vec<SelectItem>> {
        let text = text.trim_start();
        "refresh"
            .starts_with(text)
            .then(|| vec![SelectItem::new("refresh", "refresh", "")])
    }

    /// The worker's `/env` report, shown when its chat is still shown.
    pub(super) fn show_environment(&mut self, report: EnvironmentReport) {
        self.pending = false;
        if self
            .session
            .as_ref()
            .is_some_and(|session| session.id == report.session.id)
        {
            self.status.clear();
            self.transcript
                .show_environment(&report.session, report.snapshot);
            self.scroll.scroll_to_end();
        }
    }

    /// A refresh committed; the status line says when it applies.
    pub(super) fn environment_refreshed(&mut self, message: String) {
        self.pending = false;
        self.status.clear();
        self.transcript.add_notice(message, true);
        self.scroll.scroll_to_end();
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{attached, drawn_screen, key};
    use super::*;
    use crate::network::{SnapshotState, Update};
    use crossterm::event::{KeyCode, KeyModifiers};
    use quip_types::*;

    fn enter(app: &mut App, text: &str, actions: &mpsc::Sender<Action>) {
        app.editor.set_text(text).unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), actions);
    }

    fn screen(app: &mut App) -> Vec<String> {
        drawn_screen(app, 80, 40)
            .lines()
            .map(|row| row.trim_end().to_owned())
            .collect()
    }

    #[test]
    fn move_uses_the_launch_directory_and_preserves_spaces() {
        let (tx, mut rx) = mpsc::channel(1);
        let launch = std::path::PathBuf::from("/client folder");
        for (text, target) in [
            ("/move", launch.clone()),
            ("/move my folder", launch.join("my folder")),
            ("/move 'my folder'", launch.join("my folder")),
            ("/move /work space", "/work space".into()),
            (
                "/move ~/my project",
                std::env::home_dir().unwrap().join("my project"),
            ),
        ] {
            let mut app = attached();
            app.launch_cwd = launch.clone();
            let chat = app.session.as_ref().unwrap().clone();
            enter(&mut app, text, &tx);
            assert!(
                matches!(rx.try_recv(),Ok(Action::Move {session_id, revision, path, draft})
                if session_id == chat.id && revision == chat.metadata_revision && path == target && draft==text),
                "{text}"
            );
            assert!(app.editor.is_empty() && app.switching && app.pending);
            app.update(Update::Error {
                message: "Chat changed.".into(),
                draft: Some(text.into()),
            });
            assert!(!app.switching && !app.pending);
            assert_eq!(app.editor.text(), text);
        }
    }

    #[test]
    fn a_move_from_an_agent_keeps_the_draft_and_sends_nothing() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut app = attached();
        let chat = app.session.as_mut().unwrap();
        chat.root_id = quip_types::SessionId::new();
        chat.parent_id = Some(chat.root_id);
        enter(&mut app, "/move ..", &tx);
        assert!(app.status.contains("agent"));
        assert_eq!(app.editor.text(), "/move ..");
        assert!(rx.try_recv().is_err());
        assert!(!app.pending && !app.switching);
    }

    #[test]
    fn a_move_to_the_current_folder_settles_the_command_without_an_error() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut app = attached();
        enter(&mut app, "/move", &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::Move { .. })));
        assert!(app.pending && app.switching);
        app.update(Update::MoveUnchanged("Already here.".into()));
        assert_eq!(app.status, "Already here.");
        assert!(app.editor.is_empty() && !app.switching && !app.pending);
    }

    #[test]
    fn invalid_move_keeps_the_draft_and_sends_nothing() {
        let (tx, mut rx) = mpsc::channel(1);
        let mut app = attached();
        for text in ["/move 'incomplete", "/move ''"] {
            enter(&mut app, text, &tx);
            assert_eq!(app.editor.text(), text);
        }
        app.ephemeral = true;
        enter(&mut app, "/move", &tx);
        assert_eq!(app.editor.text(), "/move");
        assert!(rx.try_recv().is_err());
        assert!(!app.pending && !app.switching);
    }

    #[test]
    fn typing_env_arguments_offers_refresh_and_tab_completes_it() {
        let mut app = attached();
        assert_eq!(
            app.environment_arguments("  re")
                .unwrap()
                .into_iter()
                .map(|item| item.value)
                .collect::<Vec<_>>(),
            ["refresh"]
        );
        assert!(app.environment_arguments("x").is_none());
        let (tx, mut rx) = mpsc::channel(4);
        for ch in "/env r".chars() {
            app.key(key(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
        }
        let menu: Vec<String> = app
            .input
            .menu
            .render(80, Default::default(), Default::default())
            .iter()
            .map(|line| line.to_string().trim_end().to_owned())
            .collect();
        assert_eq!(menu, ["→ refresh"]);
        app.key(key(KeyCode::Tab, KeyModifiers::NONE), &tx);
        assert_eq!(app.editor.text(), "/env refresh");
        assert!(rx.try_recv().is_err(), "Tab completed without submitting");
    }

    #[test]
    fn env_shows_the_workers_report_with_bold_heading_and_dim_labels() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(4);
        let id = app.session.as_ref().unwrap().id;
        enter(&mut app, "/env", &tx);
        assert!(
            matches!(rx.try_recv(), Ok(Action::ShowEnvironment(session_id)) if session_id == id)
        );
        assert!(app.pending);
        assert!(app.editor.is_empty());

        let mut session = app.session.clone().unwrap();
        session.cwd = "/Users/sam/work/quip".into();
        session.binding = Some(SessionBinding {
            environment_revision: 2,
            environment_bound_at: 1_796_825_007_000,
            environment_source: EnvironmentSource::Refreshed,
            cwd_override: Some("/Users/sam/work/quip-moved".into()),
        });
        let report = |session: Session| {
            Update::Environment(Box::new(crate::network::EnvironmentReport {
                session,
                snapshot: SnapshotState::Loaded {
                    variables: 61,
                    differing: 3,
                },
            }))
        };
        // A report about a chat no longer shown is dropped.
        let mut other = session.clone();
        other.id = SessionId::new();
        app.update(report(other));
        assert!(!app.pending);
        assert!(
            !screen(&mut app)
                .iter()
                .any(|row| row.contains("Environment"))
        );

        app.pending = true;
        app.update(report(session));
        assert!(!app.pending);
        let rows = screen(&mut app);
        let start = rows
            .iter()
            .position(|row| row == " Environment")
            .expect("the heading is shown");
        assert_eq!(rows[start + 1], "");
        assert!(
            rows[start + 2].starts_with(" Revision: 2 (refreshed 20"),
            "{rows:?}"
        );
        assert_eq!(
            rows[start + 3..start + 7],
            [
                " Variables: 61",
                " Directory: /Users/sam/work/quip",
                " Directory override: /Users/sam/work/quip-moved",
                " This terminal: 3 variables differ. Use /env refresh to replace the snapshot.",
            ]
        );
        let spans: Vec<_> = app
            .transcript
            .rows(80)
            .iter()
            .flat_map(|row| row.spans.clone())
            .collect();
        assert!(spans.iter().any(|span| {
            span.content == "Environment"
                && span
                    .style
                    .add_modifier
                    .contains(ratatui::style::Modifier::BOLD)
        }));
        for label in [
            "Revision: ",
            "Variables: ",
            "Directory override: ",
            "This terminal: ",
        ] {
            assert!(
                spans
                    .iter()
                    .any(|span| span.content == label && span.style == crate::palette::role("dim")),
                "{label} is dim"
            );
        }
        assert!(app.transcript.rows(24).iter().all(|row| row.width() <= 24));
    }

    #[test]
    fn env_refresh_reports_the_workers_outcome() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(4);
        let id = app.session.as_ref().unwrap().id;
        enter(&mut app, "/env refresh", &tx);
        assert!(
            matches!(rx.try_recv(), Ok(Action::RefreshEnvironment(session_id)) if session_id == id)
        );
        assert!(app.pending);
        assert_eq!(app.status, "Refreshing the environment...");
        let done = "Environment refreshed (revision 2). It applies from the next turn.";
        app.update(Update::EnvironmentRefreshed(done.into()));
        assert!(!app.pending);
        assert!(app.status.is_empty());
        assert!(
            screen(&mut app)
                .iter()
                .any(|row| row == &format!(" {done}"))
        );

        enter(&mut app, "/env refresh", &tx);
        assert!(rx.try_recv().is_ok());
        let refused = "This terminal's SHELL is not an existing absolute file; the environment was not refreshed.";
        app.update(Update::Error {
            message: refused.into(),
            draft: None,
        });
        assert!(!app.pending);
        assert_eq!(app.status, refused);
        assert!(app.editor.is_empty());
    }

    #[test]
    fn an_ephemeral_chat_reports_without_the_worker_and_cannot_be_refreshed() {
        let mut app = attached();
        app.ephemeral = true;
        let (tx, mut rx) = mpsc::channel(4);
        enter(&mut app, "/env", &tx);
        assert!(rx.try_recv().is_err());
        assert!(!app.pending);
        let rows = screen(&mut app);
        let start = rows.iter().position(|row| row == " Environment").unwrap();
        // Wrapped at a space, as the report's lines are.
        assert_eq!(
            rows[start + 2..start + 4],
            [
                " Ephemeral chats keep their environment in daemon memory; it cannot be",
                " refreshed.",
            ]
        );
        enter(&mut app, "/env refresh", &tx);
        assert!(rx.try_recv().is_err());
        assert!(!app.pending);
        assert_eq!(app.status, EPHEMERAL_REFRESH);
    }

    #[test]
    fn env_takes_only_refresh_and_needs_a_chat() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(4);
        enter(&mut app, "/env purge", &tx);
        assert!(rx.try_recv().is_err());
        assert_eq!(app.status, "Usage: /env [refresh]");
        assert!(app.editor.is_empty());

        let mut app = App::default();
        assert!(!app.command("/env", &tx));
        assert!(rx.try_recv().is_err());
        assert!(!app.pending);
        assert!(
            screen(&mut app)
                .iter()
                .any(|row| row.trim() == "No chat attached.")
        );
    }

    #[test]
    fn env_shows_no_name_or_value_of_the_snapshot_or_this_terminal() {
        use std::{ffi::OsString, os::unix::fs::PermissionsExt};
        let directory = tempfile::tempdir().unwrap();
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let state = directory.path();
        // Each marker is a fresh ID's 32 hexadecimal digits, in names upper
        // case.
        let marker = || SessionId::new().to_string().replace('-', "");
        let (value, other, tail) = (marker(), marker(), marker());
        let (name, added) = (marker().to_uppercase(), marker().to_uppercase());
        let hostile = format!("\"\n }}{tail}");
        let variables = |pairs: Vec<(String, &str)>| -> Vec<(OsString, OsString)> {
            pairs
                .into_iter()
                .map(|(name, value)| (name.into(), value.into()))
                .collect()
        };
        let store = quip_runtime::EnvironmentStore::open(state).unwrap();
        let snapshot = store
            .save(variables(vec![
                ("QUIP_PRIVACY_MARKER".into(), &value),
                (format!("QUIP_PRIVACY_NAME_{name}"), &value),
                ("QUIP_PRIVACY_HOSTILE".into(), &hostile),
            ]))
            .unwrap();
        // This terminal changes one value, drops the marked name and adds
        // another.
        let current = variables(vec![
            ("QUIP_PRIVACY_MARKER".into(), &other),
            (format!("QUIP_PRIVACY_ADDED_{added}"), &other),
            ("QUIP_PRIVACY_HOSTILE".into(), &hostile),
        ]);
        let markers = [&value, &other, &tail, &name, &added];

        let mut app = attached();
        let (tx, _rx) = mpsc::channel(4);
        let session = app.session.clone().unwrap();
        let show = |app: &mut App, report: SnapshotState| {
            enter(app, "/env", &tx);
            app.update(Update::Environment(Box::new(
                crate::network::EnvironmentReport {
                    session: session.clone(),
                    snapshot: report,
                },
            )));
            let mut drawn = drawn_screen(app, 80, 40);
            drawn.push_str(&drawn_screen(app, 30, 40));
            drawn
        };
        let loaded = crate::network::compare(state, Some(snapshot), current.clone());
        assert_eq!(
            loaded,
            SnapshotState::Loaded {
                variables: 3,
                differing: 3,
            }
        );
        let drawn = show(&mut app, loaded);
        assert!(drawn.contains("Variables: 3"), "{drawn}");
        assert!(drawn.contains("3 variables differ"), "{drawn}");
        // A snapshot file that holds markers but cannot be read is named as
        // such, and none of it is shown either.
        let path = state.join("environments").join(format!("{snapshot}.json"));
        std::fs::write(&path, format!("{{\"{name}\": \"{value}")).unwrap();
        let invalid = crate::network::compare(state, Some(snapshot), current);
        assert_eq!(
            invalid,
            SnapshotState::Unusable(EnvironmentProblem::Invalid)
        );
        let drawn = format!("{drawn}{}", show(&mut app, invalid));
        assert!(drawn.contains("snapshot invalid"), "{drawn}");
        let compact: String = drawn.split_whitespace().collect();
        for marker in markers {
            assert!(!compact.contains(marker.as_str()), "{drawn}");
        }
        assert!(!drawn.contains("QUIP_PRIVACY"), "{drawn}");
    }
}
