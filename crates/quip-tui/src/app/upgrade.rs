//! A client update needs a new terminal process. Carry editor state and
//! local launch restrictions.
//! In particular, a draft is never a launch prompt or an outstanding command.
use super::*;
use crate::terminal::markers::marked;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use quip_runtime::{chat_setup::PreparedSetup, prompt::Attachment};
use serde::{Deserialize, Serialize};

const BLOCKED_DRAFT: &str = "Quip cannot transfer a draft containing secret input.";

pub(crate) fn blocked_attachment(item: &InputAttachment, bytes: Option<&[u8]>) -> bool {
    marked(&item.label)
        || (item.source.media_type == "text/plain"
            && bytes.is_some_and(|bytes| std::str::from_utf8(bytes).ok().is_none_or(marked)))
}

pub struct Reopen {
    /// A protocol refusal requires recovery even if another update overtakes us.
    pub required: bool,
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
    // Older clients omitted this. Use the normal ANSI fallback rather
    // than emitting a second batch of terminal queries during an update.
    #[serde(default)]
    pub(super) colors: crate::palette::Reports,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tools: Option<ToolFlags>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    no_approve: bool,
    active: Option<SessionId>,
    blank: Option<String>,
    rejected: Option<(String, Option<QueuedText>)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    history_draft: Option<(String, usize, Option<QueuedText>)>,
    /// Earlier drafts displaced by typing while a client was opening.
    /// The editor bounds these alongside ordinary history.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    unsent: Vec<(String, Option<QueuedText>)>,
    /// The original field always belongs to the current chat. Give each
    /// other edit an explicit owner so old transfers remain unambiguous.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    other_unsent: Vec<(SessionId, String, Option<QueuedText>)>,
    /// Typing in intermediate clients that were replaced before they
    /// could attach. No attachment or queue edits are available then.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    opening_input: Vec<(String, usize, usize)>,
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
    fn blocked(&self) -> bool {
        let bytes = if self.item.source.media_type == "text/plain"
            && let Some(data) = &self.data
        {
            let Ok(decoded) = STANDARD.decode(data) else {
                return true;
            };
            Some(zeroize::Zeroizing::new(decoded))
        } else {
            None
        };
        blocked_attachment(&self.item, bytes.as_ref().map(|data| data.as_slice()))
    }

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
    // Inspect all owners and displaced entries before consuming or forwarding
    // any part of an older handoff, including through a second replacement.
    fn blocked(&self) -> bool {
        self.text.values().any(|text| marked(text))
            || self.rejected.iter().any(|(text, _)| marked(text))
            || self.history_draft.iter().any(|(text, ..)| marked(text))
            || self.unsent.iter().any(|(text, _)| marked(text))
            || self.other_unsent.iter().any(|(_, text, _)| marked(text))
            || self.opening_input.iter().any(|(text, ..)| marked(text))
            || self.files.values().flatten().any(FileDraft::blocked)
    }

    /// Reserve history space for the original edit and any refused prompt.
    /// The newest intermediate input can occupy the editor itself.
    fn bound_opening_input(&mut self, keep_latest: bool) {
        use crate::editor::{MAX_HISTORY_BYTES, MAX_HISTORY_ENTRIES};
        let mut bytes = MAX_HISTORY_BYTES;
        let mut slots = MAX_HISTORY_ENTRIES;
        for text in [
            self.active.and_then(|id| self.text.get(&id)),
            self.rejected.as_ref().map(|(text, _)| text),
            self.history_draft.as_ref().map(|(text, ..)| text),
        ]
        .into_iter()
        .flatten()
        {
            bytes = bytes.saturating_sub(text.len());
            slots -= 1;
        }
        let history = self
            .opening_input
            .len()
            .saturating_sub(usize::from(keep_latest));
        let count = self.opening_input[..history]
            .iter()
            .rev()
            .take(slots)
            .take_while(|(text, ..)| {
                if text.len() > bytes {
                    return false;
                }
                bytes -= text.len();
                true
            })
            .count();
        self.opening_input.drain(..history - count);
    }

    // Only the local invocation can supply these. Never copy the displayed
    // chat's settings, a positive trust grant or its creation arguments.
    pub(super) fn keep_limits(&mut self, setup: &PreparedSetup, remote: bool) {
        self.tools = if remote { None } else { setup.tools.clone() };
        self.no_approve = !remote && setup.approve == Some(false);
    }

    pub(super) fn restored_setup(&self, remote: bool) -> Result<PreparedSetup, TuiError> {
        if self.blocked() {
            return Err(TuiError::Message(BLOCKED_DRAFT.into()));
        }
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

/// The daemon cannot see keystrokes. Only a terminal that can replace
/// itself may offer to rebuild its untouched preview after activation.
/// Losing the terminal or a busy worker lets that offer expire.
pub(super) struct Preview {
    eligible: bool,
    touched: Option<SessionId>,
    offered: Option<(SessionId, Instant)>,
}

impl Preview {
    pub(super) fn new(setup: &PreparedSetup, local_upgrade: bool) -> Self {
        Self {
            // The handoff keeps tool limits and a denial, but cannot
            // replay a model selection, name or affirmative trust grant.
            eligible: local_upgrade
                && setup.name.is_none()
                && setup.models == Default::default()
                && setup.approve != Some(true),
            touched: None,
            offered: None,
        }
    }

    // Query responses arrive as sequences of keys. Only count input
    // delivered by the palette probe, including keys released on timeout.
    pub(super) fn delivered(
        &mut self,
        event: &Event,
        app: &App,
        actions: &mpsc::Sender<Action>,
        pending: &mut Pending,
    ) {
        if matches!(event, Event::Key(_) | Event::Paste(_))
            || matches!(event, Event::Mouse(mouse) if matches!(mouse.kind, MouseEventKind::Down(_)))
        {
            pending.input();
            self.touch(app, actions);
        }
    }

    fn touch(&mut self, app: &App, actions: &mpsc::Sender<Action>) {
        self.touched = app.fresh.id.or(app.fresh.opening);
        if self.offered.is_some() {
            self.sync(app, actions);
        }
    }

    pub(super) fn sync(&mut self, app: &App, actions: &mpsc::Sender<Action>) {
        if !self.eligible {
            return;
        }
        let wanted = app.fresh.id.filter(|id| {
            self.touched != Some(*id)
                && app.editor.is_empty()
                && app.attachments.is_empty()
                && app.rejected_for_update.is_none()
                && app.blank_for_update().is_some()
                && app.connection.is_none()
                && app.ready_to_refresh()
        });
        if let Some((id, at)) = self.offered {
            if wanted != Some(id) {
                if actions
                    .try_send(Action::PreviewUpdate { id, allow: false })
                    .is_err()
                {
                    return;
                }
                self.offered = None;
            } else if at.elapsed() < Duration::from_secs(3) {
                return;
            }
        }
        if let Some(id) = wanted
            && actions
                .try_send(Action::PreviewUpdate { id, allow: true })
                .is_ok()
        {
            self.offered = Some((id, Instant::now()));
        }
    }
}

/// Before binding we cannot replay a launch prompt or assume the daemon
/// already applied the invocation flags. A previous handoff has already
/// applied its restrictions and carries them for subsequent chats.
pub(super) fn opening_resume(launch: &Launch, rebind: Option<SessionId>) -> Option<SessionId> {
    match launch.mode {
        LaunchMode::Resume {
            session: Some(id),
            initial_prompt: None,
        } if rebind == Some(id)
            || (rebind.is_none() && launch.setup == PreparedSetup::default()) =>
        {
            Some(id)
        }
        _ => None,
    }
}

impl App {
    pub(super) fn reset_upgrade(&mut self) {
        self.upgrade_required = false;
        self.prompt_in_transit = None;
        if self.rejected_for_update.take().is_some() {
            self.attachments.submitted = None;
        }
    }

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

    pub(super) fn start_update_check(&mut self) {
        self.scroll.scroll_to_end();
        if self.checking_update.is_some() {
            self.notice("An update check is already running.".into());
        } else if let Some(check) = &self.manual_update {
            self.checking_update = Some(check());
            self.show_update_check();
            if self.ephemeral || self.fresh.id.is_some() {
                self.notice(
                    "An unsaved chat can hold an update until it is saved or closed.".into(),
                );
            }
        } else {
            self.notice("Open a regular online Quip terminal to check for updates.".into());
        }
    }

    pub(super) fn show_update_check(&mut self) {
        if let Some(check) = &mut self.checking_update {
            let message = check.borrow_and_update().clone();
            self.notice(message);
        }
    }

    fn can_reopen(&self) -> bool {
        !self.gent.busy()
            && !self.anonymous.active()
            && !self.anonymous.lost
            && (!self.ephemeral || self.blank_for_update().is_some())
            && self.orphaned_draft.is_none()
            && (self.session.is_some()
                || self.screen == Screen::Picker
                || self.opening_resume.is_some())
    }

    // A compatible daemon still serves the current client. Switch only
    // between turns, with no pending commands or unsaved dialog state.
    // Check again after verifying the executable, as work can arrive then.
    fn ready_to_refresh(&self) -> bool {
        self.can_reopen()
            // A local install may finish first. Keep the SSH channel open
            // until the other host has answered, even if already verified.
            && self.checking_update.is_none()
            && self.session.is_some()
            && !self.input.menu.active()
            && self.screen == Screen::Chat
            // A compatible daemon cannot rebind an in-memory preview.
            // Check the installed generation even while its socket is away.
            && (self.connection.is_none() || self.blank_for_update().is_some())
            && !self.pending
            && self.prompt_in_transit.is_none()
            && self.directory_resend.is_none()
            && self.compaction.is_none()
            && self.migration.pending.is_none()
            && !matches!(self.restart, super::engine::Restart::Pending)
            && !self.settings_pending()
            && !self.fresh.has_first_turn()
            && !self.attachments.reading
            && self.attachments.paste.is_none()
            && !self.is_working()
            && !self.active_goal()
            && self.started_goal.is_none()
            && self.running_shell().is_none()
            && self.extension_running.is_none()
            && !self.dialog_open()
            && self.search.is_none()
            && !self.branch_summary_working()
            && !self.restoring_inputs
            && self.pause_restore.is_none()
            && self.attachments.submitted.is_none()
            && !self.chat_settings_pending()
            && !self.preference_writes.saving()
            && self.input.goal_commands.is_empty()
            && self.input.goal_pause.is_none()
            && self.input.interrupt_agents.is_none()
            && self.input.close_deadline.is_none()
    }

    // SSH can reattach only to a saved chat. Pin both IDs across the
    // asynchronous protocol check so a switch never inherits its result.
    fn refresh_target(&self) -> Option<Refresh> {
        if !self.ready_to_refresh() {
            return None;
        }
        if !self.paths.as_ref().is_some_and(RuntimePaths::is_remote) {
            return Some(Refresh::Local);
        }
        let session = self.session.as_ref()?;
        let branch = self.branch.as_ref()?;
        (!self.ephemeral
            && self.fresh.id.is_none()
            && !session.archived
            && session.id == branch.session_id
            && session.active_branch == branch.id
            && !self.upgrade_required
            && !self.ticking()
            && self.agent_panel.focus.is_none()
            && !self.saved.open()
            && !self.stream.open()
            && !self.input.edit_external
            && !self.input.suspend)
            .then_some(Refresh::Remote(session.id, branch.id))
    }

    fn editor_selection(&self) -> (usize, usize) {
        let cursor = self.editor.cursor();
        let anchor = self.editor.selection().map_or(cursor, |range| {
            if range.start == cursor {
                range.end
            } else {
                range.start
            }
        });
        (cursor, anchor)
    }

    fn blocked_handoff(&self) -> bool {
        // Test the selected text blobs while they are still borrowed. Neither
        // the draft nor its pending uploads may enter the replacement file.
        let active = self.session.as_ref().map(|s| s.id).or(self.opening_resume);
        let file_blocked = |file: &Attachment| blocked_attachment(&file.item, file.pending_bytes());
        let blocked = |owner: Option<SessionId>, text: &str| {
            marked(text)
                || owner
                    .is_some_and(|id| self.attachments.selected(id, text).iter().any(file_blocked))
        };
        #[cfg(any(test, feature = "native-secrets"))]
        if self.protected.native || self.protected.holding() {
            return true;
        }
        self.public_input.blocked
            || blocked(active, self.editor.text())
            || self
                .editor
                .history_draft()
                .is_some_and(|(text, ..)| blocked(active, text))
            || self
                .editor
                .unsent()
                .any(|(id, text, _)| blocked(Some(id), text))
            || self
                .drafts
                .iter()
                .any(|(id, text)| blocked(Some(*id), text))
            || self
                .rejected_for_update
                .iter()
                .any(|(id, text, _)| blocked(Some(*id), text))
            || self
                .prompt_in_transit
                .iter()
                .any(|(id, text)| blocked(Some(*id), text))
            || self
                .attachments
                .submitted
                .as_ref()
                .is_some_and(|(_, files)| files.iter().any(file_blocked))
    }

    pub(super) fn handoff(&self, incoming: &mut Option<Drafts>) -> Option<Drafts> {
        if incoming.as_ref().is_some_and(Drafts::blocked) {
            return None;
        }
        // Another activation can overtake a replacement between its
        // display-profile read and its first binding. The old draft is
        // still sealed until the matching chat actually opens.
        if self.session.is_none()
            && let Some(drafts) = incoming
        {
            if self.blocked_handoff() {
                return None;
            }
            if !self.can_reopen()
                || drafts.blank.is_some()
                || drafts.session() != self.opening_resume
            {
                return None;
            }
            if self.screen == Screen::Chat {
                if let Some((text, cursor, _)) = self.editor.history_draft()
                    && !text.is_empty()
                {
                    drafts.opening_input.push((text.clone(), *cursor, *cursor));
                } else if !self.editor.is_empty() {
                    let (cursor, anchor) = self.editor_selection();
                    drafts
                        .opening_input
                        .push((self.editor.text().to_owned(), cursor, anchor));
                }
                drafts.bound_opening_input(true);
            }
            return incoming.take();
        }
        self.snapshot_for_update()
    }

    pub(super) fn snapshot_for_update(&self) -> Option<Drafts> {
        if !self.can_reopen() {
            return None;
        }
        if self.blocked_handoff() {
            return None;
        }
        let active = self.session.as_ref().map(|s| s.id).or(self.opening_resume);
        let mut text = self.drafts.clone();
        let mut sources = self.saved_queue_sources.clone();
        let mut rejected = self
            .rejected_for_update
            .as_ref()
            .filter(|(id, _, _)| Some(*id) == active)
            .map(|(_, text, source)| (text.clone(), *source));
        let mut history_draft = None;
        let mut recovered_cursor = None;
        let in_transit = self.prompt_in_transit.as_ref().filter(|(id, _)| {
            self.upgrade_required && self.screen == Screen::Chat && Some(*id) == active
        });
        // The picker reuses the editor for queries and renames. The chat
        // draft was already cached by the switch.
        if self.screen == Screen::Chat
            && let Some(id) = active
        {
            history_draft = self.editor.history_draft().cloned();
            text.insert(id, self.editor.text().to_owned());
            sources.remove(&id);
            if let Some(source) = self.editor.queued {
                sources.insert(id, source);
            }
            // An incompatible daemon can reject a background read before
            // the worker returns the prompt. Never replay that action.
            if let Some((_, prompt)) = in_transit {
                if self.editor.is_empty() && history_draft.is_none() {
                    text.insert(id, prompt.clone());
                    recovered_cursor = Some(prompt.len());
                    if let Some(source) = self.submitted_queue_source {
                        sources.insert(id, source);
                    }
                } else {
                    rejected = Some((prompt.clone(), self.submitted_queue_source));
                }
            }
        }
        // A displaced edit can be the only remaining owner of a file.
        // Include those chats without filling the draft cache with blanks.
        let mut owners: HashSet<_> = text.keys().copied().collect();
        let mut unsent = Vec::new();
        let mut other_unsent = Vec::new();
        for (id, draft, source) in self.editor.unsent() {
            owners.insert(id);
            if Some(id) == active {
                unsent.push((draft.to_owned(), source));
            } else {
                other_unsent.push((id, draft.to_owned(), source));
            }
        }
        let files = owners
            .into_iter()
            .filter_map(|id| {
                let mut texts = vec![text.get(&id).map(String::as_str)];
                texts.extend(self.editor.unsent_for(id).map(|(draft, _)| Some(draft)));
                if Some(id) == active {
                    texts.push(rejected.as_ref().map(|(text, _)| text.as_str()));
                    texts.push(history_draft.as_ref().map(|(text, ..)| text.as_str()));
                }
                let mut selected = self.attachments.selected_by_any(id, &texts);
                // A directory retry can keep the submitted files separate
                // from a newer edit. Carry both until its receipt arrives.
                if Some(id) == active
                    && in_transit.is_some()
                    && let Some((owner, files)) = &self.attachments.submitted
                    && *owner == id
                {
                    for file in files {
                        if !selected.iter().any(|item| item.item == file.item) {
                            selected.push(file.clone());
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
        let (cursor, anchor) = if let Some(end) = recovered_cursor {
            (end, end)
        } else if self.screen == Screen::Picker {
            let end = active.and_then(|id| text.get(&id)).map_or(0, String::len);
            (end, end)
        } else {
            self.editor_selection()
        };
        Some(Drafts {
            colors: self.theme.reports().clone(),
            tools: None,
            no_approve: false,
            active,
            blank: self.blank_for_update().cloned(),
            rejected,
            history_draft,
            unsent,
            other_unsent,
            opening_input: Vec::new(),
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
        if self.blocked_handoff() || drafts.blocked() {
            self.status = BLOCKED_DRAFT.into();
            return;
        }
        let active = self.session.as_ref().map(|s| s.id);
        if drafts.blank.as_ref() != self.blank_for_update()
            || (drafts.blank.is_none() && drafts.active != active)
        {
            self.status = "The chat changed. Its draft was not applied here.".into();
            return;
        }
        self.reset_upgrade();
        let mut restored = Vec::new();
        for (target, files) in std::mem::take(&mut drafts.files) {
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
        if let Some(id) = active {
            self.editor.bind_history(id);
        }
        // Inserting into history leaves browsing mode. Recover the edit
        // behind Up before adding any entries from earlier clients.
        if let Some((draft, cursor, queued)) = self.editor.history_draft().cloned()
            && !draft.is_empty()
            && self.editor.set_draft(&draft, queued).is_ok()
        {
            self.editor.select(cursor, cursor);
        }
        if self.editor.is_empty()
            && let Some((typed, cursor, anchor)) = drafts.opening_input.pop()
            && self.editor.set_text(&typed).is_ok()
        {
            self.editor.select(anchor, cursor);
        }
        drafts.bound_opening_input(false);
        for (id, earlier, queued) in drafts.other_unsent {
            self.editor.remember_unsent(id, &earlier, queued);
        }
        let Some(previous) = drafts.active else {
            self.drafts.extend(drafts.text);
            self.saved_queue_sources.extend(drafts.sources);
            return;
        };
        let mut text = drafts.text.remove(&previous).unwrap_or_default();
        let mut source = drafts.sources.remove(&previous);
        let owner = active.unwrap_or(previous);
        for (earlier, queued) in drafts.unsent {
            self.editor.remember_unsent(owner, &earlier, queued);
        }
        // Fresh typing takes precedence. Keep the recalled entry behind
        // both unsent drafts in the bounded history.
        if !self.editor.is_empty()
            && let Some((draft, _, queued)) = drafts.history_draft.take()
            && !draft.trim().is_empty()
        {
            self.editor.record_recalled(owner, &text, source);
            text = draft;
            source = queued;
        }
        if let Some((earlier, source)) = drafts.rejected {
            self.editor.remember_unsent(owner, &earlier, source);
            self.status = "Quip updated. Press Up to recover the previous prompt.".into();
        }
        self.drafts.extend(drafts.text);
        self.saved_queue_sources.extend(drafts.sources);
        if self.editor.is_empty() {
            if let Some((draft, cursor, queued)) = drafts.history_draft
                && self.editor.set_draft(&draft, queued).is_ok()
            {
                // Recreate one Up so Down returns to the unfinished draft.
                self.editor.select(cursor, cursor);
                self.editor.record_recalled(owner, &text, source);
                self.editor.history_previous();
            } else if self.editor.set_draft(&text, source).is_err() {
                return;
            }
            self.editor.select(drafts.anchor, drafts.cursor);
        } else if !text.is_empty() {
            self.editor.remember_unsent(owner, &text, source);
            self.status = "Quip updated. Press Up to recover your earlier draft.".into();
        }
        for (typed, ..) in drafts.opening_input {
            self.editor.remember_unsent(owner, &typed, None);
            self.status = "Quip updated. Press Up to recover your earlier draft.".into();
        }
    }

    pub(super) fn update_unavailable(&self) -> String {
        if self.blocked_handoff() {
            return BLOCKED_DRAFT.into();
        }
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Refresh {
    Local,
    Remote(SessionId, BranchId),
}

/// Verifying the replacement may take time. Leave typing and closing responsive,
/// and copy the editor only when the new client is actually ready.
#[derive(Default)]
pub(super) struct Pending {
    task: Option<tokio::task::JoinHandle<Option<PathBuf>>>,
    target: Option<Refresh>,
    checked: Option<Instant>,
    last_input: Option<Instant>,
}

impl Pending {
    pub(super) fn input(&mut self) {
        self.last_input = Some(Instant::now());
    }

    fn quiet(&self) -> bool {
        self.last_input
            .is_none_or(|at| at.elapsed() >= Duration::from_millis(750))
    }

    /// Never use local installation evidence alone to retire a working
    /// SSH client. Legacy connections without a verifier stay attached.
    pub(super) fn observe(&mut self, options: &crate::ClientOptions, app: &App) {
        if self.task.is_none()
            && self.checked.is_none()
            && self.quiet()
            && let Some(target) = app.refresh_target()
        {
            let verify = match target {
                Refresh::Local => &options.updated_client,
                Refresh::Remote(..) => &options.remote_refresh,
            };
            if let Some(verify) = verify.clone() {
                self.target = Some(target);
                self.task = Some(tokio::task::spawn_blocking(move || verify()));
            }
        }
    }

    pub(super) fn required(&self) -> bool {
        self.checked.is_some()
    }

    pub(super) fn may_reopen(&self, app: &App) -> bool {
        self.required()
            || (self.quiet() && self.target.is_some() && self.target == app.refresh_target())
    }

    pub(super) fn cancel_remote(&mut self) {
        if matches!(self.target, Some(Refresh::Remote(..))) {
            self.cancel();
        }
    }

    pub(super) fn check(&mut self, verify: Option<&crate::ClientVerifier>, app: &mut App) {
        // A refusal needs the ordinary recovery path. The optional SSH
        // check may still be waiting on the previous connection.
        self.cancel_remote();
        if self.task.is_some() {
            // A protocol refusal overtakes a compatible-client check.
            // Reuse that verification and retry if it finds nothing.
            self.checked.get_or_insert_with(Instant::now);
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
        self.target = None;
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
    use crate::app::tests::{attached, key, running};

    fn local_update() -> crate::ClientOptions {
        crate::ClientOptions {
            updated_client: Some(Arc::new(|| Some("/verified/quip".into()))),
            ..Default::default()
        }
    }

    fn ssh_update() -> crate::ClientOptions {
        crate::ClientOptions {
            remote_refresh: Some(Arc::new(|| Some("/compatible/quip".into()))),
            ..local_update()
        }
    }

    fn ssh_paths() -> RuntimePaths {
        let mut paths = RuntimePaths::new("/state", "/config").unwrap();
        paths.remote = true;
        paths
    }

    fn transfer(app: &App) -> Drafts {
        serde_json::from_slice(&serde_json::to_vec(&app.snapshot_for_update().unwrap()).unwrap())
            .unwrap()
    }

    fn idle_chat(app: &App) -> Update {
        Update::Attached {
            ephemeral: false,
            session: Box::new(app.session.clone().unwrap()),
            branch: app.branch.clone().unwrap(),
            nodes: Vec::new(),
            run: None,
            summaries: Vec::new(),
            names: Default::default(),
        }
    }

    #[test]
    fn reopening_inherits_colors_without_probing_again_even_on_legacy_handoffs() {
        let mut original = attached();
        let colors = crate::palette::fixtures::dark();
        original.theme.on_reports(colors.clone());
        let drafts = transfer(&original);
        assert_eq!(drafts.colors, colors);
        let mut json = serde_json::to_value(&drafts).unwrap();
        json.as_object_mut().unwrap().remove("colors").unwrap();
        let legacy: Drafts = serde_json::from_value(json).unwrap();
        for remote in [false, true] {
            for incoming in [&drafts, &legacy] {
                let mut next = attached();
                let (probe, on_attach) = next.start_palette(Some(incoming), remote);
                assert!(!on_attach);
                assert!(probe.can_handoff());
                assert_eq!(next.theme.reports(), &incoming.colors);
            }
        }
        assert_eq!(legacy.colors, crate::palette::Reports::default());
        let (probe, on_attach) = attached().start_palette(None, true);
        assert!(probe.can_handoff());
        assert!(on_attach);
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
    fn down_recovers_the_edited_queue_entry_after_reopening_in_history() {
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        let borrow = QueuedDraftId {
            goal_id: GoalId::new(),
            input_id: NodeId::new(),
        };
        let file = Attachment::text("[test]".into(), "contents".into());
        app.attachments.restore(id, vec![file.clone()]);
        app.editor.record_history("older");
        app.editor
            .set_draft("original", Some(QueuedText::Borrowed(borrow)))
            .unwrap();
        app.editor.insert(" [test]").unwrap();
        app.editor.select(4, 4);
        app.editor.history_previous();
        app.editor.select(4, 1);
        assert!(app.ready_to_refresh());
        let drafts = transfer(&app);
        app.attachments.forget(id);
        app.editor = Editor::new();
        app.restore_after_update(drafts);
        assert_eq!(app.editor.text(), "older");
        assert_eq!(app.editor.selected_text(), Some("lde"));
        assert_eq!(app.editing_queued(), None);
        app.editor.navigate_down(80);
        assert_eq!(app.editor.text(), "original [test]");
        assert_eq!(app.editor.cursor(), 4);
        assert_eq!(app.editing_queued(), Some(borrow));
        assert!(app.attachments.selected(id, app.editor.text()) == vec![file]);
        assert!(!app.pending);
    }

    #[test]
    fn accepting_a_prompt_keeps_attachments_in_the_edit_behind_history() {
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        let file = Attachment::text("[note]".into(), "keep".into());
        let unused = Attachment::text("[unused]".into(), "remove".into());
        app.editor.record_history("submitted");
        app.editor.insert("next [note]").unwrap();
        app.attachments.restore(id, vec![file.clone(), unused]);
        app.editor.history_previous();
        app.update(Update::Accepted);
        app.editor.history_next();
        assert!(app.attachments.selected(id, "next [note] [unused]") == vec![file]);
    }

    #[test]
    fn overlapping_attachment_labels_keep_their_order_after_reopening() {
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        let files = vec![
            Attachment::text("[first]".into(), "one".into()),
            Attachment::text("[second]".into(), "two".into()),
        ];
        app.attachments.restore(id, files.clone());
        app.editor.record_history("previous [second]");
        app.editor.insert("next [first] [second]").unwrap();
        app.editor.history_previous();
        let drafts = transfer(&app);
        app.attachments.forget(id);
        app.editor = Editor::new();
        app.restore_after_update(drafts);
        app.editor.history_next();
        assert!(app.attachments.selected(id, app.editor.text()) == files);
    }

    #[test]
    fn typing_during_reopen_keeps_the_history_draft_and_refused_prompt() {
        let mut app = attached();
        app.editor.set_text("unfinished").unwrap();
        app.submitted_queue_source = Some(QueuedText::Literal);
        app.update(Update::Upgrade {
            draft: Some("/refused".into()),
        });
        app.editor.history_previous();
        assert_eq!(app.editor.text(), "/refused");
        let drafts = transfer(&app);
        app.editor = Editor::new();
        app.editor.insert("fresh typing").unwrap();
        app.restore_after_update(drafts);
        assert_eq!(app.editor.text(), "fresh typing");
        app.editor.history_previous();
        assert_eq!(app.editor.text(), "unfinished");
        assert_eq!(app.editor.queued, None);
        app.editor.history_previous();
        assert_eq!(app.editor.text(), "/refused");
        assert_eq!(app.editor.queued, Some(QueuedText::Literal));
        assert!(!app.pending);
    }

    #[test]
    fn terminal_color_replies_leave_preview_eligible_until_real_input() {
        use crate::palette::fixtures;
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let (tx, mut rx) = mpsc::channel(8);
        let mut app = fresh::tests::blank();
        let original = app.fresh.id.take().unwrap();
        app.fresh.opening = Some(original);
        let mut preview = Preview::new(&PreparedSetup::default(), true);
        let mut pending = Pending::default();
        for before_attach in [true, false] {
            let colors = fixtures::reports(Some([200, 15, 0]), Some([30, 50, 60]));
            let mut probe = fixtures::probe(Default::default());
            fixtures::send_reports(&mut probe, &colors, |event| {
                preview.delivered(&event, &app, &tx, &mut pending)
            });
            assert!(pending.last_input.is_none());
            if before_attach {
                app.fresh.id = app.fresh.opening.take();
            } else {
                preview.offered.as_mut().unwrap().1 = Instant::now() - Duration::from_secs(4);
            }
            preview.sync(&app, &tx);
            assert!(
                matches!(rx.try_recv(), Ok(Action::PreviewUpdate {id, allow: true}) if id == original)
            );
        }

        let mut probe = fixtures::probe(Default::default());
        let key = Event::Key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE));
        probe.filter(key, |event| {
            preview.delivered(&event, &app, &tx, &mut pending)
        });
        assert!(pending.last_input.is_some());
        assert!(
            matches!(rx.try_recv(), Ok(Action::PreviewUpdate {id, allow: false}) if id == original)
        );
        preview.sync(&app, &tx);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn only_an_untouched_local_preview_can_yield_to_an_update() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut app = fresh::tests::blank();
        let original = app.fresh.id.unwrap();
        Preview::new(&PreparedSetup::default(), false).sync(&app, &tx);
        for setup in [
            PreparedSetup {
                approve: Some(true),
                ..Default::default()
            },
            PreparedSetup {
                name: Some("keep".into()),
                ..Default::default()
            },
        ] {
            Preview::new(&setup, true).sync(&app, &tx);
        }
        let mut preview = Preview::new(&PreparedSetup::default(), true);
        preview.sync(&attached(), &tx);
        app.editor.set_text("restored draft").unwrap();
        preview.sync(&app, &tx);
        assert!(rx.try_recv().is_err());
        app.editor = Editor::new();
        preview.sync(&app, &tx);
        assert!(
            matches!(rx.try_recv(), Ok(Action::PreviewUpdate { id, allow: true }) if id == original)
        );
        preview.sync(&app, &tx);
        assert!(rx.try_recv().is_err());
        preview.offered.as_mut().unwrap().1 = Instant::now() - Duration::from_secs(4);
        preview.sync(&app, &tx);
        assert!(
            matches!(rx.try_recv(), Ok(Action::PreviewUpdate { id, allow: true }) if id == original)
        );
        preview.touch(&app, &tx);
        assert!(
            matches!(rx.try_recv(), Ok(Action::PreviewUpdate { id, allow: false }) if id == original)
        );
        preview.sync(&app, &tx);
        assert!(rx.try_recv().is_err());
        let next = fresh::tests::blank();
        preview.sync(&next, &tx);
        assert!(
            matches!(rx.try_recv(), Ok(Action::PreviewUpdate { id, allow: true }) if Some(id) == next.fresh.id)
        );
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
    fn required_update_in_the_picker_keeps_displaced_edits_and_only_their_files() {
        for input in ["", "/resume", "unfinished"] {
            let mut original = attached();
            let id = original.session.as_ref().unwrap().id;
            let file = Attachment::text("[note]".into(), "original".into());
            original.attachments.restore(id, vec![file.clone()]);
            original
                .editor
                .set_draft("!review [note]", Some(QueuedText::Literal))
                .unwrap();

            // Typing as the first replacement opens puts the old draft
            // in history. The new input may be cleared before switching.
            let mut app = App::default();
            app.editor.insert("new").unwrap();
            app.update(idle_chat(&original));
            app.restore_after_update(transfer(&original));
            assert_eq!(app.editor.text(), "new");
            app.editor.set_text(input).unwrap();
            app.attachments.restore(
                id,
                vec![Attachment::text("[query]".into(), "unused".into())],
            );
            let (tx, mut rx) = mpsc::channel(2);
            if input == "/resume" {
                assert!(!app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx));
            } else {
                assert!(app.send(&tx, Action::Picker));
            }
            assert!(matches!(rx.try_recv(), Ok(Action::Picker)));
            app.update(Update::Picker(Vec::new()));
            app.editor.insert("search [query]").unwrap();
            app.update(Update::Upgrade { draft: None });

            let mut next = App::default();
            next.update(idle_chat(&app));
            next.restore_after_update(transfer(&app));
            let cached = if input == "unfinished" { input } else { "" };
            assert_eq!(next.editor.text(), cached);
            assert!(next.attachments.selected(id, "[query]").is_empty());
            next.editor.home();
            assert!(!next.key(key(KeyCode::Up, KeyModifiers::NONE), &tx));
            assert_eq!(next.editor.text(), "!review [note]");
            assert_eq!(next.editor.queued, Some(QueuedText::Literal));
            assert!(next.attachments.selected(id, next.editor.text()) == vec![file]);
            next.editor.history_next();
            assert_eq!(next.editor.text(), cached);
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn switching_chats_never_reassigns_an_unclaimed_edit_or_its_file() {
        let borrowed = QueuedText::Borrowed(QueuedDraftId {
            goal_id: GoalId::new(),
            input_id: NodeId::new(),
        });
        for (source, newer) in [(QueuedText::Literal, ""), (borrowed, "newer")] {
            let mut original = attached();
            let owner = original.session.as_ref().unwrap().id;
            let file = Attachment::text("[note]".into(), "original".into());
            original.attachments.restore(owner, vec![file.clone()]);
            original
                .editor
                .set_draft("!earlier [note]", Some(source))
                .unwrap();

            // Typing during the first reopen displaces the original edit.
            let mut app = App::default();
            app.editor.insert("newer").unwrap();
            app.update(idle_chat(&original));
            app.restore_after_update(transfer(&original));
            app.editor.set_text(newer).unwrap();
            let other = attached();
            let target = other.session.as_ref().unwrap().id;
            let (tx, mut rx) = mpsc::channel(2);
            assert!(app.send(&tx, Action::Attach(target)));
            assert!(matches!(rx.try_recv(), Ok(Action::Attach(id)) if id == target));
            app.update(idle_chat(&other));
            app.editor.history_previous();
            assert!(app.editor.is_empty() && app.editor.queued.is_none());

            // A search in the second chat cannot claim the first chat's file.
            app.attachments.restore(
                target,
                vec![Attachment::text("[note]".into(), "unused".into())],
            );
            assert!(app.send(&tx, Action::Picker));
            assert!(matches!(rx.try_recv(), Ok(Action::Picker)));
            app.update(Update::Picker(Vec::new()));
            app.editor.insert("[note]").unwrap();
            app.update(Update::Upgrade { draft: None });
            let snapshot = transfer(&app);
            assert!(snapshot.unsent.is_empty());
            assert_eq!(snapshot.text.contains_key(&owner), !newer.is_empty());
            assert!(snapshot.files.contains_key(&owner) && !snapshot.files.contains_key(&target));

            let mut next = App::default();
            next.update(idle_chat(&other));
            next.restore_after_update(snapshot);
            next.editor.history_previous();
            assert!(next.editor.is_empty() && next.editor.queued.is_none());
            assert!(next.attachments.selected(target, "[note]").is_empty());
            assert!(next.send(&tx, Action::Attach(owner)));
            assert!(matches!(rx.try_recv(), Ok(Action::Attach(id)) if id == owner));
            next.update(idle_chat(&original));
            assert_eq!(next.editor.text(), newer);
            next.editor.history_previous();
            assert_eq!(next.editor.text(), "!earlier [note]");
            assert_eq!(next.editor.queued, Some(source));
            assert!(next.attachments.selected(owner, next.editor.text()) == vec![file]);
            next.editor.history_next();
            assert_eq!(next.editor.text(), newer);
            assert!(next.editor.queued.is_none() && !next.pending && rx.try_recv().is_err());
        }
    }

    #[test]
    fn deleting_the_attached_chat_keeps_only_other_chats_unclaimed_edits() {
        let mut app = attached();
        let owner = app.session.as_ref().unwrap().id;
        let original = idle_chat(&app);
        let file = Attachment::text("[note]".into(), "keep".into());
        let text = "!pending [note]";
        app.attachments.restore(owner, vec![file.clone()]);
        app.editor
            .remember_unsent(owner, text, Some(QueuedText::Literal));
        let other = attached();
        let mut deleted = other.session.clone().unwrap();
        let (tx, mut rx) = mpsc::channel(2);
        assert!(app.send(&tx, Action::Attach(deleted.id)));
        assert!(matches!(rx.try_recv(), Ok(Action::Attach(id)) if id == deleted.id));
        app.update(idle_chat(&other));
        app.editor.record_history("ordinary prompt");
        app.editor
            .remember_unsent(deleted.id, "discard [note]", None);
        app.attachments.restore(
            deleted.id,
            vec![Attachment::text("[note]".into(), "discard".into())],
        );
        deleted.archived = true;
        app.update(Update::Deleted(deleted));
        assert!(app.session.is_none() && app.editor.is_empty());
        app.update(Update::Picker(Vec::new()));
        let snapshot = transfer(&app);
        assert_eq!(snapshot.other_unsent.len(), 1);
        assert_eq!(snapshot.files.len(), 1);
        assert!(snapshot.files.contains_key(&owner));

        assert!(app.send(&tx, Action::Attach(owner)));
        assert!(matches!(rx.try_recv(), Ok(Action::Attach(id)) if id == owner));
        app.update(original);
        app.editor.history_previous();
        assert_eq!(app.editor.text(), text);
        assert_eq!(app.editor.queued, Some(QueuedText::Literal));
        assert!(app.attachments.selected(owner, text) == vec![file]);
        app.editor.history_previous();
        assert_eq!(app.editor.text(), text);
        app.editor.history_next();
        assert!(app.editor.is_empty() && !app.pending && rx.try_recv().is_err());
    }

    #[test]
    fn blocked_alt_enter_stays_literal_on_plain_enter_after_reopening() {
        for input in ["!echo follow-up", "/debug"] {
            let mut app = attached();
            app.run = Some(running(&app));
            app.update(Update::Upgrade { draft: None });
            app.editor.set_text(input).unwrap();
            let (tx, mut rx) = mpsc::channel(2);
            assert!(!app.key(key(KeyCode::Enter, KeyModifiers::ALT), &tx));
            assert!(rx.try_recv().is_err());

            let mut next = App::default();
            next.update(idle_chat(&app));
            next.restore_after_update(transfer(&app));
            assert_eq!(next.editor.text(), input);
            assert_eq!(next.editor.queued, Some(QueuedText::Literal));
            assert!(!next.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx));
            assert!(matches!(
                rx.try_recv(),
                Ok(Action::Submit { text, from_queue: Some(QueuedText::Literal), .. }) if text == input
            ));
            assert!(next.running_shell().is_none() && rx.try_recv().is_err());
        }
    }

    #[test]
    fn enter_while_reopening_leaves_the_draft_editable_and_never_replays_it() {
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        let (tx, mut rx) = mpsc::channel(4);
        app.update(Update::Upgrade { draft: None });
        let file = Attachment::text("[note]".into(), "draft".into());
        app.attachments.restore(id, vec![file.clone()]);
        app.editor
            .set_draft("!send [note]", Some(QueuedText::Literal))
            .unwrap();
        for kind in [QueuedInputKind::Steering, QueuedInputKind::FollowUp] {
            assert!(!app.submit(&tx, kind));
            assert!(rx.try_recv().is_err());
            assert_eq!(app.editor.text(), "!send [note]");
            assert!(app.status.contains("Enter"));
        }
        app.editor.insert(" later").unwrap();
        let saved = transfer(&app);
        app.editor = Editor::new();
        app.attachments.forget(id);
        app.restore_after_update(saved);
        assert_eq!(app.editor.text(), "!send [note] later");
        assert_eq!(app.editor.queued, Some(QueuedText::Literal));
        assert!(app.attachments.selected(id, app.editor.text()) == vec![file]);
        assert!(!app.pending);
        app.editor.set_text("/close").unwrap();
        assert!(app.submit(&tx, QueuedInputKind::Steering));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_background_refusal_can_overtake_a_submitted_prompt() {
        for next in ["", "new typing"] {
            let mut app = attached();
            let id = app.session.as_ref().unwrap().id;
            let (tx, mut rx) = mpsc::channel(4);
            let file = Attachment::text("[note]".into(), "contents".into());
            app.attachments.restore(id, vec![file.clone()]);
            app.editor
                .set_draft("/pending [note]", Some(QueuedText::Literal))
                .unwrap();
            assert!(!app.submit(&tx, QueuedInputKind::Steering));
            assert!(matches!(rx.try_recv(), Ok(Action::Submit { .. })));
            assert!(app.editor.is_empty());
            if !next.is_empty() {
                // During a retry only the submission owns this snapshot.
                app.attachments.forget(id);
            }
            app.editor.insert(next).unwrap();
            // The worker's refresh was refused before it read the action.
            app.update(Update::Upgrade { draft: None });
            let saved = transfer(&app);
            app.editor = Editor::new();
            app.attachments.forget(id);
            app.restore_after_update(saved);
            if !next.is_empty() {
                assert_eq!(app.editor.text(), next);
                app.editor.history_previous();
            }
            assert_eq!(app.editor.text(), "/pending [note]");
            assert_eq!(app.editor.queued, Some(QueuedText::Literal));
            assert!(app.attachments.selected(id, app.editor.text()) == vec![file]);
        }
    }

    #[test]
    fn agent_mail_overtaken_by_an_update_is_editable_until_accepted() {
        for command in [
            "/agents follow-up Scout investigate the regression",
            "/agents reply the new test passes",
        ] {
            for accepted in [false, true] {
                let mut app = attached();
                let (tx, mut rx) = mpsc::channel(4);
                app.editor.set_text(command).unwrap();
                assert!(!app.submit(&tx, QueuedInputKind::Steering));
                assert!(matches!(rx.try_recv(), Ok(Action::AgentActivity { .. })));
                assert!(app.editor.is_empty());
                if accepted {
                    app.update(Update::Accepted);
                }
                app.update(Update::Upgrade { draft: None });
                let saved = transfer(&app);
                app.editor = Editor::new();
                app.restore_after_update(saved);
                assert_eq!(app.editor.text(), if accepted { "" } else { command });
                assert_eq!(app.editor.queued, None);
                assert!(rx.try_recv().is_err());
            }
        }
    }

    #[test]
    fn a_later_paste_preserves_the_displaced_drafts_file_across_updates() {
        use super::attachments::Pasted;

        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        let original = Attachment::text("/one".into(), "original".into());
        let changed = Attachment::text("/one".into(), "changed".into());
        let other = Attachment::text("/two".into(), "another".into());
        app.attachments.restore(id, vec![original.clone()]);
        app.editor.set_text("review /one").unwrap();
        let saved = transfer(&app);
        app.editor = Editor::new();
        app.editor.insert("next").unwrap();
        app.restore_after_update(saved);
        assert!(!app.finish_paste(id, Pasted::Files("/one".into(), vec![changed])));
        assert!(app.status.contains("earlier version"));
        assert_eq!(app.editor.text(), "next");
        assert!(app.finish_paste(id, Pasted::Files("/two".into(), vec![other.clone()])));
        let saved = transfer(&app);
        app.editor = Editor::new();
        app.attachments.forget(id);
        app.restore_after_update(saved);
        assert!(app.attachments.selected(id, app.editor.text()) == vec![other]);
        app.editor.history_previous();
        assert_eq!(app.editor.text(), "review /one");
        assert!(app.attachments.selected(id, app.editor.text()) == vec![original]);
    }

    #[test]
    fn pasting_during_a_refusal_cannot_replace_an_earlier_snapshot() {
        use super::attachments::Pasted;

        for returned in [false, true] {
            let mut app = attached();
            let id = app.session.as_ref().unwrap().id;
            let (tx, mut rx) = mpsc::channel(4);
            let original = Attachment::text("/one".into(), "original".into());
            let changed = Attachment::text("/one".into(), "changed".into());
            app.attachments.restore(id, vec![original.clone()]);
            app.editor.set_text("review /one").unwrap();
            assert!(!app.submit(&tx, QueuedInputKind::Steering));
            assert!(matches!(rx.try_recv(), Ok(Action::Submit { .. })));
            app.editor.insert("next").unwrap();
            app.update(Update::Upgrade {
                draft: returned.then(|| "review /one".to_owned()),
            });
            assert!(!app.finish_paste(id, Pasted::Files("/one".into(), vec![changed])));
            assert!(app.status.contains("earlier version"));
            let saved = transfer(&app);
            app.editor = Editor::new();
            app.attachments = Default::default();
            app.restore_after_update(saved);
            assert_eq!(app.editor.text(), "next");
            app.editor.history_previous();
            assert_eq!(app.editor.text(), "review /one");
            assert!(app.attachments.selected(id, app.editor.text()) == vec![original]);
        }
    }

    #[test]
    fn an_accepted_prompt_is_never_carried_as_an_unsent_edit() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(4);
        app.editor.set_text("sent").unwrap();
        assert!(!app.submit(&tx, QueuedInputKind::Steering));
        assert!(matches!(rx.try_recv(), Ok(Action::Submit { .. })));
        app.update(Update::Accepted);
        app.editor.insert("later").unwrap();
        app.update(Update::Upgrade { draft: None });
        let saved = transfer(&app);
        app.editor = Editor::new();
        app.restore_after_update(saved);
        app.editor.history_previous();
        assert_eq!(app.editor.text(), "later");
        assert!(app.editor.history_draft().is_none());
    }

    #[test]
    fn a_second_update_keeps_only_unclaimed_drafts_in_input_history() {
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        let file = Attachment::text("[note]".into(), "keep".into());
        app.attachments.restore(id, vec![file.clone()]);
        app.editor
            .set_draft("!unsent [note]", Some(QueuedText::Literal))
            .unwrap();
        let saved = transfer(&app);
        app.editor = Editor::new();
        app.editor.insert("new draft").unwrap();
        app.restore_after_update(saved);
        app.editor.record_history("ordinary history");
        app.editor
            .remember_unsent(SessionId::new(), "other chat", None);
        app.update(Update::Accepted);
        let saved = transfer(&app);
        app.editor = Editor::new();
        app.attachments.forget(id);
        app.restore_after_update(saved);
        assert_eq!(app.editor.text(), "new draft");
        app.editor.history_previous();
        assert_eq!(app.editor.text(), "!unsent [note]");
        assert_eq!(app.editor.queued, Some(QueuedText::Literal));
        assert!(app.attachments.selected(id, app.editor.text()) == vec![file]);
        app.editor.history_next();
        assert_eq!(app.editor.text(), "new draft");
        assert!(transfer(&app).unsent.is_empty());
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

    #[test]
    fn client_replacement_checks_unclaimed_and_refused_edits_before_snapshotting() {
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        let other = SessionId::new();
        app.update(Update::Upgrade { draft: None });
        app.editor.set_text("keep this").unwrap();
        app.prompt_in_transit = Some((id, "/secret sample".into()));
        assert!(app.snapshot_for_update().is_none());
        app.prompt_in_transit = None;
        app.rejected_for_update = Some((
            id,
            "before secret`example".into(),
            Some(QueuedText::Literal),
        ));
        assert!(app.handoff(&mut None).is_none());
        assert_eq!(app.update_unavailable(), BLOCKED_DRAFT);
        app.rejected_for_update = None;
        app.drafts.insert(other, "/secret".into());
        assert!(app.snapshot_for_update().is_none());
        app.drafts.clear();
        app.editor
            .remember_unsent(other, "secret```\nsample\n```", None);
        // The editor now refuses the entry even before the handoff guard.
        assert!(app.editor.unsent_for(other).next().is_none());
        assert!(app.snapshot_for_update().is_some());
        app.editor.forget_drafts(other);
        assert!(app.handoff(&mut None).is_some());
        assert_eq!(app.editor.text(), "keep this");
    }

    #[test]
    fn an_older_handoff_must_be_safe_in_every_slot_before_forwarding_or_restoring() {
        let fixtures: [fn(&mut Drafts); 7] = [
            |d| {
                d.text.insert(d.active.unwrap(), "/secret sample".into());
            },
            |d| {
                d.text
                    .insert(SessionId::new(), "before secret`example`".into());
            },
            |d| d.rejected = Some(("/secret".into(), Some(QueuedText::Literal))),
            |d| d.history_draft = Some(("secret```\nsample".into(), 0, None)),
            |d| d.unsent.push(("before /secret\tsample".into(), None)),
            |d| {
                d.other_unsent
                    .push((SessionId::new(), "secret`".into(), None))
            },
            |d| {
                d.opening_input
                    .push(("sec\x1b[0mret`example`".into(), 0, 0))
            },
        ];
        for inject in fixtures {
            let mut app = attached();
            let mut drafts = transfer(&app);
            inject(&mut drafts);
            for remote in [false, true] {
                assert!(drafts.restored_setup(remote).is_err());
            }
            let mut opening = App {
                opening_resume: drafts.active,
                ..Default::default()
            };
            opening.editor.set_text("later").unwrap();
            let count = drafts.opening_input.len();
            let mut incoming = Some(drafts);
            assert!(opening.handoff(&mut incoming).is_none());
            let drafts = incoming.unwrap();
            assert_eq!(drafts.opening_input.len(), count);

            app.update(Update::Upgrade { draft: None });
            app.editor.set_text("current edit").unwrap();
            app.restore_after_update(drafts);
            assert_eq!(app.status, BLOCKED_DRAFT);
            assert!(app.upgrade_required);
            assert!(app.drafts.is_empty());
            assert!(app.editor.unsent().next().is_none());
            let (tx, mut rx) = mpsc::channel(1);
            assert!(!app.submit(&tx, QueuedInputKind::Steering));
            assert!(rx.try_recv().is_err());
            assert_eq!(app.editor.text(), "current edit");
        }
    }

    #[test]
    fn replacement_checks_fresh_typing_and_the_edit_behind_up() {
        let app = attached();
        let mut incoming = Some(transfer(&app));
        let mut opening = App {
            opening_resume: app.session.as_ref().map(|s| s.id),
            ..Default::default()
        };
        opening.editor.record_history("previous");
        assert!(opening.editor.set_text("/secret sample").is_err());
        opening.editor.set_text("/secret").unwrap();
        assert!(opening.handoff(&mut incoming).is_none());
        opening.editor.history_previous();
        assert_eq!(opening.editor.text(), "previous");
        assert!(opening.handoff(&mut incoming).is_none());
        assert!(incoming.as_ref().unwrap().opening_input.is_empty());
        let plain = "discuss /secrets and [secret 1]";
        opening.editor.set_text(plain).unwrap();
        let saved = opening.handoff(&mut incoming).unwrap();
        assert_eq!(saved.opening_input[0].0, plain);
    }

    #[test]
    fn client_replacement_checks_staged_text_before_encoding_and_on_receipt() {
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        app.editor.set_text("[note]").unwrap();
        let mut earlier = transfer(&app);
        let file = Attachment::text("[note]".into(), "secret`example`".into());
        earlier.files.insert(
            id,
            vec![FileDraft {
                data: file.pending_bytes().map(|bytes| STANDARD.encode(bytes)),
                item: file.item.clone(),
            }],
        );
        app.attachments.restore(id, vec![file.clone()]);
        assert!(app.snapshot_for_update().is_none());
        assert_eq!(app.update_unavailable(), BLOCKED_DRAFT);
        app.attachments.forget(id);
        app.update(Update::Upgrade { draft: None });
        app.prompt_in_transit = Some((id, "plain".into()));
        app.attachments.submitted = Some((id, vec![file]));
        assert!(app.snapshot_for_update().is_none());
        app.attachments.submitted = None;
        app.restore_after_update(earlier);
        assert_eq!(app.status, BLOCKED_DRAFT);
        assert!(app.attachments.is_empty());
        assert!(app.prompt_in_transit.is_some());
    }

    #[tokio::test]
    async fn refusal_before_binding_keeps_the_exact_target_and_latest_typing() {
        let mut destination = attached();
        let id = destination.session.as_ref().unwrap().id;
        let launch = Launch::from(LaunchMode::Resume {
            session: Some(id),
            initial_prompt: None,
        });
        let mut app = App {
            opening_resume: opening_resume(&launch, None),
            ..Default::default()
        };
        let mut pending = Pending::default();
        let options = local_update();
        pending.observe(&options, &app);
        assert!(pending.task.is_none());
        pending.check(options.updated_client.as_ref(), &mut app);
        assert!(pending.task.is_some());
        app.editor.insert("🌙 draft").unwrap();
        assert!(pending.resolved().await.is_some());
        let drafts = app.handoff(&mut None).unwrap();
        assert!(matches!(drafts.launch(),
            LaunchMode::Resume { session: Some(target), initial_prompt: None } if target == id));
        destination.restore_after_update(drafts);
        assert_eq!(destination.editor.text(), "🌙 draft");
        assert!(!destination.pending);
        app.update(Update::Picker(Vec::new()));
        assert_eq!(app.opening_resume, None);
        assert!(transfer(&app).session().is_none());
    }

    #[test]
    fn repeated_replacements_before_binding_preserve_queue_edits_and_early_typing() {
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        let borrow = QueuedDraftId {
            goal_id: GoalId::new(),
            input_id: NodeId::new(),
        };
        app.editor
            .set_draft("editing", Some(QueuedText::Borrowed(borrow)))
            .unwrap();
        let mut incoming = Some(transfer(&app));
        for typed in ["", "first", "second", ""] {
            let mut opening = App {
                opening_resume: Some(id),
                ..Default::default()
            };
            opening.editor.set_text(typed).unwrap();
            if !typed.is_empty() {
                opening.editor.select(4, 2);
            }
            let drafts = opening.handoff(&mut incoming).unwrap();
            assert!(incoming.is_none());
            assert_eq!(drafts.session(), Some(id));
            incoming = Some(serde_json::from_slice(&serde_json::to_vec(&drafts).unwrap()).unwrap());
        }
        app.editor = Editor::new();
        app.restore_after_update(incoming.unwrap());
        assert_eq!(app.editor.text(), "second");
        assert_eq!(app.editor.cursor(), 2);
        assert_eq!(app.editor.selection(), Some(2..4));
        app.editor.history_previous();
        assert_eq!(app.editor.text(), "first");
        app.editor.history_previous();
        assert_eq!(app.editor.text(), "editing");
        assert_eq!(app.editing_queued(), Some(borrow));
        assert!(!app.pending);
    }

    #[test]
    fn browsing_before_attach_never_discards_the_edit_behind_up() {
        for replace_again in [true, false] {
            let mut app = attached();
            let id = app.session.as_ref().unwrap().id;
            let borrow = QueuedDraftId {
                goal_id: GoalId::new(),
                input_id: NodeId::new(),
            };
            app.editor
                .set_draft("/literal", Some(QueuedText::Borrowed(borrow)))
                .unwrap();
            let mut incoming = Some(transfer(&app));
            let mut opening = App {
                opening_resume: Some(id),
                ..Default::default()
            };
            opening.editor.record_history("/help");
            opening.editor.set_text("new typing").unwrap();
            opening.editor.select(3, 3);
            opening.editor.history_previous();
            assert_eq!(opening.editor.text(), "/help");
            if replace_again {
                incoming = opening.handoff(&mut incoming);
                app.editor = Editor::new();
            } else {
                app.editor = opening.editor;
            }
            app.restore_after_update(incoming.unwrap());
            assert_eq!(app.editor.text(), "new typing");
            assert_eq!(app.editor.cursor(), 3);
            app.editor.history_previous();
            assert_eq!(app.editor.text(), "/literal");
            assert_eq!(app.editing_queued(), Some(borrow));
        }
    }

    #[test]
    fn repeated_replacements_reserve_room_for_the_original_edit() {
        use crate::editor::{MAX_HISTORY_ENTRIES, MAX_INPUT_BYTES};
        let mut app = attached();
        app.editor.set_text("original").unwrap();
        let mut drafts = transfer(&app);
        for i in 0..MAX_HISTORY_ENTRIES + 4 {
            drafts.opening_input.push((i.to_string(), 0, 0));
        }
        drafts.bound_opening_input(true);
        assert_eq!(drafts.opening_input.len(), MAX_HISTORY_ENTRIES);
        assert_eq!(drafts.opening_input[0].0, "4");
        drafts.rejected = Some(("r".repeat(MAX_INPUT_BYTES), None));
        drafts
            .opening_input
            .push(("x".repeat(MAX_INPUT_BYTES), 0, 0));
        drafts.opening_input.push(("latest".into(), 0, 0));
        drafts.bound_opening_input(true);
        assert_eq!(drafts.opening_input, [("latest".into(), 0, 0)]);
    }

    #[test]
    fn an_unbound_client_cannot_replay_prompts_or_skip_launch_restrictions() {
        let id = SessionId::new();
        let mut launch = Launch::from(LaunchMode::Resume {
            session: Some(id),
            initial_prompt: None,
        });
        assert_eq!(opening_resume(&launch, Some(SessionId::new())), None);
        for approve in [true, false] {
            launch.setup.approve = Some(approve);
            assert_eq!(opening_resume(&launch, None), None);
        }
        assert_eq!(opening_resume(&launch, Some(id)), Some(id));
        launch.setup = PreparedSetup::default();
        launch.mode = LaunchMode::Resume {
            session: Some(id),
            initial_prompt: Some(quip_runtime::prompt::UserPrompt::new(
                "do something".into(),
                Vec::new(),
            )),
        };
        assert_eq!(opening_resume(&launch, None), None);
        assert_eq!(opening_resume(&launch, Some(id)), None);
        let mut incoming = Some(transfer(&attached()));
        let app = App {
            opening_resume: Some(id),
            ..Default::default()
        };
        assert!(app.handoff(&mut incoming).is_none());
        assert!(incoming.is_some());
        let private = App {
            ephemeral: true,
            ..app
        };
        assert!(!private.can_reopen());
    }

    #[tokio::test]
    async fn an_explicit_update_during_a_turn_stays_local_and_preserves_the_receipt() {
        use crate::app::tests::drawn_screen;
        let mut app = attached();
        let (actions, mut received) = mpsc::channel(1);
        let (tx, rx) = tokio::sync::watch::channel("Checking both installations".to_owned());
        app.manual_update = Some(Arc::new(move || rx.clone()));
        app.run = Some(running(&app));
        app.pending = true;
        for _ in 0..2 {
            app.editor.set_text("/update").unwrap();
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
            assert!(app.editor.text().is_empty());
            assert!(app.pending && app.is_working());
            assert!(received.try_recv().is_err());
        }
        let screen = drawn_screen(&mut app, 110, 40);
        assert!(screen.contains("Checking both installations"), "{screen}");
        assert!(screen.contains("already running"), "{screen}");
        app.editor.set_text("keep this draft").unwrap();
        tx.send("Local up to date · Remote updated.".into())
            .unwrap();
        app.checking_update
            .as_mut()
            .unwrap()
            .changed()
            .await
            .unwrap();
        app.show_update_check();
        assert!(drawn_screen(&mut app, 110, 40).contains("Remote updated"));
        assert_eq!(app.editor.text(), "keep this draft");
        assert!(app.pending && app.is_working());
    }

    #[test]
    fn update_is_reserved_and_only_a_bare_command_starts_the_check() {
        let mut app = attached();
        let (actions, mut received) = mpsc::channel(1);
        assert_eq!(crate::prompt_template_name("/update"), None);
        app.editor.set_text("/update").unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
        assert!(crate::app::tests::drawn_screen(&mut app, 110, 40).contains("online Quip"));
        app.manual_update = Some(Arc::new(|| panic!("unexpected update")));
        app.editor.set_text("/update --force").unwrap();
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
        assert!(crate::app::tests::drawn_screen(&mut app, 110, 40).contains("Usage: /update"));
        assert!(received.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_verified_client_waits_for_an_outstanding_remote_update_receipt() {
        let mut app = attached();
        app.paths = Some(ssh_paths());
        let mut pending = Pending::default();
        pending.observe(&ssh_update(), &app);
        let (tx, rx) = tokio::sync::watch::channel("Checking".into());
        app.checking_update = Some(rx);
        assert!(pending.resolved().await.is_some());
        assert!(!pending.may_reopen(&app));
        drop(tx);
        assert!(
            app.checking_update
                .as_mut()
                .unwrap()
                .changed()
                .await
                .is_err()
        );
        app.checking_update = None;
        assert!(pending.may_reopen(&app));
    }

    #[tokio::test]
    async fn a_compatible_upgrade_waits_for_an_idle_editor_before_and_after_verification() {
        let mut app = attached();
        let mut pending = Pending::default();
        let options = local_update();
        app.run = Some(crate::app::tests::running(&app));
        pending.observe(&options, &app);
        assert!(pending.task.is_none());
        app.run = None;
        pending.observe(&options, &app);
        app.pending = true;
        assert!(pending.resolved().await.is_some());
        assert!(!pending.may_reopen(&app));
        assert!(pending.retry_at().is_none());
        app.pending = false;
        pending.observe(&options, &app);
        app.editor.insert("unsent").unwrap();
        assert!(pending.resolved().await.is_some());
        assert!(pending.may_reopen(&app));
        assert_eq!(
            transfer(&app).text[&app.session.as_ref().unwrap().id],
            "unsent"
        );
        app.restoring_inputs = true;
        assert!(!pending.may_reopen(&app));
    }

    #[tokio::test]
    async fn compatible_updates_wait_for_typing_and_keep_a_working_ssh_session() {
        let mut app = attached();
        let mut pending = Pending::default();
        let options = local_update();
        pending.observe(&options, &app);
        pending.input();
        assert!(pending.resolved().await.is_some());
        assert!(!pending.may_reopen(&app));
        pending.observe(&options, &app);
        assert!(pending.task.is_none());
        pending.last_input = Some(Instant::now() - Duration::from_secs(2));
        assert!(pending.may_reopen(&app));

        app.paths = Some(ssh_paths());
        pending.observe(&options, &app);
        assert!(pending.task.is_none());
        assert!(!pending.may_reopen(&app));
        pending.input();
        pending.check(options.updated_client.as_ref(), &mut app);
        assert!(pending.resolved().await.is_some());
        assert!(pending.may_reopen(&app));
    }

    #[tokio::test]
    async fn an_idle_ssh_refresh_keeps_the_saved_chat_and_draft_without_submitting() {
        let mut app = attached();
        let mut pending = Pending::default();
        let options = ssh_update();
        pending.observe(&options, &app);
        assert_eq!(
            pending.resolved().await.unwrap(),
            Path::new("/verified/quip")
        );

        app.paths = Some(ssh_paths());
        let id = app.session.as_ref().unwrap().id;
        let file = Attachment::text("[note]".into(), "keep".into());
        app.attachments.restore(id, vec![file.clone()]);
        app.editor
            .set_draft("!draft [note]", Some(QueuedText::Literal))
            .unwrap();
        app.editor.select(1, 6);
        pending.observe(&options, &app);
        assert!(pending.task.is_some());
        assert_eq!(
            pending.resolved().await.unwrap(),
            Path::new("/compatible/quip")
        );
        assert!(pending.may_reopen(&app));
        assert!(!pending.required());
        let drafts = transfer(&app);
        assert!(matches!(
            drafts.launch(),
            LaunchMode::Resume { session: Some(target), initial_prompt: None } if target == id
        ));
        app.editor = Editor::new();
        app.attachments.forget(id);
        app.restore_after_update(drafts);
        assert_eq!(app.editor.text(), "!draft [note]");
        assert_eq!(app.editor.selected_text(), Some("draft"));
        assert_eq!(app.editor.queued, Some(QueuedText::Literal));
        assert!(app.attachments.selected(id, app.editor.text()) == vec![file]);
        assert!(!app.pending && app.prompt_in_transit.is_none());
    }

    #[tokio::test]
    async fn ssh_refresh_rechecks_the_binding_and_activity_after_verification() {
        let options = ssh_update();
        let busy: &[fn(&mut App)] = &[
            |app| app.run = Some(running(app)),
            |app| app.switching = true,
            |app| app.pending = true,
            |app| app.attachments.reading = true,
            |app| app.restoring_inputs = true,
            |app| app.rename_dialog = Some(Editor::new()),
            |app| app.migration.pending = Some(app.session.as_ref().unwrap().id),
            |app| app.prompt_in_transit = Some((app.session.as_ref().unwrap().id, "unsent".into())),
            |app| app.ephemeral = true,
            |app| app.anonymous_opened(SessionId::new()),
            |app| app.session.as_mut().unwrap().archived = true,
            |app| app.screen = Screen::Picker,
            |app| {
                app.connection = Some(network::ConnectionView {
                    transition: quip_runtime::daemon_state::DaemonTransition::Restarting,
                    since_ms: 1,
                    draining: false,
                    verification: Default::default(),
                });
            },
        ];
        for change in busy {
            let mut app = attached();
            app.paths = Some(ssh_paths());
            let mut pending = Pending::default();
            pending.observe(&options, &app);
            assert!(pending.task.is_some());
            change(&mut app);
            assert!(pending.resolved().await.is_some());
            assert!(!pending.may_reopen(&app));
            pending.observe(&options, &app);
            assert!(pending.task.is_none());
        }
        let mut preview = fresh::tests::blank();
        preview.paths = Some(ssh_paths());
        assert!(preview.refresh_target().is_none());
        let mut app = attached();
        app.paths = Some(ssh_paths());
        let mut pending = Pending::default();
        pending.observe(&options, &app);
        let other = BranchId::new();
        app.session.as_mut().unwrap().active_branch = other;
        app.branch.as_mut().unwrap().id = other;
        assert!(pending.resolved().await.is_some());
        assert!(!pending.may_reopen(&app));
        pending.observe(&options, &app);
        pending.input();
        assert!(pending.resolved().await.is_some());
        assert!(!pending.may_reopen(&app));
    }

    #[tokio::test]
    async fn a_reconnect_or_refusal_discards_the_previous_ssh_proof() {
        let mut app = attached();
        app.paths = Some(ssh_paths());
        let options = ssh_update();
        let mut pending = Pending::default();
        pending.observe(&options, &app);
        assert!(pending.task.is_some());
        pending.cancel_remote();
        assert!(pending.task.is_none());
        assert!(!pending.may_reopen(&app));
        pending.observe(&options, &app);
        assert!(pending.task.is_some());
        app.update(Update::Upgrade { draft: None });
        pending.check(options.updated_client.as_ref(), &mut app);
        pending.cancel_remote();
        assert!(pending.required());
        assert_eq!(
            pending.resolved().await.unwrap(),
            Path::new("/verified/quip")
        );
        assert!(pending.may_reopen(&app));
    }

    #[tokio::test]
    async fn a_protocol_refusal_overtakes_an_optional_generation_check() {
        let mut app = attached();
        let mut pending = Pending::default();
        let options = crate::ClientOptions {
            updated_client: Some(Arc::new(|| None)),
            ..Default::default()
        };
        pending.observe(&options, &app);
        assert!(pending.task.is_some());
        assert!(!pending.required());
        pending.check(options.updated_client.as_ref(), &mut app);
        assert!(pending.required());
        assert!(pending.resolved().await.is_none());
        assert!(pending.retry_at().is_some());
        pending.cancel();
        assert!(pending.retry_at().is_none());
    }

    #[tokio::test]
    async fn replacement_is_checked_once_and_uses_the_latest_keystrokes() {
        let mut app = attached();
        let mut pending = Pending::default();
        let options = local_update();
        pending.check(options.updated_client.as_ref(), &mut app);
        app.editor.insert("after refusal").unwrap();
        pending.check(options.updated_client.as_ref(), &mut app);
        assert_eq!(
            pending.resolved().await.unwrap(),
            PathBuf::from("/verified/quip")
        );
        assert_eq!(
            transfer(&app).text[&app.session.as_ref().unwrap().id],
            "after refusal"
        );
        pending.check(options.updated_client.as_ref(), &mut app);
        assert!(pending.task.is_none());
    }
}
