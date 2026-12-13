//! Slash commands from native extensions, following the upstream extension command UI.
//! See ../UPSTREAM-LICENSE for the upstream MIT notice.

use super::{App, completion};
use crate::{network::Action, transcript::safe_text};
use quip_types::{
    ExtensionCommandInfo, ExtensionCommandList, ExtensionCommandOutcome, ExtensionCommandRequest,
    MAX_EXTENSION_COMMAND_ARGUMENT_BYTES,
};
use tokio::sync::mpsc;

impl App {
    /// Built-ins keep their names. Upstream skips a colliding extension command in
    /// autocomplete and reports it instead of letting it shadow the built-in.
    /// A list the client could not fetch is recorded under `[Extension issues]`
    /// without replacing the status line.
    pub(super) fn set_extension_commands(&mut self, result: Result<ExtensionCommandList, String>) {
        self.extension_commands_listed();
        let (commands, mut diagnostics, quiet) = match result {
            Ok(list) => (list.commands, list.diagnostics, false),
            Err(message) => (
                Vec::new(),
                vec![format!("Extension commands are unavailable: {message}")],
                true,
            ),
        };
        let commands: Vec<_> = commands
            .into_iter()
            .filter(|command| {
                let reserved = completion::is_builtin(&command.name);
                if reserved {
                    diagnostics.push(format!(
                        "Extension command '/{}' conflicts with built-in interactive command. Skipping in autocomplete.",
                        command.name
                    ));
                }
                !reserved
            })
            .collect();
        let menu_open = self.input.menu.open();
        self.input.menu.set_extension_commands(&commands);
        self.extension_commands = commands;
        if menu_open {
            self.refresh_completion();
        }
        // A tab becomes three spaces, as the reference agent's listing draws
        // it.
        self.extension_issues = diagnostics
            .iter()
            .map(|issue| safe_text(&issue.replace('\t', "   ")))
            .collect();
        if !quiet && let Some(issue) = self.extension_issues.first() {
            self.status = match self.extension_issues.len() {
                1 => issue.clone(),
                // The section is at the top of the transcript, and Ctrl+O
                // lists it.
                count
                    if self
                        .keymap
                        .keys(crate::keymap::Action::AppToolsExpand)
                        .is_empty() =>
                {
                    format!("{issue} ({} more under [Extension issues])", count - 1)
                }
                count => format!(
                    "{issue} ({} more under [Extension issues]; {} shows them)",
                    count - 1,
                    self.keymap.text(crate::keymap::Action::AppToolsExpand)
                ),
            };
        }
    }

    /// Takes the commands listed again after the agent permissions changed.
    /// The status line keeps naming that change, with any issues under
    /// ctrl+o, and a list the client could not fetch keeps the commands.
    pub(super) fn refresh_extension_commands(
        &mut self,
        result: Result<ExtensionCommandList, String>,
    ) {
        self.extension_commands_listed();
        if let Ok(list) = result {
            let status = std::mem::take(&mut self.status);
            self.set_extension_commands(Ok(list));
            self.status = status;
        }
    }

    /// Returns the extension, command name, and raw arguments for an input
    /// that names one of this chat's extension commands.
    pub(super) fn extension_command<'a>(
        &self,
        input: &'a str,
    ) -> Option<(String, &'a str, &'a str)> {
        let invocation = input.strip_prefix('/')?;
        let (name, arguments) = invocation
            .split_once(char::is_whitespace)
            .unwrap_or((invocation, ""));
        if completion::is_builtin(name) {
            return None;
        }
        self.extension_commands
            .iter()
            .find(|command| command.name == name)
            .map(|command: &ExtensionCommandInfo| (command.extension.clone(), name, arguments))
    }

    pub(super) fn run_extension_command(
        &mut self,
        extension: String,
        command: &str,
        arguments: &str,
        actions: &mpsc::Sender<Action>,
    ) -> bool {
        let Some(session_id) = self.session.as_ref().map(|session| session.id) else {
            self.status = "Open a chat before running an extension command.".into();
            return false;
        };
        if arguments.len() > MAX_EXTENSION_COMMAND_ARGUMENT_BYTES {
            self.status = "Extension command arguments exceed 16 KiB.".into();
            return false;
        }
        if self.extension_running.is_some() {
            self.status = match self.keymap.display(crate::keymap::Action::AppInterrupt) {
                "" => "An extension command is still running. Wait for it to finish.".into(),
                key => format!("An extension command is still running. Press {key} to cancel it."),
            };
            return false;
        }
        let status = format!("Running /{command}...");
        let request = ExtensionCommandRequest {
            session_id,
            extension,
            command: command.to_owned(),
            arguments: arguments.to_owned(),
        };
        if self.send(actions, Action::RunExtensionCommand(request)) {
            let text = self.editor.take();
            self.editor.record_history(&text);
            self.scroll.scroll_to_end();
            self.status = status;
            self.extension_running = Some(command.to_owned());
        }
        false
    }

    pub(super) fn cancel_extension_command(&mut self, actions: &mpsc::Sender<Action>) {
        let Some(session_id) = self.session.as_ref().map(|session| session.id) else {
            return;
        };
        if self.send(actions, Action::CancelExtensionCommand(session_id))
            && let Some(command) = &self.extension_running
        {
            self.status = format!("Cancelling /{command}...");
        }
    }

    /// Output appears as a dim notice, errors in the error color, and panels
    /// as custom message cards. None of it enters model context.
    pub(super) fn show_extension_outcome(
        &mut self,
        command: &str,
        result: Result<ExtensionCommandOutcome, String>,
    ) {
        if self.extension_running.as_deref() == Some(command) {
            self.extension_running = None;
        }
        self.status.clear();
        self.scroll.scroll_to_end();
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(message) => {
                self.transcript
                    .add_error(format!("Extension \"command:{command}\" error: {message}"));
                return;
            }
        };
        if let Some(failure) = outcome.failure {
            self.transcript.add_error(format!(
                "Extension \"command:{}\" error: {failure}",
                outcome.command
            ));
            return;
        }
        let output = outcome.output.trim_end();
        if !output.is_empty() {
            if outcome.is_error {
                self.transcript.add_error(format!("Error: {output}"));
            } else {
                self.transcript.add_notice(output.to_owned(), false);
            }
        }
        if let Some(panel) = outcome.panel {
            self.transcript
                .add_panel(&panel.extension, &panel.title, &panel.lines);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::attached;
    use super::*;
    use crate::transcript::TranscriptTheme;
    use quip_types::ExtensionPanel;
    use ratatui::style::{Color, Style};

    fn hello() -> ExtensionCommandInfo {
        ExtensionCommandInfo {
            extension: "hello".into(),
            name: "hello".into(),
            description: "Greet someone".into(),
            argument_hint: Some("[name]".into()),
        }
    }

    fn rows(app: &mut App) -> Vec<String> {
        app.transcript
            .rows(60)
            .iter()
            .map(|line| line.to_string().trim().to_owned())
            .collect()
    }

    #[test]
    fn extension_commands_run_before_templates_and_never_shadow_built_ins() {
        let mut app = attached();
        let session_id = app.session.as_ref().unwrap().id;
        let reserved = ExtensionCommandInfo {
            name: "reload".into(),
            ..hello()
        };
        app.update(crate::network::Update::ExtensionCommands {
            session_id,
            result: Ok(ExtensionCommandList {
                commands: vec![hello(), reserved],
                diagnostics: Vec::new(),
            }),
        });
        assert_eq!(app.extension_commands, [hello()]);
        // The upstream wording for a command that collides with a built-in.
        assert_eq!(
            app.status,
            "Extension command '/reload' conflicts with built-in interactive command. Skipping in autocomplete."
        );
        assert_eq!(app.extension_issues, [app.status.clone()]);
        app.resources.templates = vec![quip_types::PromptTemplateInfo {
            name: "hello".into(),
            description: String::new(),
            argument_hint: None,
            path: "hello.md".into(),
            scope: None,
        }];

        let (actions, mut messages) = mpsc::channel(4);
        app.editor.set_text("/hello  Ada Lovelace ").unwrap();
        assert!(!app.submit(&actions, quip_types::QueuedInputKind::Steering));
        let Ok(Action::RunExtensionCommand(request)) = messages.try_recv() else {
            panic!("expected an extension command");
        };
        assert_eq!(
            request,
            ExtensionCommandRequest {
                session_id,
                extension: "hello".into(),
                command: "hello".into(),
                arguments: " Ada Lovelace ".into(),
            }
        );
        assert!(app.editor.is_empty());
        assert_eq!(app.status, "Running /hello...");
        assert_eq!(app.extension_running.as_deref(), Some("hello"));

        // Built-ins still win, and oversized arguments never leave the client.
        assert_eq!(app.extension_command("/reload now"), None);
        app.editor
            .set_text(&format!("/hello {}", "x".repeat(16 * 1024 + 1)))
            .unwrap();
        assert!(!app.submit(&actions, quip_types::QueuedInputKind::Steering));
        assert!(messages.try_recv().is_err());
        assert_eq!(app.status, "Extension command arguments exceed 16 KiB.");

        // One command runs at a time.
        app.editor.set_text("/hello Grace").unwrap();
        assert!(!app.submit(&actions, quip_types::QueuedInputKind::Steering));
        assert!(messages.try_recv().is_err());
        assert_eq!(
            app.status,
            "An extension command is still running. Press Escape to cancel it."
        );
        assert_eq!(app.editor.text(), "/hello Grace");

        // Another chat's list is ignored, and attaching clears the commands.
        app.update(crate::network::Update::ExtensionCommands {
            session_id: quip_types::SessionId::new(),
            result: Ok(ExtensionCommandList::default()),
        });
        assert_eq!(app.extension_commands.len(), 1);
        let app = attached();
        assert!(app.extension_commands.is_empty());
        assert_eq!(app.extension_command("/hello"), None);
    }

    #[test]
    fn escape_cancels_a_running_command() {
        let mut app = attached();
        let session_id = app.session.as_ref().unwrap().id;
        app.update(crate::network::Update::ExtensionCommands {
            session_id,
            result: Ok(ExtensionCommandList {
                commands: vec![hello()],
                diagnostics: Vec::new(),
            }),
        });
        let (actions, mut messages) = mpsc::channel(4);
        app.editor.set_text("/hello").unwrap();
        app.submit(&actions, quip_types::QueuedInputKind::Steering);
        assert!(matches!(
            messages.try_recv(),
            Ok(Action::RunExtensionCommand(_))
        ));
        app.key(
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Esc,
                crossterm::event::KeyModifiers::NONE,
            ),
            &actions,
        );
        assert!(matches!(
            messages.try_recv(),
            Ok(Action::CancelExtensionCommand(id)) if id == session_id
        ));
        assert_eq!(app.status, "Cancelling /hello...");
        app.update(crate::network::Update::ExtensionCommandCancelled {
            session_id,
            command: "hello".into(),
        });
        assert_eq!(app.status, "Cancelled /hello.");
        assert_eq!(app.extension_running, None);
        // A finished command clears the running state too.
        app.editor.set_text("/hello").unwrap();
        app.submit(&actions, quip_types::QueuedInputKind::Steering);
        assert!(app.extension_running.is_some());
        app.update(crate::network::Update::ExtensionCommand {
            session_id,
            command: "hello".into(),
            result: Err("daemon connection timed out".into()),
        });
        assert_eq!(app.extension_running, None);
    }

    #[test]
    fn list_failures_are_issues_without_replacing_the_status() {
        let mut app = attached();
        let session_id = app.session.as_ref().unwrap().id;
        app.status = "Attached.".into();
        app.update(crate::network::Update::ExtensionCommands {
            session_id,
            result: Err("daemon has no configured inference endpoint".into()),
        });
        assert_eq!(app.status, "Attached.");
        assert_eq!(
            app.extension_issues,
            ["Extension commands are unavailable: daemon has no configured inference endpoint"]
        );
        // Extension failures from the daemon replace the status line.
        app.update(crate::network::Update::ExtensionCommands {
            session_id,
            result: Ok(ExtensionCommandList {
                commands: Vec::new(),
                diagnostics: vec![
                    "Extension broken: extension could not start: NotFound".into(),
                    "Extension slow: extension handshake failed: timed out".into(),
                ],
            }),
        });
        assert_eq!(
            app.status,
            "Extension broken: extension could not start: NotFound (1 more under [Extension issues]; ctrl+o shows them)"
        );
        assert_eq!(app.extension_issues.len(), 2);
    }

    #[test]
    fn outcomes_render_notices_errors_and_a_custom_message_panel() {
        let mut app = attached();
        let theme = TranscriptTheme {
            custom: Style::new().bg(Color::Blue),
            error: Style::new().fg(Color::Red),
            ..TranscriptTheme::default()
        };
        app.transcript.set_theme(theme);
        let session_id = app.session.as_ref().unwrap().id;
        app.status = "Running /hello...".into();
        app.update(crate::network::Update::ExtensionCommand {
            session_id,
            command: "hello".into(),
            result: Ok(ExtensionCommandOutcome {
                extension: "hello".into(),
                command: "hello".into(),
                output: "Hello, Ada!\n".into(),
                is_error: false,
                panel: Some(ExtensionPanel {
                    extension: "hello".into(),
                    name: "status".into(),
                    title: "Hello extension".into(),
                    lines: vec!["Greetings: 1".into(), "Escape: \u{1b}[31mred".into()],
                }),
                failure: None,
            }),
        });
        assert!(app.status.is_empty());
        let lines = app.transcript.rows(60).to_vec();
        let text: Vec<_> = lines
            .iter()
            .map(|line| line.to_string().trim().to_owned())
            .collect();
        let card = text
            .iter()
            .position(|line| line == "[hello] Hello extension")
            .expect("panel title");
        assert_eq!(
            text[card - 2..],
            [
                "",
                "",
                "[hello] Hello extension",
                "",
                "Greetings: 1",
                "Escape: red",
                "",
            ]
        );
        assert!(text.contains(&"Hello, Ada!".to_owned()));
        for line in &lines[card - 1..] {
            assert_eq!(line.style.bg, Some(Color::Blue), "{line:?}");
        }

        for (result, expected) in [
            (
                Ok(ExtensionCommandOutcome {
                    extension: "hello".into(),
                    command: "hello".into(),
                    output: "name is required".into(),
                    is_error: true,
                    panel: None,
                    failure: None,
                }),
                "Error: name is required",
            ),
            (
                Ok(ExtensionCommandOutcome {
                    extension: "hello".into(),
                    command: "hello".into(),
                    output: String::new(),
                    is_error: false,
                    panel: None,
                    failure: Some("extension returned undeclared panel secret".into()),
                }),
                "Extension \"command:hello\" error: extension returned undeclared panel secret",
            ),
            (
                Err("daemon connection timed out".into()),
                "Extension \"command:hello\" error: daemon connection timed out",
            ),
        ] {
            app.update(crate::network::Update::ExtensionCommand {
                session_id,
                command: "hello".into(),
                result,
            });
            let lines = app.transcript.rows(120).to_vec();
            let line = lines
                .iter()
                .find(|line| line.to_string().trim() == expected)
                .unwrap_or_else(|| panic!("missing {expected}: {:?}", rows(&mut app)));
            assert!(
                line.spans
                    .iter()
                    .any(|span| span.style.fg == Some(Color::Red)),
                "{line:?}"
            );
        }
    }
}
