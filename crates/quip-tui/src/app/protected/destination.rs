//! Recognize markers at the actual insertion point even when the field
//! cannot accept a protected value. The kind distinguishes targets that
//! reuse an editor or happen to share a cursor and revision.
use super::{App, Screen};
use crate::editor::Editor;

impl App {
    pub(super) fn recipient(&self) -> (&Editor, &'static str) {
        // Follow the paste precedence in App::event. Non-text controls
        // keep the draft as conservative prefix context only. Their kind
        // never identifies a writable chat.
        let picker = self.screen == Screen::Picker;
        if self.viewing_image() {
            return (&self.editor, "image");
        }
        if self.restoring_inputs || self.input.queue_picker.is_some() {
            return (&self.editor, "queue");
        }
        if self.input.wake_picker.is_some() {
            return (&self.editor, "wake");
        }
        if self.input.observer.is_some() {
            return (&self.editor, "observer");
        }
        if self.loading_settings.is_some() {
            return (&self.editor, "settings");
        }
        if self.restart.open() {
            return (&self.editor, "restart");
        }
        if self.directory_prompt.is_some() || self.trust_open() || self.anonymous.prompt.is_some() {
            return (&self.editor, "startup");
        }
        if !picker && self.probe.modal.is_some() {
            return (&self.editor, "probe");
        }
        if let Some(search) = &self.search {
            return (search.input_editor(), "search");
        }
        if let Some(rename) = &self.rename_dialog {
            return (rename, "rename");
        }
        if self.import_prompt.is_some() {
            return (&self.editor, "import");
        }
        if self.delete_dialog.is_some() || self.picker_delete.is_some() {
            return (&self.editor, "delete");
        }
        if !picker {
            if let Some(dialog) = &self.login.dialog {
                return match dialog.input_editor() {
                    Some(editor) => (editor, "login-search"),
                    None => (&self.editor, "login-panel"),
                };
            }
            if self.models.install_open() || self.models.removal.is_some() {
                return (&self.editor, "model-install");
            }
            // The allocation tab accepts keys through the settings editor.
            if self.allocation_open() {
                return self
                    .settings
                    .as_ref()
                    .and_then(|modal| modal.input_editor())
                    .unwrap_or((&self.editor, "allocation"));
            }
            if let Some(modal) = &self.models.modal {
                if self.choosing_effort() {
                    return (&self.editor, "effort");
                }
                return modal.input_editor();
            }
            if let Some(selector) = &self.permissions.selector {
                return (selector.input_editor(), "permissions-search");
            }
            if let Some(modal) = &self.settings {
                return modal.input_editor().unwrap_or((&self.editor, "settings"));
            }
        }
        if self.mcp_takes_paste() || self.reload_shown() {
            return (&self.editor, "manager");
        }
        if let Some(tree) = &self.tree
            && !tree.summary_running()
        {
            return tree.input_editor().unwrap_or((&self.editor, "tree"));
        }
        let kind = if !picker {
            "chat"
        } else if self.picker_rename.is_some() {
            "picker-rename"
        } else {
            "picker"
        };
        (&self.editor, kind)
    }
}

#[test]
fn visible_fields_keep_their_own_insertion_point() {
    use crossterm::event::Event;
    let (actions, _received) = tokio::sync::mpsc::channel(1);
    let mut app = crate::app::tests::attached();
    app.editor.set_text("draft").unwrap();
    assert_eq!(app.recipient().1, "chat");
    app.rename_dialog = Some(Editor::new());
    app.event(Event::Paste("/secret".into()), &actions);
    assert_eq!(app.recipient().1, "rename");
    assert_eq!(app.recipient().0.text(), "/secret");
    app.search = Some(crate::app::search::Search::new(&app.keymap));
    app.event(Event::Paste("secret".into()), &actions);
    assert_eq!(app.recipient().1, "search");
    assert_eq!(app.recipient().0.text(), "secret");
    app.search = None;
    assert_eq!(app.recipient().0.text(), "/secret");
    assert_eq!(app.editor.text(), "draft");
}

#[test]
fn picker_reuses_the_chat_editor_but_has_distinct_targets() {
    let mut app = crate::app::tests::attached();
    let chat = app.recipient().1;
    app.screen = Screen::Picker;
    let picker = app.recipient().1;
    assert_ne!(chat, picker);
    app.picker_rename = Some((app.session.clone().unwrap(), String::new()));
    let (editor, rename) = app.recipient();
    assert_ne!(rename, picker);
    assert_ne!(rename, chat);
    assert!(std::ptr::eq(editor, &app.editor));
}
