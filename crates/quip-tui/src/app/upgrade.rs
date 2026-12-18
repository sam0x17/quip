//! A protocol change needs a new terminal process. Carry editor state and
//! local launch restrictions.
//! In particular, a draft is never a launch prompt or an outstanding command.
use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use quip_runtime::{chat_setup::PreparedSetup, prompt::Attachment};
use serde::{Deserialize, Serialize};

pub struct Reopen {
    pub executable: PathBuf,
    pub drafts: Drafts,
    pub terminal: TerminalMode,
}

impl std::fmt::Debug for Reopen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reopen").finish_non_exhaustive()
    }
}

#[derive(Serialize, Deserialize)]
pub struct Drafts {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tools: Option<ToolFlags>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    no_approve: bool,
    active: Option<SessionId>,
    blank: Option<String>,
    rejected: Option<(String, Option<QueuedText>)>,
    cursor: usize,
    anchor: usize,
    text: HashMap<SessionId, String>,
    sources: HashMap<SessionId, QueuedText>,
    files: HashMap<SessionId, Vec<FileDraft>>,
}

#[derive(Serialize, Deserialize)]
struct FileDraft {
    item: InputAttachment,
    data: Option<String>,
}

impl FileDraft {
    fn staged(self) -> Option<Attachment> {
        let Some(data) = self.data else {
            return Some(Attachment::stored(self.item));
        };
        let bytes = STANDARD.decode(data).ok()?;
        let label = self.item.label.clone();
        let file = if self.item.source.media_type == "text/plain" {
            Attachment::text(label, String::from_utf8(bytes).ok()?)
        } else {
            Attachment::image(label, bytes).ok()?
        };
        (file.item == self.item).then_some(file)
    }
}

impl Drafts {
    // Only the local invocation can supply these. Never copy the displayed
    // chat's settings, a positive trust grant or its creation arguments.
    pub(super) fn keep_limits(&mut self, setup: &PreparedSetup, remote: bool) {
        self.tools = if remote { None } else { setup.tools.clone() };
        self.no_approve = !remote && setup.approve == Some(false);
    }

    pub(super) fn restored_setup(&self, remote: bool) -> Result<PreparedSetup, TuiError> {
        if remote {
            return Ok(PreparedSetup::default());
        }
        if let Some(tools) = &self.tools {
            tools.validate().map_err(|_| {
                TuiError::Message("Could not restore the terminal's tool restrictions.".into())
            })?;
        }
        Ok(PreparedSetup {
            tools: self.tools.clone(),
            approve: self.no_approve.then_some(false),
            ..Default::default()
        })
    }

    pub fn session(&self) -> Option<SessionId> {
        self.active.filter(|_| self.blank.is_none())
    }

    pub fn launch(&self) -> LaunchMode {
        if let Some(cwd) = &self.blank {
            LaunchMode::New {
                ephemeral: false,
                cwd: cwd.into(),
                initial_prompt: None,
            }
        } else {
            LaunchMode::Resume {
                session: self.active,
                initial_prompt: None,
            }
        }
    }
}

impl App {
    // A never-sent preview has a temporary ID. An intentionally
    // ephemeral chat has no corresponding Fresh update.
    fn blank_for_update(&self) -> Option<&String> {
        let session = self.session.as_ref()?;
        (self.ephemeral
            && self.fresh.id == Some(session.id)
            && !self.fresh.has_first_turn()
            && !self.fresh.submitting)
            .then_some(&session.cwd)
    }

    fn can_reopen(&self) -> bool {
        !self.anonymous.active()
            && !self.anonymous.lost
            && (!self.ephemeral || self.blank_for_update().is_some())
            && self.orphaned_draft.is_none()
            && (self.session.is_some() || self.screen == Screen::Picker)
    }

    pub(super) fn snapshot_for_update(&self) -> Option<Drafts> {
        if !self.can_reopen() {
            return None;
        }
        let active = self.session.as_ref().map(|s| s.id);
        let mut text = self.drafts.clone();
        let mut sources = self.saved_queue_sources.clone();
        let rejected = self
            .rejected_for_update
            .as_ref()
            .filter(|(id, _, _)| Some(*id) == active)
            .map(|(_, text, source)| (text.clone(), *source));
        // The picker reuses the editor for queries and renames. The chat
        // draft was already cached by the switch.
        if self.screen == Screen::Chat
            && let Some(id) = active
        {
            text.insert(id, self.editor.text().to_owned());
            sources.remove(&id);
            if let Some(source) = self.editor.queued {
                sources.insert(id, source);
            }
        }
        let files = text
            .iter()
            .filter_map(|(&id, draft)| {
                let mut selected = self.attachments.selected(id, draft);
                if Some(id) == active
                    && let Some((text, _)) = &rejected
                {
                    for file in self.attachments.selected(id, text) {
                        if !selected.contains(&file) {
                            selected.push(file);
                        }
                    }
                }
                (!selected.is_empty()).then(|| {
                    (
                        id,
                        selected
                            .into_iter()
                            .map(|file| FileDraft {
                                data: file.pending_bytes().map(|bytes| STANDARD.encode(bytes)),
                                item: file.item,
                            })
                            .collect(),
                    )
                })
            })
            .collect();
        let cursor = self.editor.cursor();
        let anchor = self.editor.selection().map_or(cursor, |range| {
            if range.start == cursor {
                range.end
            } else {
                range.start
            }
        });
        let (cursor, anchor) = if self.screen == Screen::Picker {
            let end = active.and_then(|id| text.get(&id)).map_or(0, String::len);
            (end, end)
        } else {
            (cursor, anchor)
        };
        Some(Drafts {
            tools: None,
            no_approve: false,
            active,
            blank: self.blank_for_update().cloned(),
            rejected,
            cursor,
            anchor,
            text,
            sources,
            files,
        })
    }

    pub(super) fn restore_after_update(&mut self, mut drafts: Drafts) {
        if !self.can_reopen() {
            return;
        }
        let active = self.session.as_ref().map(|s| s.id);
        if drafts.blank.as_ref() != self.blank_for_update()
            || (drafts.blank.is_none() && drafts.active != active)
        {
            self.status = "The chat changed. Its draft was not applied here.".into();
            return;
        }
        let mut restored = Vec::new();
        for (target, files) in drafts.files {
            let Some(files) = files
                .into_iter()
                .map(FileDraft::staged)
                .collect::<Option<Vec<_>>>()
            else {
                self.status = "An attachment changed. Paste the draft again before sending.".into();
                return;
            };
            let target = if drafts.active == Some(target) {
                active.unwrap_or(target)
            } else {
                target
            };
            restored.push((target, files));
        }
        for (target, files) in restored {
            self.attachments.restore(target, files);
        }
        let Some(previous) = drafts.active else {
            self.drafts.extend(drafts.text);
            self.saved_queue_sources.extend(drafts.sources);
            return;
        };
        let text = drafts.text.remove(&previous).unwrap_or_default();
        let source = drafts.sources.remove(&previous);
        if let Some((earlier, source)) = drafts.rejected {
            self.editor.record_prompt(&earlier, source);
            self.status = "Quip updated. Press Up to recover the previous prompt.".into();
        }
        self.drafts.extend(drafts.text);
        self.saved_queue_sources.extend(drafts.sources);
        if self.editor.is_empty() {
            if self.editor.set_draft(&text, source).is_ok() {
                self.editor.select(drafts.anchor, drafts.cursor);
            }
        } else if !text.is_empty() {
            self.editor.record_prompt(&text, source);
            self.status = "Quip updated. Press Up to recover your earlier draft.".into();
        }
    }

    pub(super) fn update_unavailable(&self) -> String {
        if self.paths.as_ref().is_some_and(RuntimePaths::is_remote) {
            "Remote Quip updated. Waiting for a compatible local installation…".into()
        } else if !self.can_reopen() {
            "Quip updated. This private or unavailable chat cannot be reopened automatically."
                .into()
        } else {
            "Quip updated. Waiting for the installed client to be ready…".into()
        }
    }
}

/// Hashing the replacement may take time. Leave typing and closing responsive,
/// and copy the editor only when the new client is actually ready.
#[derive(Default)]
pub(super) struct Pending {
    task: Option<tokio::task::JoinHandle<Option<PathBuf>>>,
    checked: Option<Instant>,
}

impl Pending {
    pub(super) fn check(
        &mut self,
        verify: Option<&Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>>,
        app: &mut App,
    ) {
        if self.task.is_some() {
            return;
        }
        let Some(verify) = verify.cloned().filter(|_| app.can_reopen()) else {
            self.checked = None;
            app.status = app.update_unavailable();
            return;
        };
        if self
            .checked
            .is_some_and(|at| at.elapsed() < Duration::from_secs(2))
        {
            app.status = app.update_unavailable();
            return;
        }
        self.checked = Some(Instant::now());
        self.task = Some(tokio::task::spawn_blocking(move || verify()));
    }

    pub(super) fn retry_at(&self) -> Option<Instant> {
        if self.task.is_some() {
            return None;
        }
        self.checked.map(|at| at + Duration::from_secs(2))
    }

    pub(super) fn cancel(&mut self) {
        self.checked = None;
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }

    pub(super) async fn resolved(&mut self) -> Option<PathBuf> {
        let Some(task) = self.task.as_mut() else {
            return std::future::pending().await;
        };
        let result = task.await.ok().flatten();
        self.task = None;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::tests::attached;

    fn transfer(app: &App) -> Drafts {
        serde_json::from_slice(&serde_json::to_vec(&app.snapshot_for_update().unwrap()).unwrap())
            .unwrap()
    }

    #[test]
    fn handoff_keeps_only_local_tool_limits_and_negative_trust() {
        let mut draft = transfer(&fresh::tests::blank());
        assert_eq!(
            draft.restored_setup(false).unwrap(),
            PreparedSetup::default()
        );
        let limits = PreparedSetup {
            tools: Some(ToolFlags {
                no_tools: Some(NoTools::All),
                no_mcp: true,
                exclude: vec!["edit".into()],
                ..Default::default()
            }),
            approve: Some(false),
            ..Default::default()
        };
        let launch = PreparedSetup {
            initial_id: Some(SessionId::new()),
            name: Some("original".into()),
            ..limits.clone()
        };
        draft.keep_limits(&launch, true);
        assert_eq!(
            draft.restored_setup(false).unwrap(),
            PreparedSetup::default()
        );
        draft.keep_limits(&launch, false);
        let mut restored: Drafts =
            serde_json::from_slice(&serde_json::to_vec(&draft).unwrap()).unwrap();
        assert_eq!(restored.restored_setup(false).unwrap(), limits);
        assert_eq!(
            restored.restored_setup(true).unwrap(),
            PreparedSetup::default()
        );
        restored.keep_limits(
            &PreparedSetup {
                approve: Some(true),
                ..launch
            },
            false,
        );
        assert_eq!(restored.restored_setup(false).unwrap().approve, None);
        restored.tools.as_mut().unwrap().exclude.push(String::new());
        assert!(restored.restored_setup(false).is_err());
    }

    #[test]
    fn reopening_preserves_draft_selection_and_borrowed_queue_identity_without_a_send() {
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        let borrow = QueuedDraftId {
            goal_id: GoalId::new(),
            input_id: NodeId::new(),
        };
        let text = "/goal clear 🗂";
        app.editor
            .set_draft(text, Some(QueuedText::Borrowed(borrow)))
            .unwrap();
        app.editor.select(5, 1);
        let cached = SessionId::new();
        app.drafts.insert(cached, "in another chat".into());
        app.saved_queue_sources.insert(cached, QueuedText::Literal);
        let drafts = transfer(&app);
        assert!(
            matches!(drafts.launch(), LaunchMode::Resume {session: Some(target), initial_prompt: None} if target==id)
        );
        app.editor = Editor::new();
        app.drafts.clear();
        app.saved_queue_sources.clear();
        app.restore_after_update(drafts);
        assert_eq!(app.editor.text(), text);
        assert_eq!(app.editor.selected_text(), Some("goal"));
        assert_eq!(app.editor.cursor(), 1);
        assert_eq!(app.editing_queued(), Some(borrow));
        assert!(!app.can_send_draft(app.branch.as_ref().unwrap().id, borrow));
        assert_eq!(app.drafts[&cached], "in another chat");
        assert_eq!(app.saved_queue_sources[&cached], QueuedText::Literal);
        assert!(!app.pending);
    }

    #[test]
    fn blank_launch_restores_local_and_uploaded_attachments_under_the_new_unsaved_id() {
        let mut app = fresh::tests::blank();
        let old = app.session.as_ref().unwrap().id;
        assert!(app.ephemeral);
        let local = Attachment::text("[test]".into(), "draft contents".into());
        let stored = Attachment::stored(Attachment::text("[doc]".into(), "stored".into()).item);
        app.attachments
            .restore(old, vec![local.clone(), stored.clone()]);
        app.editor.set_text("[test] [doc]").unwrap();
        let draft = transfer(&app);
        assert!(matches!(
            draft.launch(),
            LaunchMode::New {
                initial_prompt: None,
                ephemeral: false,
                ..
            }
        ));
        let mut next = fresh::tests::blank();
        let id = next.session.as_ref().unwrap().id;
        assert_ne!(old, id);
        assert!(next.ephemeral);
        assert_eq!(
            draft.blank.as_ref(),
            Some(&next.session.as_ref().unwrap().cwd)
        );
        next.restore_after_update(draft);
        assert_eq!(next.editor.text(), app.editor.text());
        assert!(next.attachments.selected(id, next.editor.text()) == vec![local, stored]);
        assert!(
            next.attachments
                .selected(old, next.editor.text())
                .is_empty()
        );
    }

    #[test]
    fn picker_search_cannot_replace_a_cached_queued_edit() {
        let mut app = attached();
        let borrow = QueuedDraftId {
            goal_id: GoalId::new(),
            input_id: NodeId::new(),
        };
        app.editor
            .set_draft("a 🦀", Some(QueuedText::Borrowed(borrow)))
            .unwrap();
        assert!(app.save_draft());
        app.update(Update::Picker(Vec::new()));
        app.editor.set_text("search query").unwrap();
        let drafts = transfer(&app);
        app.screen = Screen::Chat;
        app.editor = Editor::new();
        app.restore_after_update(drafts);
        assert_eq!(app.editor.text(), "a 🦀");
        assert_eq!(app.editor.cursor(), "a 🦀".len());
        assert_eq!(app.editing_queued(), Some(borrow));
    }

    #[test]
    fn a_rejected_submission_can_be_recalled_alongside_a_new_draft() {
        let mut app = attached();
        app.editor.set_text("still typing").unwrap();
        app.submitted_queue_source = Some(QueuedText::Literal);
        app.update(Update::Upgrade {
            draft: Some("/literal".into()),
        });
        let drafts = transfer(&app);
        app.editor = Editor::new();
        app.restore_after_update(drafts);
        assert_eq!(app.editor.text(), "still typing");
        app.editor.history_previous();
        assert_eq!(app.editor.text(), "/literal");
        assert_eq!(app.editor.queued, Some(QueuedText::Literal));
        assert!(!app.pending);
    }

    #[test]
    fn upgrade_refuses_private_state_and_never_applies_a_draft_to_another_chat() {
        let mut app = attached();
        app.update(Update::Upgrade {
            draft: Some("never send this".into()),
        });
        assert_eq!(app.editor.text(), "never send this");
        let mut other = attached();
        other.restore_after_update(transfer(&app));
        assert!(other.editor.is_empty());
        app.ephemeral = true;
        assert!(app.snapshot_for_update().is_none());
        app.ephemeral = false;
        app.anonymous_opened(SessionId::new());
        assert!(app.snapshot_for_update().is_none());
    }

    #[tokio::test]
    async fn replacement_is_checked_once_and_uses_the_latest_keystrokes() {
        let mut app = attached();
        let mut pending = Pending::default();
        let verify: Arc<dyn Fn() -> Option<PathBuf> + Send + Sync> =
            Arc::new(|| Some("/verified/quip".into()));
        pending.check(Some(&verify), &mut app);
        app.editor.insert("after refusal").unwrap();
        pending.check(Some(&verify), &mut app);
        assert_eq!(
            pending.resolved().await.unwrap(),
            PathBuf::from("/verified/quip")
        );
        assert_eq!(
            transfer(&app).text[&app.session.as_ref().unwrap().id],
            "after refusal"
        );
        pending.check(Some(&verify), &mut app);
        assert!(pending.task.is_none());
    }
}
