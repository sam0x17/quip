//! Guard the ordinary event path. It cannot promote bytes already delivered
//! through a public channel into a secret. A rejected opener suppresses its
//! remaining keys until a separate dismissal, even across a focus change.
#[cfg(test)]
use super::protected::Recovery;
use super::{App, input};
#[cfg(test)]
use crate::terminal::input::Feedback;
use crate::terminal::markers::{PublicStream, marked};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

pub(super) const DISCARDED: &str = "Secret input discarded. Press Ctrl+G to continue.";

#[derive(Default)]
pub(super) struct Guard {
    stream: PublicStream,
    pub(super) blocked: bool,
}

impl App {
    pub(in crate::app) fn discard_public_input(&mut self) {
        self.public_input.blocked = true;
        self.public_input.stream = PublicStream::default();
        #[cfg(test)]
        {
            self.protected.feedback = Some(Feedback::Blocked);
            self.protected.recovery = Recovery::Dismiss;
        }
        self.attachments.paste = None;
        self.attachments.cancel();
        self.input.edit_external = false;
        self.input.menu.close();
        self.input.disarm_close();
        self.cancel_early_enter();
        self.status = DISCARDED.into();
    }

    pub(in crate::app) fn reject_public_draft(&mut self, text: &str) -> bool {
        if self.public_input.blocked || marked(text) {
            self.discard_public_input();
            return true;
        }
        false
    }

    pub(in crate::app) fn reject_public_insert(&mut self, text: &str) -> bool {
        if self.public_input.blocked || self.editor.check_insertion(text).is_err() {
            self.discard_public_input();
            return true;
        }
        false
    }

    /// Clipboard text is delivered asynchronously, outside the terminal
    /// event stream. Keep any partial introducer across focus changes too.
    pub(in crate::app) fn reject_clipboard_text(&mut self, text: &str) -> bool {
        if self.reject_public_insert(text) {
            return true;
        }
        let start = self
            .editor
            .selection()
            .map_or(self.editor.cursor(), |range| range.start);
        if self
            .public_input
            .stream
            .opens(&self.editor.text()[..start], text)
        {
            self.discard_public_input();
            return true;
        }
        false
    }

    pub(in crate::app) fn public_event(&mut self, event: &Event) -> bool {
        if self.public_input.blocked {
            match event {
                Event::Key(KeyEvent {
                    kind: KeyEventKind::Press,
                    code: KeyCode::Char('g'),
                    modifiers,
                    ..
                }) if *modifiers == KeyModifiers::CONTROL => {
                    self.public_input = Guard::default();
                    #[cfg(test)]
                    {
                        self.protected.feedback = None;
                    }
                    self.status.clear();
                }
                Event::FocusGained | Event::FocusLost | Event::Resize(..) => return false,
                _ => {}
            }
            return true;
        }
        #[cfg(any(test, feature = "native-secrets"))]
        if self.protected.reader {
            // The raw stream follows consumed and cancelled markers itself.
            return false;
        }
        let mut encoded = [0; 4];
        let text: &str = match event {
            Event::Paste(text) => text,
            Event::Key(key) if key.kind != KeyEventKind::Release => {
                if let Some(ch) = input::printable(*key) {
                    ch.encode_utf8(&mut encoded)
                } else if input::raw_newline(*key) || key.code == KeyCode::Enter {
                    "\n"
                } else if key.code == KeyCode::Tab {
                    "\t"
                } else {
                    return false;
                }
            }
            _ => return false,
        };
        let mut stream = std::mem::take(&mut self.public_input.stream);
        let (editor, _) = self.recipient();
        let start = editor
            .selection()
            .map_or(editor.cursor(), |range| range.start);
        let reject =
            stream.opens(&editor.text()[..start], text) || editor.check_insertion(text).is_err();
        if reject {
            self.discard_public_input();
        } else {
            self.public_input.stream = stream;
        }
        reject
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::{attachments::Pasted, completion, search::Search, tests::attached},
        editor::QueuedText,
        network::Update,
        terminal::markers::{marked, marked_edit},
    };
    use quip_types::QueuedInputKind;
    use tokio::sync::mpsc;

    fn key(ch: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)
    }

    fn dismiss(app: &mut App) {
        let (tx, _rx) = mpsc::channel(1);
        let mut control = KeyEvent::new(KeyCode::Char('g'), KeyModifiers::CONTROL);
        control.kind = KeyEventKind::Repeat;
        app.key(control, &tx);
        assert!(app.protected.reserved());
        control.kind = KeyEventKind::Press;
        app.key(control, &tx);
        assert!(!app.protected.reserved());
    }

    #[test]
    fn openings_are_reserved_before_and_after_normalizing_controls() {
        for text in [
            "secret`",
            "before secret```\nfixture\n```",
            "notes /secret\u{2002}fixture",
            "/secret\u{feff}fixture",
            "secr\x1b[32met`fixture",
            "/se\x00cret\tfixture",
            "\x1b]secret`fixture\x07",
            "/secret\u{85}fixture",
            "/secret",
        ] {
            assert!(marked(text));
        }
        for text in [
            "[secret 1]",
            "{{SECRET_ID=demo-123}}",
            "a secret",
            "/secrets",
            "/secretly",
            "/secrets/more",
        ] {
            assert!(!marked(text));
        }
        assert!(!marked_edit("", "/secret", ""));
        assert!(completion::is_builtin("secret"));
        assert!(crate::prompt_template_name("/secret x").is_none());
        assert_eq!(crate::prompt_template_name("/secrets x"), Some("secrets"));
    }

    #[test]
    fn ordinary_paste_rejects_every_split_and_absorbs_the_rest_until_dismissed() {
        let (tx, mut rx) = mpsc::channel(4);
        for introducer in ["secret`", "secret```", "/secret ", "sec\x1b[0mret`"] {
            for first in 0..=introducer.len() {
                for second in first..=introducer.len() {
                    let mut app = attached();
                    app.upgrade_required = true;
                    for part in [
                        &introducer[..first],
                        &introducer[first..second],
                        &introducer[second..],
                    ] {
                        app.event(Event::Paste(part.into()), &tx);
                    }
                    assert_eq!(app.protected.feedback(), Some(Feedback::Blocked));
                    let draft = app.editor.text().to_owned();
                    app.event(Event::FocusLost, &tx);
                    app.event(Event::FocusGained, &tx);
                    app.event(Event::Paste("fixture".into()), &tx);
                    app.key(key('x'), &tx);
                    app.event(
                        Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
                        &tx,
                    );
                    assert_eq!(app.editor.text(), draft);
                    assert!(rx.try_recv().is_err());
                    assert!(app.snapshot_for_update().is_none());
                    assert!(!app.status.contains("fixture"));
                    dismiss(&mut app);
                    app.key(key('s'), &tx);
                    assert_eq!(app.editor.text(), format!("{draft}s"));
                }
            }
        }
    }

    #[test]
    fn printable_suspend_shortcut_cannot_hide_a_marker_from_the_stream() {
        use crate::keymap::{Action::AppSuspend, Keymap};
        let mut app = attached();
        app.set_keymap(Keymap::test_bindings(&[(AppSuspend, "r")]));
        let (tx, mut rx) = mpsc::channel(4);
        for ch in "/secret fixture".chars() {
            app.event(Event::Key(key(ch)), &tx);
        }
        assert!(app.protected.reserved());
        assert!(!app.editor.text().contains("fixture"));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn public_macros_cannot_redirect_a_fragment_to_search_or_another_chat() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut app = attached();
        for ch in "secr".chars() {
            app.key(key(ch), &tx);
        }
        app.search = Some(Search::new(&app.keymap));
        app.event(Event::Paste("et`fixture".into()), &tx);
        assert!(app.protected.reserved());
        assert!(app.recipient().0.is_empty());
        app.search = None;
        assert_eq!(app.editor.text(), "secr");
        let lines = app.composed_lines(90, 20);
        assert!(lines.iter().any(|line| line.to_string().contains("Ctrl+G")));
        assert!(
            !lines
                .iter()
                .any(|line| line.to_string().contains("fixture"))
        );
        dismiss(&mut app);
        app.editor.set_text("/secret").unwrap();
        assert!(!app.submit(&tx, QueuedInputKind::FollowUp));
        dismiss(&mut app);
        app.editor.clear();
        assert!(!app.command("/secret fixture", &tx));
        assert!(app.protected.reserved());
        app.editor.history_previous();
        assert!(app.editor.is_empty());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn delayed_pastes_cancel_typeahead_without_sending_or_restoring_the_drop() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        app.attachments.reading = true;
        app.event(Event::Paste("sec".into()), &tx);
        app.event(Event::Paste("ret`fixture".into()), &tx);
        assert!(app.attachments.is_empty());
        dismiss(&mut app);

        app.editor.set_text("keep secret").unwrap();
        app.attachments.reading = true;
        app.event(
            Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            &tx,
        );
        assert!(!app.finish_paste(id, Pasted::Text("`fixture`".into())));
        assert!(app.attachments.is_empty());
        dismiss(&mut app);
        app.restore_drop_text(id, "`fixture`");
        assert_eq!(app.editor.text(), "keep secret");
        assert!(app.protected.reserved());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn clipboard_fragments_follow_the_stream_even_after_switching_editors() {
        let (tx, mut rx) = mpsc::channel(4);
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        assert!(app.finish_paste(id, Pasted::Text("secr".into())));
        app.search = Some(Search::new(&app.keymap));
        app.event(Event::Paste("et`FIXTURE`".into()), &tx);
        assert!(app.public_input.blocked);
        assert!(app.recipient().0.is_empty());
        assert!(rx.try_recv().is_err());
        dismiss(&mut app);
        app.search = None;
        assert_eq!(app.editor.text(), "secr");
    }

    #[test]
    fn normal_paths_prose_and_nearby_command_names_stay_public() {
        let (tx, _rx) = mpsc::channel(4);
        let mut app = attached();
        let ordinary = "A secret in docs/secret.txt and /secret/folder, /secrets and /secretary. Use {{SECRET_ID=demo-123}}.";
        app.event(Event::Paste(ordinary.into()), &tx);
        assert!(!app.public_input.blocked);
        assert_eq!(app.editor.text(), ordinary);
    }

    #[test]
    fn external_editing_and_status_cannot_copy_marked_fields() {
        let mut app = attached();
        app.editor.set_text("/secret").unwrap();
        assert!(app.prepare_external_editor().is_err());
        app.editor.set_text("left alone").unwrap();
        app.finish_external_edit(Ok("before secret`fixture`".into()));
        assert_eq!(app.editor.text(), "left alone");
        assert!(!app.status.contains("fixture"));
        dismiss(&mut app);
        app.update(Update::Status("problem /secret fixture".into()));
        assert!(!app.status.contains("fixture"));
        app.update(Update::Error {
            message: "secret`fixture`".into(),
            draft: None,
        });
        assert!(!app.status.contains("fixture"));
    }

    #[test]
    fn failed_submission_and_replacement_do_not_recover_a_marked_prompt() {
        for upgrade in [false, true] {
            let mut app = attached();
            app.editor.set_text("untouched").unwrap();
            let draft = Some("secret`fixture`".into());
            app.update(if upgrade {
                Update::Upgrade { draft }
            } else {
                Update::Error {
                    draft,
                    message: "unexpected".into(),
                }
            });
            assert!(app.rejected_for_update.is_none());
            assert_eq!(app.upgrade_required, upgrade);
            assert_eq!(app.editor.text(), "untouched");
            assert!(app.protected.reserved());
            dismiss(&mut app);
            app.editor.history_previous();
            assert_eq!(app.editor.text(), "untouched");
            app.editor
                .set_draft("/secret", Some(QueuedText::Literal))
                .unwrap();
            let (tx, mut rx) = mpsc::channel(1);
            assert!(!app.submit(&tx, QueuedInputKind::Steering));
            assert!(rx.try_recv().is_err());
        }
    }
}
