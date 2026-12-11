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
            "refresh" if self.ephemeral => self.status = EPHEMERAL_REFRESH.into(),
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
}
