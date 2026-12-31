//! Choosing a queued message takes that exact input into the editor on
//! confirmation. Reopening a blocked chat only borrows its queued message.
use super::*;
use crossterm::event::KeyEvent;
use dialog::{ListKey, SelectItem, SelectList};

pub(super) const STALE: &str =
    "The queue or goal changed. Clear this draft to write a new message.";

pub(crate) fn public_item(item: &QueuedInput) -> bool {
    use crate::terminal::markers::marked;
    item.text.complete().is_some_and(|text| !marked(text))
        && item
            .expanded
            .as_ref()
            .is_none_or(|body| body.complete().is_some_and(|text| !marked(text)))
        && item.attachments.iter().all(|file| !marked(&file.label))
}

pub(super) fn masked_previews(mut items: Vec<QueuedInputPreview>) -> Vec<QueuedInputPreview> {
    // Keep the count and IDs. Hiding an entry would change which message
    // the blocked goal appears to own and could turn a list into a single item.
    for item in &mut items {
        mask_preview(item);
    }
    items
}

pub(super) fn mask_preview(item: &mut QueuedInputPreview) {
    for text in std::iter::once(&mut item.preview).chain(item.reply_during_tool.as_mut()) {
        if crate::terminal::markers::marked(text) {
            item.images.clear();
            zeroize::Zeroize::zeroize(text);
            text.push_str("[Secret input hidden]");
        }
    }
}

/// Keep the displayed order fixed while the executor or another terminal
/// can consume any of these messages.
pub(super) struct QueuePicker {
    session: SessionId,
    branch: BranchId,
    snapshot: Vec<QueuedInputPreview>,
    pub(super) list: SelectList,
}

impl App {
    /// A delivery or restore can remove a thumbnail before the next paint.
    pub(super) fn retain_queued_previews(
        &mut self,
        branch: Option<BranchId>,
        keep: impl Fn(&QueuedInputPreview) -> bool,
    ) {
        if let Some((shown, items)) = &mut self.input_queue
            && branch.is_none_or(|id| id == *shown)
        {
            items.retain(|item| {
                let retained = keep(item);
                if !retained && !item.images.is_empty() {
                    self.images.chat_frame = false;
                }
                retained
            });
        }
    }

    pub(super) fn editable_queue(&self) -> Option<(SessionId, BranchId, &[QueuedInputPreview])> {
        let session = self.session.as_ref()?;
        let (branch, items) = self.input_queue.as_ref()?;
        // Answered steering stays at the head until the tool finishes.
        // Leave only pending inputs in the picker and its saved snapshot.
        let first = items
            .iter()
            .position(|item| item.reply_during_tool.is_none())?;
        let items = &items[first..];
        if *branch != self.branch.as_ref()?.id
            || *branch != session.active_branch
            || self.pending
            || self.switching
            || self.restoring_inputs
            || !self.editor.is_empty()
            || self.editing_queued().is_some()
            || items
                .iter()
                .any(|item| item.id.is_none() || item.reply_during_tool.is_some())
        {
            return None;
        }
        Some((session.id, *branch, items))
    }

    pub(super) fn edit_queued(&mut self, actions: &mpsc::Sender<Action>) {
        let Some((session, branch, items)) = self.editable_queue() else {
            return;
        };
        if let [only] = items {
            if let Some(id) = only.id {
                self.restore_queued_inputs(actions, Some(id));
            }
            return;
        }
        let rows = items
            .iter()
            .enumerate()
            .map(|(index, item)| {
                // Keep delivery visible even when the preview is clipped.
                let kind = match item.kind {
                    QueuedInputKind::Steering => "Steering",
                    QueuedInputKind::FollowUp
                        if item.goal_id.is_some() && item.goal_id != self.displayed_goal_id() =>
                    {
                        "Previous goal"
                    }
                    QueuedInputKind::FollowUp if item.goal_id.is_some() => "Goal",
                    QueuedInputKind::FollowUp => "Follow-up",
                };
                SelectItem::new(
                    index.to_string(),
                    format!("{}. {kind} · {}", index + 1, item.preview.trim()),
                    "",
                )
            })
            .collect();
        let mut list = SelectList::new(rows, 6);
        list.set_selected_index(items.len() - 1);
        self.input.queue_picker = Some(QueuePicker {
            session,
            branch,
            snapshot: items.to_vec(),
            list,
        });
        self.reset_selection();
    }

    // Always offer a way out without taking an item. The shortcut that
    // opened the chooser is available even with both cancel keys unbound.
    pub(super) fn queue_cancel_action(&self) -> KeyAction {
        [KeyAction::TuiSelectCancel, KeyAction::AppClear]
            .into_iter()
            .find(|&action| !self.keymap.keys(action).is_empty())
            .unwrap_or(KeyAction::AppEditQueued)
    }

    pub(super) fn queue_picker_key(
        &mut self,
        key: KeyEvent,
        actions: &mpsc::Sender<Action>,
    ) -> bool {
        let Some(mut picker) = self.input.queue_picker.take() else {
            return false;
        };
        if self.keymap.matches(self.queue_cancel_action(), &key) {
            return true;
        }
        match picker.list.key_with(key, &self.keymap) {
            ListKey::Cancel => {}
            ListKey::Moved | ListKey::Ignored => self.input.queue_picker = Some(picker),
            ListKey::Confirm => {
                let item = &picker.snapshot[picker.list.selected_index()];
                if let Some(id) = item.id
                    && self
                        .editable_queue()
                        .is_some_and(|(session, branch, items)| {
                            session == picker.session
                                && branch == picker.branch
                                && items.contains(item)
                        })
                {
                    self.restore_queued_inputs(actions, Some(id));
                } else {
                    self.status = "The queue or draft changed. No message was taken.".into();
                }
            }
        }
        true
    }

    pub(super) fn editing_queued(&self) -> Option<QueuedDraftId> {
        self.editor.queued.and_then(QueuedText::id)
    }

    /// Taking a borrowed message while browsing history would duplicate
    /// its text and sever the unfinished edit's binding to the queue.
    pub(super) fn has_borrowed_draft(&self) -> bool {
        self.editing_queued().is_some()
            || matches!(
                self.editor.history_draft(),
                Some((_, _, Some(QueuedText::Borrowed(_))))
            )
    }

    pub(super) fn restore_chat_draft(&mut self, session: SessionId) {
        let text = self.drafts.remove(&session).unwrap_or_default();
        let queued = self.saved_queue_sources.remove(&session);
        if crate::terminal::markers::marked(&text) {
            // Rejection cannot leave the previous chat's draft or the
            // picker's search query in the newly attached chat.
            self.editor.take();
            self.discard_public_input();
            return;
        }
        let _ = self.editor.set_draft(&text, queued);
    }

    pub(super) fn sole_draft(items: &[QueuedInputPreview], draft: QueuedDraftId) -> bool {
        matches!(items, [item] if item.id == Some(draft.input_id)
            && item.goal_id.is_none() && item.reply_during_tool.is_none())
    }

    pub(super) fn can_send_draft(&self, branch: BranchId, draft: QueuedDraftId) -> bool {
        !self.is_working()
            && self
                .live_goal()
                .is_some_and(|g| g.status == GoalStatusKind::Blocked && g.id == Some(draft.goal_id))
            && self
                .input_queue
                .as_ref()
                .is_some_and(|(id, items)| *id == branch && Self::sole_draft(items, draft))
    }

    pub(super) fn offer_queued_draft(
        &mut self,
        session_id: SessionId,
        branch_id: BranchId,
        draft: QueuedDraftId,
        input: QueuedInput,
    ) {
        if !input.complete() {
            return;
        }
        let Some(text) = input.text.complete() else {
            return;
        };
        if self.pending
            || self.switching
            || self.restoring_inputs
            || self.ephemeral
            || !self.editor.is_empty()
            || input.id != draft.input_id
            || self
                .session
                .as_ref()
                .is_none_or(|s| s.id != session_id || s.parent_id.is_some())
            || self.branch.as_ref().is_none_or(|b| b.id != branch_id)
            || !self.can_send_draft(branch_id, draft)
        {
            return;
        }
        if !public_item(&input) {
            self.status = "Secret input remains in the queue. No draft was opened.".into();
            return;
        }
        if self
            .editor
            .set_draft(text, Some(QueuedText::Borrowed(draft)))
            .is_err()
        {
            return;
        }
        self.attachments.restore(
            session_id,
            input
                .attachments
                .into_iter()
                .map(quip_runtime::prompt::Attachment::stored)
                .collect(),
        );
        self.input.menu.close();
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{attached, chat_model_update, key, model_state};
    use super::*;
    use crossterm::event::{KeyCode, KeyModifiers};
    use quip_runtime::prompt::Attachment;

    #[test]
    fn restored_input_is_editable_and_never_overwrites_a_local_draft() {
        let mut app = super::super::tests::attached();
        let session_id = app.session.as_ref().unwrap().id;
        let branch_id = app.branch.as_ref().unwrap().id;
        let draft = QueuedDraftId {
            goal_id: GoalId::new(),
            input_id: NodeId::new(),
        };
        app.update(Update::GoalCard {
            session_id,
            goal: Some(GoalCard {
                id: Some(draft.goal_id),
                status: GoalStatusKind::Blocked,
                objective: "Finish the widgets".into(),
                blocked_on: None,
            }),
        });
        app.update(Update::InputQueue {
            branch_id,
            items: vec![QueuedInputPreview {
                images: Vec::new(),
                observer_reply: false,
                reply_during_tool: None,
                waiting_for_workspace: false,
                id: Some(draft.input_id),
                goal_id: None,
                kind: QueuedInputKind::Steering,
                preview: "Partial".into(),
            }],
        });
        let text = "chart ".repeat(200);
        let offer = || Update::QueuedDraft {
            session_id,
            branch_id,
            draft,
            input: Box::new(QueuedInput {
                id: draft.input_id,
                kind: QueuedInputKind::Steering,
                text: text.clone().into(),
                expanded: None,
                attachments: Vec::new(),
            }),
        };
        app.editor.set_text("keep my work").unwrap();
        app.update(offer());
        assert_eq!(app.editor.text(), "keep my work");
        assert!(app.editing_queued().is_none());
        app.editor.clear();
        app.update(offer());
        assert_eq!(app.editor.text(), text);
        assert!(app.editable_queue().is_none());
        assert!(!app.pending);
        app.editor.select(0, text.len());
        app.editor.insert("Edited once").unwrap();
        let (tx, mut rx) = mpsc::channel(2);
        app.submit(&tx, QueuedInputKind::Steering);
        assert!(
            matches!(rx.try_recv(),Ok(Action::Submit {text,from_queue:Some(QueuedText::Borrowed(id)),..}) if text=="Edited once" && id == draft)
        );
        assert!(rx.try_recv().is_err());
    }

    fn offered(text: &str) -> (App, QueuedDraftId) {
        let mut app = super::super::tests::attached();
        let session_id = app.session.as_ref().unwrap().id;
        let branch_id = app.branch.as_ref().unwrap().id;
        let draft = QueuedDraftId {
            goal_id: GoalId::new(),
            input_id: NodeId::new(),
        };
        app.update(Update::GoalCard {
            session_id,
            goal: Some(GoalCard {
                id: Some(draft.goal_id),
                status: GoalStatusKind::Blocked,
                objective: "Finish the widgets".into(),
                blocked_on: None,
            }),
        });
        app.update(Update::InputQueue {
            branch_id,
            items: vec![QueuedInputPreview {
                images: Vec::new(),
                observer_reply: false,
                reply_during_tool: None,
                waiting_for_workspace: false,
                id: Some(draft.input_id),
                goal_id: None,
                kind: QueuedInputKind::Steering,
                preview: "Partial".into(),
            }],
        });
        let text = text.to_owned();
        let offer = || Update::QueuedDraft {
            session_id,
            branch_id,
            draft,
            input: Box::new(QueuedInput {
                id: draft.input_id,
                kind: QueuedInputKind::Steering,
                text: text.clone().into(),
                expanded: None,
                attachments: Vec::new(),
            }),
        };

        app.update(offer());
        assert_eq!(app.editing_queued(), Some(draft));
        (app, draft)
    }

    #[test]
    fn a_large_queued_draft_waits_for_both_original_and_expansion_before_editing() {
        use quip_types::{BlobRef, QueuedBody};
        let (mut app, draft) = offered("old draft");
        app.editor.clear();
        let session_id = app.session.as_ref().unwrap().id;
        let branch_id = app.branch.as_ref().unwrap().id;
        let text = "λ".repeat(1 << 20);
        let stored = QueuedBody::Stored {
            source: Box::new(BlobRef {
                media_type: "text/plain".to_owned(),
                sha256: "a".repeat(64),
                byte_length: text.len() as u64,
            }),
            preview: QueuedBody::preview(&text),
        };
        let restored = QueuedBody::Restored {
            text_base64: text.clone(),
        };
        let offer = |text, expanded| Update::QueuedDraft {
            session_id,
            branch_id,
            draft,
            input: Box::new(QueuedInput {
                id: draft.input_id,
                kind: QueuedInputKind::Steering,
                text,
                expanded: Some(expanded),
                attachments: vec![],
            }),
        };
        app.update(offer(stored.clone(), restored.clone()));
        assert!(app.editor.is_empty());
        app.update(offer(restored.clone(), stored));
        assert!(app.editor.is_empty());
        app.update(offer(restored, "expansion".into()));
        assert_eq!(app.editing_queued(), Some(draft));
        assert_eq!(app.editor.text(), text);
    }

    #[test]
    fn protected_queue_preview_keeps_ids_and_cannot_grant_a_borrow() {
        let (mut app, draft) = offered("ordinary");
        app.editor.clear();
        let session_id = app.session.as_ref().unwrap().id;
        let branch_id = app.branch.as_ref().unwrap().id;
        let preview = QueuedInputPreview {
            images: vec![quip_types::BlobRef {
                sha256: "a".repeat(64),
                byte_length: 10,
                media_type: "image/png".into(),
            }],
            observer_reply: false,
            reply_during_tool: None,
            waiting_for_workspace: false,
            id: Some(draft.input_id),
            goal_id: None,
            kind: QueuedInputKind::Steering,
            preview: "before /secret fixture".into(),
        };
        let second = QueuedInputPreview {
            id: Some(NodeId::new()),
            preview: "ordinary".into(),
            ..preview.clone()
        };
        app.update(Update::InputQueue {
            branch_id,
            items: vec![preview.clone(), second.clone()],
        });
        let displayed = &app.input_queue.as_ref().unwrap().1;
        assert_eq!(displayed.len(), 2);
        assert_eq!(displayed[0].id, Some(draft.input_id));
        assert!(!displayed[0].preview.contains("fixture"));
        assert!(displayed[0].images.is_empty());
        assert_eq!(displayed[1], second);
        assert!(!app.can_send_draft(branch_id, draft));
        let mut answered = preview.clone();
        answered.reply_during_tool = Some("/secret fixture".into());
        app.update(Update::InputQueue {
            branch_id,
            items: vec![answered],
        });
        let displayed = &app.input_queue.as_ref().unwrap().1;
        assert_eq!(
            displayed[0].reply_during_tool.as_deref(),
            Some("[Secret input hidden]")
        );
        assert!(!app.can_send_draft(branch_id, draft));
        app.update(Update::InputQueue {
            branch_id,
            items: vec![preview],
        });
        let mut item = QueuedInput {
            id: draft.input_id,
            kind: QueuedInputKind::Steering,
            text: "/review".into(),
            expanded: Some("/secret fixture".into()),
            attachments: vec![Attachment::text("[note]".into(), "public".into()).item],
        };
        for _ in 0..2 {
            app.offer_queued_draft(session_id, branch_id, draft, item.clone());
            assert!(app.editor.is_empty() && app.editing_queued().is_none());
            assert!(app.attachments.is_empty());
            assert_eq!(app.input_queue.as_ref().unwrap().1.len(), 1);
            assert!(!app.status.contains("fixture"));
            item.expanded = None;
            item.text = "/secret".into();
        }
    }

    #[test]
    fn protected_queue_invalid_cached_draft_does_not_expose_another_chats_editor() {
        let (mut app, _) = offered("previous");
        let id = SessionId::new();
        app.drafts.insert(id, "/secret fixture".into());
        app.restore_chat_draft(id);
        assert!(app.editor.is_empty());
        assert!(app.editing_queued().is_none());
        assert!(app.protected.reserved());
        assert!(!app.drafts.contains_key(&id));
    }

    #[test]
    fn queued_literal_is_never_an_editor_command() {
        for literal in [
            "!echo example",
            "/debug",
            "/goal resume",
            "/quit",
            "/close",
            "/anon",
        ] {
            let (mut app, draft) = offered(literal);
            let (tx, mut rx) = mpsc::channel(2);
            assert!(!app.submit(&tx, QueuedInputKind::Steering));
            assert!(
                matches!(rx.try_recv(), Ok(Action::Submit {text, from_queue: Some(QueuedText::Borrowed(id)), ..})
                    if text == literal && id == draft)
            );
            assert_eq!(app.editing_queued(), None);
        }
    }

    #[test]
    fn switching_from_history_keeps_the_unfinished_queue_edit() {
        let (mut app, draft) = offered("original");
        let session = app.session.as_ref().unwrap().id;
        app.editor.insert(" edited").unwrap();
        app.editor.record_history("/settings");
        app.editor.history_previous();
        assert_eq!(app.editor.text(), "/settings");
        assert!(app.save_draft());
        app.editor.set_text("picker").unwrap();
        app.restore_chat_draft(session);
        assert_eq!(app.editor.text(), "original edited");
        assert_eq!(app.editing_queued(), Some(draft));

        // There is no hidden edit when Up started in an empty editor.
        app.editor.clear();
        app.editor.history_previous();
        assert!(app.save_draft());
        app.editor.set_text("picker").unwrap();
        app.restore_chat_draft(session);
        assert_eq!(app.editor.text(), "/settings");
        assert_eq!(app.editing_queued(), None);
    }

    #[test]
    fn recalled_resume_and_escape_restore_the_edited_queue_item_and_attachment() {
        for newest in [true, false] {
            let (mut app, draft) = offered("!keep [note]");
            let id = app.session.as_ref().unwrap().id;
            let file = Attachment::text("[note]".into(), "snapshot".into());
            app.attachments.restore(id, vec![file.clone()]);
            app.editor.insert(" edited").unwrap();
            app.editor.home();
            app.editor.record_history(" /resume ");
            if !newest {
                app.editor.record_history("another prompt");
                app.editor.history_previous();
            }
            let (tx, mut rx) = mpsc::channel(2);
            app.key(key(KeyCode::Up, KeyModifiers::NONE), &tx);
            assert_eq!(app.editor.text(), " /resume ");
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            assert!(matches!(rx.try_recv(), Ok(Action::Picker)));
            app.update(Update::Picker(Vec::new()));
            app.insert("search");
            app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
            assert_eq!(app.editor.text(), "!keep [note] edited");
            assert_eq!(app.editing_queued(), Some(draft));
            app.editor.history_previous();
            assert_eq!(app.editor.text(), " /resume ");
            app.editor.history_next();
            assert!(rx.try_recv().is_err());
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            assert!(matches!(rx.try_recv(), Ok(Action::Submit {
                text, from_queue: Some(QueuedText::Borrowed(sent)), attachments, ..
            }) if sent == draft && text == "!keep [note] edited" && attachments == vec![file]));
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn recalled_goal_queries_restore_the_unfinished_queue_edit() {
        for command in ["/goal help", "/goal", "/goal status", "/goal list"] {
            let (mut app, draft) = offered("original");
            app.editor.insert(" edited").unwrap();
            app.editor.select(2, 2);
            app.editor.record_history(command);
            app.editor.record_history("newer");
            app.editor.history_previous();
            let (tx, mut rx) = mpsc::channel(2);
            app.key(key(KeyCode::Up, KeyModifiers::NONE), &tx);
            assert_eq!(app.editor.text(), command);
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            assert_eq!(app.editor.text(), "original edited", "{command}");
            assert_eq!(app.editor.cursor(), 2);
            assert_eq!(app.editing_queued(), Some(draft));
            if command != "/goal help" {
                assert!(app.pending);
                assert!(matches!(rx.try_recv(), Ok(Action::Goal {
                    action: goal::Action::Status(_) | goal::Action::List(_), draft, ..
                }) if draft == command));
                app.update(Update::GoalNotice("Done".into()));
            }
            assert!(!app.pending && rx.try_recv().is_err());
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            assert!(matches!(rx.try_recv(), Ok(Action::Submit {
                text, from_queue: Some(QueuedText::Borrowed(sent)), ..
            }) if sent == draft && text == "original edited"));
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn recalled_goal_creation_submits_only_the_command() {
        let mut app = attached();
        let command = "/goal start review";
        app.editor.record_history(command);
        app.editor.set_text("unrelated edit").unwrap();
        app.editor.home();
        let (tx, mut rx) = mpsc::channel(1);
        app.key(key(KeyCode::Up, KeyModifiers::NONE), &tx);
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::Goal {
            action: goal::Action::Create(spec), draft, ..
        }) if draft == command && spec.objective == "review"));
        assert!(app.editor.is_empty() && app.pending);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn recalled_mail_sends_only_the_command_and_keeps_its_receipt_identity() {
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        let command = "/agents tell helper review";
        app.editor.record_history(command);
        app.editor.set_text("unrelated edit").unwrap();
        app.editor.history_previous();
        let (tx, mut rx) = mpsc::channel(1);
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::AgentActivity {draft, ..}) if draft == command));
        assert!(app.editor.is_empty() && app.pending);
        assert_eq!(app.prompt_in_transit, Some((id, command.to_owned())));
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn recalled_menus_leave_the_unfinished_edit_in_place_on_escape() {
        for command in ["/settings", "/model", "/effort", "/rename", "/delete"] {
            let (mut app, draft) = offered("/quit");
            if command == "/settings" {
                app.paths =
                    Some(RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap());
                app.settings_source = Some(settings::test_source());
            }
            let state = model_state(&app);
            chat_model_update(&mut app, &state, None);
            app.editor.select(2, 2);
            app.editor.record_history(command);
            app.editor.record_history("newer");
            app.editor.history_previous();
            app.editor.history_previous();
            let (tx, mut rx) = mpsc::channel(2);
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            assert!(app.dialog_open(), "{command}");
            app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
            assert!(!app.dialog_open(), "{command}");
            assert_eq!(app.editor.text(), "/quit");
            assert_eq!(app.editor.cursor(), 2);
            assert_eq!(app.editing_queued(), Some(draft));
            assert!(rx.try_recv().is_err(), "{command}");
        }
    }

    #[test]
    fn recalled_navigation_keeps_the_source_edit_on_switch_or_refusal() {
        let direct = format!("/resume {}", SessionId::new());
        for command in [
            "/new",
            &direct,
            "/agents open helper",
            "/agents parent",
            "/clone",
            "/move",
        ] {
            let mut app = attached();
            let id = app.session.as_ref().unwrap().id;
            app.branch.as_mut().unwrap().head = Some(NodeId::new());
            app.editor.record_history(command);
            app.editor.record_history("newer");
            app.editor
                .set_draft("/quit", Some(QueuedText::Literal))
                .unwrap();
            app.editor.history_previous();
            app.editor.history_previous();
            let (tx, mut rx) = mpsc::channel(2);
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            assert!(matches!(
                rx.try_recv(),
                Ok(Action::New { .. }
                    | Action::Attach(_)
                    | Action::AgentActivity { .. }
                    | Action::ApplyTree { .. }
                    | Action::Move { .. })
            ));
            assert!(app.switching, "{command}");
            assert_eq!(app.drafts[&id], "/quit");
            assert_eq!(app.saved_queue_sources[&id], QueuedText::Literal);
            app.update(Update::Error {
                message: "could not switch".into(),
                draft: Some(command.into()),
            });
            assert_eq!(app.editor.text(), "/quit");
            assert_eq!(app.editor.queued, Some(QueuedText::Literal));
            app.editor.history_previous();
            assert_eq!(app.editor.text(), command);
            app.editor.history_next();
            assert_eq!(app.editor.text(), "/quit");
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn recalled_navigation_respects_draft_limits_and_preserves_down_on_refusal() {
        let mut app = attached();
        for _ in 0..32 {
            app.drafts.insert(SessionId::new(), "occupied".into());
        }
        app.editor.set_text("next edit").unwrap();
        app.editor.left();
        app.editor.record_history("/resume");
        app.editor.record_history("newer");
        app.editor.history_previous();
        app.editor.history_previous();
        let (tx, mut rx) = mpsc::channel(1);
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(app.status.contains("Draft cache is full"));
        assert!(rx.try_recv().is_err() && !app.switching);
        assert_eq!(app.editor.text(), "/resume");
        app.editor.history_next();
        assert_eq!(app.editor.text(), "next edit");
        assert_eq!(app.editor.cursor(), "next edi".len());
    }

    #[test]
    fn recalled_navigation_without_a_tree_keeps_the_edit() {
        for command in ["/tree", "/fork", "/clone"] {
            let mut app = attached();
            app.editor.set_text("unfinished").unwrap();
            app.editor.record_history(command);
            app.editor.history_previous();
            let (tx, mut rx) = mpsc::channel(1);
            tx.try_send(Action::Picker).unwrap();
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            assert!(matches!(rx.try_recv(), Ok(Action::Picker)));
            assert!(rx.try_recv().is_err() && app.tree.is_none() && !app.switching);
            assert_eq!(app.editor.text(), "unfinished");
            app.editor.history_previous();
            assert_eq!(app.editor.text(), command);
        }
    }

    #[test]
    fn recalled_navigation_selectors_leave_the_draft_for_the_later_switch() {
        for command in ["/tree", "/fork", "/import saved.jsonl"] {
            let mut app = attached();
            app.editor.record_history(command);
            app.editor.set_text("unfinished").unwrap();
            app.editor.history_previous();
            let (tx, mut rx) = mpsc::channel(2);
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            if command.starts_with("/import") {
                app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
                assert!(matches!(rx.try_recv(), Ok(Action::Import { .. })));
                assert_eq!(app.drafts[&app.session.as_ref().unwrap().id], "unfinished");
            } else {
                assert!(matches!(rx.try_recv(), Ok(Action::ReadTree { .. })));
            }
            assert_eq!(app.editor.text(), "unfinished");
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn queued_binding_follows_the_edited_draft_through_history_and_switching() {
        let (mut app, draft) = offered("original");
        let session = app.session.as_ref().unwrap().id;
        app.editor.record_history("unrelated");
        app.editor.history_previous();
        assert!(app.editing_queued().is_none());
        app.editor.history_next();
        assert_eq!(app.editing_queued(), Some(draft));
        assert!(app.save_draft());
        app.editor.set_text("picker").unwrap();
        app.restore_chat_draft(session);
        assert_eq!(app.editing_queued(), Some(draft));
        app.editor.kill_to_start();
        assert!(app.editor.is_empty());
        assert!(app.editing_queued().is_none());
        assert_eq!(app.editable_queue().unwrap().2[0].id, Some(draft.input_id));
        app.editor.undo();
        assert_eq!(app.editing_queued(), Some(draft));
        app.editor.clear();
        app.editor.insert("new message").unwrap();
        let (tx, mut rx) = mpsc::channel(2);
        app.submit(&tx, QueuedInputKind::Steering);
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::Submit {
                from_queue: None,
                ..
            })
        ));
    }

    #[test]
    fn another_terminal_taking_the_queue_never_makes_the_draft_a_fresh_send() {
        let (mut app, draft) = offered("only once");
        let branch_id = app.branch.as_ref().unwrap().id;
        app.update(Update::InputQueue {
            branch_id,
            items: vec![],
        });
        let (tx, mut rx) = mpsc::channel(2);
        app.submit(&tx, QueuedInputKind::Steering);
        assert!(rx.try_recv().is_err());
        assert_eq!(app.editing_queued(), Some(draft));
        assert_eq!(app.status, STALE);
        assert_eq!(app.editor.text(), "only once");
        app.editor.clear();
        app.editor.insert("new message").unwrap();
        app.submit(&tx, QueuedInputKind::Steering);
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::Submit {
                from_queue: None,
                ..
            })
        ));
    }

    #[test]
    fn an_upgrade_refusal_after_up_keeps_both_queue_identities_and_the_hidden_edit() {
        refusal_after_up(|app, _| {
            app.update(Update::Upgrade {
                draft: Some("/settings".into()),
            });
            let bytes = serde_json::to_vec(&app.snapshot_for_update().unwrap()).unwrap();
            app.attachments.forget(app.session.as_ref().unwrap().id);
            app.editor = Editor::new();
            app.restore_after_update(serde_json::from_slice(&bytes).unwrap());
        });
    }

    #[test]
    fn ordinary_refusal_after_up_keeps_the_queue_id_and_the_hidden_edit() {
        refusal_after_up(|app, _| {
            app.update(Update::Error {
                message: "rejected".into(),
                draft: Some("/settings".into()),
            });
        });
    }

    #[test]
    fn cancelled_directory_refusal_after_up_keeps_the_queue_id_and_the_hidden_edit() {
        use crate::network::{DirectoryQuestion, Refused};
        use crossterm::event::{KeyCode, KeyModifiers};

        refusal_after_up(|app, tx| {
            let question = DirectoryQuestion::refused_for_tests(
                app.session.as_ref().unwrap().id,
                Refused::Turn("/settings".into()),
            );
            app.update(Update::DirectoryMissing(Box::new(question)));
            assert!(app.directory_prompt.is_some());
            app.key(
                super::super::tests::key(KeyCode::Esc, KeyModifiers::NONE),
                tx,
            );
            assert!(app.directory_prompt.is_none());
        });
    }

    fn refusal_after_up(refuse: impl FnOnce(&mut App, &mpsc::Sender<Action>)) {
        let (mut app, draft) = offered("/settings");
        let session = app.session.as_ref().unwrap().id;
        let (tx, mut rx) = mpsc::channel(2);
        app.submit(&tx, QueuedInputKind::Steering);
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::Submit {
                from_queue: Some(QueuedText::Borrowed(id)),
                ..
            }) if id == draft
        ));
        let file = quip_runtime::prompt::Attachment::text("[note]".into(), "keep".into());
        app.attachments.restore(session, vec![file.clone()]);
        app.editor.insert("next [note]").unwrap();
        app.editor.select(2, 2);
        app.editor.history_previous();
        assert_eq!(app.editor.queued, Some(QueuedText::Literal));

        refuse(&mut app, &tx);
        assert_eq!(app.editor.text(), "/settings");
        assert_eq!(app.editor.queued, Some(QueuedText::Literal));
        app.editor.history_next();
        assert_eq!(app.editor.text(), "next [note]");
        assert_eq!(app.editor.cursor(), 2);
        assert!(app.attachments.selected(session, app.editor.text()) == vec![file]);
        app.editor.history_previous();
        app.editor.history_previous();
        assert_eq!(app.editor.text(), "/settings");
        assert_eq!(app.editing_queued(), Some(draft));
        assert!(!app.pending);
        assert!(rx.try_recv().is_err());

        // Another terminal has since taken this message.
        app.input_queue = None;
        app.submit(&tx, QueuedInputKind::Steering);
        assert!(rx.try_recv().is_err());
        assert_eq!(app.status, STALE);
        assert_eq!(app.editing_queued(), Some(draft));
    }

    #[test]
    fn rejection_restores_the_queue_id_only_to_the_original_draft() {
        for typed_ahead in [false, true] {
            let (mut app, draft) = offered("original");
            let (tx, mut rx) = mpsc::channel(2);
            app.submit(&tx, QueuedInputKind::Steering);
            assert!(matches!(
                rx.try_recv(),
                Ok(Action::Submit {
                    from_queue: Some(_),
                    ..
                })
            ));
            if typed_ahead {
                app.editor.insert("next").unwrap();
            }
            app.update(Update::Error {
                message: "rejected".into(),
                draft: Some("original".into()),
            });
            assert_eq!(app.editing_queued(), (!typed_ahead).then_some(draft));
            assert_eq!(
                app.editor.text(),
                if typed_ahead { "next" } else { "original" }
            );
        }
    }

    #[test]
    fn borrowed_edit_behind_up_cannot_be_taken_again() {
        use super::super::tests::{drawn_screen, key};
        use crossterm::event::{KeyCode, KeyModifiers};

        let (mut app, draft) = offered("!example");
        let (tx, mut rx) = mpsc::channel(2);
        app.set_keymap(crate::keymap::Keymap::test_bindings(&[(
            crate::keymap::Action::AppMessageDequeue,
            "f2",
        )]));
        let session = app.session.as_ref().unwrap().id;
        let file = quip_runtime::prompt::Attachment::text("[note]".into(), "keep".into());
        app.attachments.restore(session, vec![file.clone()]);
        app.editor.insert(" changed [note]").unwrap();
        app.editor.select(2, 2);
        app.editor.record_history("!command");
        app.editor.history_previous();
        let screen = drawn_screen(&mut app, 120, 32);
        assert!(screen.contains("Partial"));
        assert!(!screen.contains("edit all queued messages"));
        app.key(key(KeyCode::F(2), KeyModifiers::NONE), &tx);
        assert!(app.status.contains("already being edited"));
        assert!(rx.try_recv().is_err());
        app.editor.history_next();
        assert!(!drawn_screen(&mut app, 120, 32).contains("edit all queued messages"));
        assert_eq!(app.editing_queued(), Some(draft));

        // Escape cancels a recalled shell command, then leaves the literal alone.
        app.editor.history_previous();
        assert_eq!(app.editor.text(), "!command");
        for _ in 0..2 {
            app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
            assert!(rx.try_recv().is_err());
            assert_eq!(app.editor.text(), "!example changed [note]");
            assert_eq!(app.editor.cursor(), 2);
            assert_eq!(app.editing_queued(), Some(draft));
        }
        app.submit(&tx, QueuedInputKind::Steering);
        assert!(
            matches!(rx.try_recv(), Ok(Action::Submit {text, attachments, from_queue: Some(QueuedText::Borrowed(id)), ..})
                if text == "!example changed [note]" && id == draft && attachments == vec![file])
        );
    }
}
