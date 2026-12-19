//! The upstream direct shell editor and its provisional cards while the daemon journals the result.
use super::*;

impl App {
    pub(super) fn running_shell(&self) -> Option<&UserShellRecord> {
        self.shells
            .iter()
            .find(|shell| shell.status == UserShellStatus::Running)
    }

    pub(super) fn shell_draft(&self) -> bool {
        let input = self.editor.text().trim_start();
        input.starts_with('!')
            && self.editor.queued.is_none()
            && !self
                .session
                .as_ref()
                .is_some_and(|session| self.attachments.starts_with_attachment(session.id, input))
    }

    pub(super) fn submit_shell(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        let text = self.editor.text().trim();
        let Some(after_bang) = text.strip_prefix('!') else {
            return false;
        };
        let (command, exclude_from_context) = match after_bang.strip_prefix('!') {
            Some(command) => (command.trim(), true),
            None => (after_bang.trim(), false),
        };
        if command.is_empty() {
            return false;
        }
        if self.running_shell().is_some() {
            self.status = match self.keymap.text(crate::keymap::Action::AppInterrupt) {
                "" => "A bash command is already running. Wait for it to finish.".into(),
                key => {
                    format!("A bash command is already running. Press {key} to cancel it first.")
                }
            };
            return true;
        }
        let (Some(session), Some(branch)) = (&self.session, &self.branch) else {
            self.status = "Open a chat before running a shell command.".into();
            return true;
        };
        if session.active_branch != branch.id || branch.session_id != session.id {
            self.status = "The active branch changed. Wait for it to refresh and retry.".into();
            return true;
        }
        let request = UserShellRequest {
            id: CommandId::new(),
            session_id: session.id,
            branch_id: branch.id,
            command: command.into(),
            exclude_from_context,
        };
        let draft = text.to_owned();
        if self.send(actions, Action::RunShell(request.clone())) {
            self.editor.record_history(&draft);
            self.editor.take();
            self.scroll.scroll_to_end();
            self.status.clear();
            self.update_shell(UserShellRecord {
                request,
                status: UserShellStatus::Running,
                output: String::new(),
                truncated: false,
                artifact: None,
                output_offset: 0,
                printed_bytes: None,
                output_raw_end: None,
            });
        }
        true
    }

    pub(super) fn cancel_shell(&mut self, actions: &mpsc::Sender<Action>) {
        if self.cancel_first_shell() {
            return;
        }
        if let Some(shell) = self.running_shell() {
            self.send(
                actions,
                Action::CancelShell {
                    scope: shell.request.scope(),
                    id: shell.request.id,
                },
            );
        }
    }

    pub(super) fn update_shell(&mut self, record: UserShellRecord) {
        if self.branch.as_ref().is_none_or(|branch| {
            branch.id != record.request.branch_id || branch.session_id != record.request.session_id
        }) {
            return;
        }
        if self.status == "Reconnecting to the shell command..." {
            self.status.clear();
        }
        let id = record.request.id;
        if self.transcript.contains_node(NodeId(id.0)) {
            self.shells.retain(|shell| shell.request.id != id);
        } else if let Some(current) = self.shells.iter_mut().find(|shell| shell.request.id == id) {
            *current = record;
        } else {
            // The history window also shows at most 200 nodes. Finished shells may
            // stack up while an assistant tool group keeps the journal tail open.
            if self.shells.len() == 200 {
                self.shells.remove(0);
            }
            self.shells.push(record);
        }
    }

    pub(super) fn shell_problem(&mut self, request: UserShellRequest, message: String) {
        if self.shells.iter().any(|shell| shell.request == request) {
            self.shells.retain(|shell| shell.request.id != request.id);
            self.status = safe_text(&message);
            if self.editor.is_empty() {
                let prefix = if request.exclude_from_context {
                    "!!"
                } else {
                    "!"
                };
                let _ = self
                    .editor
                    .set_text(&format!("{prefix}{}", request.command));
            }
        }
    }
}
