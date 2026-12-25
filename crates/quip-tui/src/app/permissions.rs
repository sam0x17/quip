//! `/permissions`: a Quip command that sets the agent permissions in the
//! global settings at once. With no argument it opens a selector laid out as
//! the upstream 1.8.0 thinking selector (`/thinking`), whose rows it follows.
//! See ../../UPSTREAM-LICENSE for the upstream MIT notice.
//!
//! Upstream has no permission UI, so nothing here appears unless the user asks
//! for it or the permissions are restricted.

use super::{App, input::dialog_key};
use crate::keymap::{Action::*, Keymap, order};
use crate::{
    editor::Editor,
    network::Action,
    palette::role,
    settings::{PermissionsProblem, PermissionsSaved},
    transcript::safe_text,
};
use crossterm::event::KeyEvent;
#[cfg(test)]
use crossterm::event::{KeyCode, KeyModifiers};
use quip_runtime::RuntimePaths;
use quip_types::{
    AgentFileAccess, AgentPermissions, Run, RunState, SessionId, fuzzy::fuzzy_filter,
};
use ratatui::text::{Line, Span};
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::{mpsc, oneshot, oneshot::error::TryRecvError};

const VISIBLE_ITEMS: usize = 10;
const TITLE: &str = "Agent Permissions";
const CONTEXT: &str = "Changes apply at the next tool call, including in running chats";

#[derive(Default)]
pub(super) struct Permissions {
    pub(super) selector: Option<Selector>,
    pending: Option<PendingSave>,
    /// The saved permissions the chat's extension commands were listed
    /// under. Extensions need full permissions, so a change lists them again.
    listed_under: Option<AgentPermissions>,
    /// Whether to compare the saved permissions with `listed_under` at the
    /// next poll, after a run stops or `/settings` saves: another terminal
    /// or `quip settings permissions` may have changed them.
    check: bool,
    /// The settings file's stamp when the saved permissions were last read,
    /// which every save and hand edit changes.
    stamp: Option<Stamp>,
    /// The chat whose extension commands are being listed again after the
    /// permissions changed, until the list arrives.
    relisting: Option<SessionId>,
    /// The warning that opening the chat added to the transcript, which a
    /// change to full permissions removes.
    warning: Option<String>,
}

struct PendingSave {
    name: &'static str,
    /// The latest preset the writer has yet to start. Only taking a preset
    /// or reporting completion holds this lock, never the settings write.
    next: Arc<Mutex<Option<AgentPermissions>>>,
    result: oneshot::Receiver<Result<PermissionsSaved, String>>,
}

impl PendingSave {
    fn replace(&mut self, name: &'static str, permissions: AgentPermissions) -> bool {
        let mut next = self.next.lock().unwrap_or_else(PoisonError::into_inner);
        // The writer sends its final result under this same lock. Even if
        // the draw tick hasn't collected it yet, a new request then needs
        // its own writer.
        if !matches!(self.result.try_recv(), Err(TryRecvError::Empty)) {
            return false;
        }
        *next = Some(permissions);
        self.name = name;
        true
    }
}

/// The settings file's device, inode, size and timestamps, as the daemon's
/// watch of goal work waiting for a permission reads them; `None` while the
/// file is absent.
type Stamp = Option<(u64, u64, u64, i64, i64, i64, i64)>;

fn stamp(paths: &RuntimePaths) -> Stamp {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(paths.config.join("settings.toml")).ok()?;
    Some((
        metadata.dev(),
        metadata.ino(),
        metadata.size(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec(),
    ))
}

pub(super) struct Selector {
    search: Editor,
    selected: usize,
    /// The saved permissions, or `None` while they cannot be read whole.
    saved: Option<AgentPermissions>,
}

struct Item {
    /// `None` for the row that describes saved permissions no preset has.
    value: Option<(&'static str, AgentPermissions)>,
    label: String,
    description: String,
    marked: bool,
    search: String,
}

enum Effect {
    Stay,
    Close,
    Set(&'static str, AgentPermissions),
}

impl Selector {
    pub(super) fn input_editor(&self) -> &Editor {
        &self.search
    }

    fn new(saved: Option<AgentPermissions>) -> Self {
        let mut selector = Self {
            search: Editor::new(),
            selected: 0,
            saved,
        };
        selector.selected = selector
            .items()
            .iter()
            .position(|item| item.marked)
            .unwrap_or(0);
        selector
    }

    /// A first row describes saved permissions that match no preset; the
    /// saved value has the check mark. The search keeps the rows it matches,
    /// best first, ranked by the slash menu's fuzzy matcher.
    fn items(&self) -> Vec<Item> {
        let custom = self.saved.filter(|saved| saved.preset_name().is_none());
        let items: Vec<_> = custom
            .map(|saved| Item {
                value: None,
                label: "custom".into(),
                description: describe(saved),
                marked: true,
                search: String::new(),
            })
            .into_iter()
            .chain(
                AgentPermissions::PRESETS
                    .iter()
                    .map(|&(name, permissions)| {
                        let mut description = describe(permissions);
                        if permissions == AgentPermissions::FULL {
                            description.push_str(" · default");
                        }
                        Item {
                            value: Some((name, permissions)),
                            label: name.into(),
                            description,
                            marked: self.saved == Some(permissions),
                            search: String::new(),
                        }
                    }),
            )
            .map(|mut item| {
                item.search = format!("{} {}", item.label, item.description).to_lowercase();
                item
            })
            .collect();
        fuzzy_filter(items, self.search.text(), |item| item.search.clone())
    }

    fn key(&mut self, key: KeyEvent, keymap: &crate::keymap::Keymap) -> Effect {
        let items = self.items();
        let count = items.len();
        let selected = self.selected.min(count.saturating_sub(1));
        match keymap.first_match(order::SELECT, &key) {
            Some(TuiSelectCancel) => return Effect::Close,
            Some(direction @ (TuiSelectUp | TuiSelectDown)) if count > 0 => {
                self.selected = if direction == TuiSelectUp {
                    (selected + count - 1) % count
                } else {
                    (selected + 1) % count
                };
            }
            Some(TuiSelectPageUp) if count > 0 => self.selected = 0,
            Some(TuiSelectPageDown) if count > 0 => self.selected = count - 1,
            // The custom row keeps the saved permissions as they are.
            Some(TuiSelectConfirm) => {
                return match items.into_iter().nth(selected) {
                    Some(Item {
                        value: Some((name, permissions)),
                        ..
                    }) => Effect::Set(name, permissions),
                    Some(_) => Effect::Close,
                    None => Effect::Stay,
                };
            }
            _ => self.edit_search(key, keymap),
        }
        Effect::Stay
    }

    fn edit_search(&mut self, key: KeyEvent, keymap: &crate::keymap::Keymap) {
        let previous = self.search.text().to_owned();
        dialog_key(&mut self.search, key, keymap, true);
        if self.search.text() != previous {
            self.selected = 0;
        }
    }

    /// The thinking selector's rows: a blank row, the title and context
    /// indented one column, the search input, a blank row, the list, a blank
    /// row and the hint.
    fn rows(&self, width: u16, height: u16, keys: &Keymap) -> (Vec<Line<'static>>, (u16, u16)) {
        let muted = role("muted");
        let accent = role("accent");
        let view = self.search.display(width.saturating_sub(3).max(1), 1);
        let mut rows = vec![
            Line::raw(""),
            Line::styled(format!(" {TITLE}"), accent),
            Line::styled(format!(" {CONTEXT}"), muted),
            Line::raw(format!(
                "> {}",
                view.lines.first().map(String::as_str).unwrap_or_default()
            )),
            Line::raw(""),
        ];
        let cursor = (view.cursor.0.saturating_add(2), 3);
        let items = self.items();
        let limit = usize::from(height.saturating_sub(10)).clamp(1, VISIBLE_ITEMS);
        let total = items.len();
        let selected = self.selected.min(total.saturating_sub(1));
        let start = selected
            .saturating_sub(limit / 2)
            .min(total.saturating_sub(limit));
        for (index, item) in items.iter().enumerate().skip(start).take(limit) {
            let current = index == selected;
            rows.push(Line::from(vec![
                if current {
                    Span::styled("→ ", accent)
                } else {
                    Span::raw("  ")
                },
                Span::styled(if item.marked { "✓ " } else { "  " }, accent),
                Span::styled(
                    safe_text(&item.label),
                    if current { accent } else { role("text") },
                ),
                Span::styled(format!("  {}", item.description), muted),
            ]));
        }
        if total == 0 {
            rows.push(Line::styled("  No matches", muted));
        } else if total > limit {
            rows.push(Line::styled(format!("  ({}/{total})", selected + 1), muted));
        }
        rows.push(Line::raw(""));
        rows.push(Line::styled(
            super::dialog::compact_selector_hint(keys, "", "select"),
            muted,
        ));
        (rows, cursor)
    }
}

/// What `permissions` allow and leave out, as a preset row says it:
/// `Files, browser and sub-agents; no shell, MCP or extensions`. MCP and
/// extension tools need full permissions.
fn describe(permissions: AgentPermissions) -> String {
    if permissions == AgentPermissions::FULL {
        return "Everything: files, shell, browser, sub-agents, MCP, extensions".into();
    }
    let mut allowed = Vec::new();
    let mut off = Vec::new();
    match permissions.files {
        AgentFileAccess::ReadWrite => allowed.push("files"),
        AgentFileAccess::Read => {
            allowed.push("read files");
            off.push("writes");
        }
        AgentFileAccess::None => off.push("files"),
    }
    for (on, name) in [
        (permissions.shell, "shell"),
        (permissions.browser, "browser"),
        (permissions.spawn, "sub-agents"),
    ] {
        if on {
            allowed.push(name);
        } else {
            off.push(name);
        }
    }
    off.extend(["MCP", "extensions"]);
    let text = if allowed.is_empty() {
        format!("no {}", list(&off, "or"))
    } else {
        format!("{}; no {}", list(&allowed, "and"), list(&off, "or"))
    };
    let mut characters = text.chars();
    characters
        .next()
        .map(|first| first.to_uppercase().chain(characters).collect())
        .unwrap_or_default()
}

/// `a, b and c`.
fn list(items: &[&str], conjunction: &str) -> String {
    match items {
        [] => String::new(),
        [only] => (*only).to_owned(),
        [rest @ .., last] => format!("{} {conjunction} {last}", rest.join(", ")),
    }
}

impl App {
    /// `/permissions` opens the selector; `/permissions <preset>` sets the
    /// preset without it.
    pub(super) fn permissions_command(&mut self, argument: &str) {
        let (Some(paths), Some(source)) = (self.paths.as_ref(), self.settings_source.as_deref())
        else {
            self.status = "Global settings are unavailable.".into();
            return;
        };
        if argument.is_empty() {
            self.input.menu.close();
            self.permissions.selector = Some(Selector::new(source.agent_permissions(paths)));
            self.status.clear();
            return;
        }
        match AgentPermissions::PRESETS
            .iter()
            .find(|(name, _)| *name == argument)
        {
            Some(&(name, permissions)) => self.set_agent_permissions(name, permissions),
            None => {
                self.status = format!(
                    "Unknown permission preset \"{}\". Use full, no-shell or read-only.",
                    safe_text(argument)
                );
            }
        }
    }

    pub(super) fn permissions_key(&mut self, key: KeyEvent) {
        let Some(selector) = &mut self.permissions.selector else {
            return;
        };
        match selector.key(key, &self.keymap) {
            Effect::Stay => {}
            Effect::Close => {
                self.permissions.selector = None;
                self.status.clear();
            }
            Effect::Set(name, permissions) => {
                self.permissions.selector = None;
                self.set_agent_permissions(name, permissions);
            }
        }
    }

    pub(super) fn paste_permissions_search(&mut self, text: &str) {
        if let Some(selector) = &mut self.permissions.selector
            && !text.contains(['\r', '\n'])
            && selector.search.insert(text).is_ok()
        {
            selector.selected = 0;
        }
    }

    pub(super) fn permission_rows(
        &self,
        width: u16,
        height: u16,
    ) -> Option<(Vec<Line<'static>>, (u16, u16))> {
        Some(
            self.permissions
                .selector
                .as_ref()?
                .rows(width, height, &self.keymap),
        )
    }

    /// Writes the permissions on a blocking thread, since the write waits
    /// for the settings lock, which a service activation can hold for
    /// seconds. [`App::poll_permissions`] reports the outcome.
    fn set_agent_permissions(&mut self, name: &'static str, permissions: AgentPermissions) {
        let (Some(paths), Some(source)) = (self.paths.clone(), self.settings_source.clone()) else {
            self.status = "Global settings are unavailable.".into();
            return;
        };
        if let Some(pending) = &mut self.permissions.pending
            && pending.replace(name, permissions)
        {
            self.status = format!("Saving agent permissions... Requested {name}.");
            return;
        }
        let next = Arc::new(Mutex::new(Some(permissions)));
        let queued = Arc::clone(&next);
        let (sender, result) = oneshot::channel();
        tokio::task::spawn_blocking(move || {
            // Drain changes here, even if the terminal closes before its
            // next draw. A failed write must not discard a later revocation.
            let mut slot = queued.lock().unwrap_or_else(PoisonError::into_inner);
            while let Some(choice) = slot.take() {
                drop(slot);
                let saved = source.set_agent_permissions(&paths, choice);
                slot = queued.lock().unwrap_or_else(PoisonError::into_inner);
                if slot.is_none() {
                    let _ = sender.send(saved);
                    return;
                }
            }
        });
        self.permissions.pending = Some(PendingSave { name, next, result });
        self.status = "Saving agent permissions...".into();
    }

    pub(super) fn saving_permissions(&self) -> bool {
        self.permissions.pending.is_some()
    }

    pub(super) fn permissions_pending(&self) -> bool {
        self.saving_permissions() || self.permissions.check
    }

    /// Notes the permissions the worker lists a chat's extension commands
    /// under as it opens the chat. A root chat opened while they are
    /// restricted, or while settings.toml keeps them from applying as it
    /// says, gets one warning line; under full permissions nothing is shown,
    /// so the screen stays as upstream draws it.
    pub(super) fn permissions_attached(&mut self) {
        self.permissions.stamp = self.paths.as_ref().map(stamp);
        let saved = self.agent_permissions();
        self.permissions.listed_under = saved;
        self.permissions.check = false;
        self.permissions.relisting = None;
        self.permissions.warning = None;
        if self
            .session
            .as_ref()
            .is_none_or(|session| session.parent_id.is_some())
        {
            return;
        }
        let warning = match saved {
            Some(saved) if saved == AgentPermissions::FULL => None,
            Some(saved) => Some(format!(
                "Agent permissions are restricted ({}). Use /permissions to change them.",
                saved.summary()
            )),
            None => self.permissions_problem().map(|problem| match problem {
                PermissionsProblem::Unread(_) => {
                    format!("Agent permissions may be restricted. {}", problem.note())
                }
                PermissionsProblem::Held(_) => problem.note(),
            }),
        };
        if let Some(warning) = warning {
            self.transcript.add_warning(warning.clone());
            self.permissions.warning = Some(warning);
        }
    }

    fn permissions_problem(&self) -> Option<PermissionsProblem> {
        let (Some(paths), Some(source)) = (self.paths.as_ref(), self.settings_source.as_deref())
        else {
            return None;
        };
        source.agent_permissions_problem(paths)
    }

    /// Removes the warning opening the chat added once the permissions are
    /// full: it no longer holds. Returns whether there was one.
    fn permissions_now_full(&mut self) -> bool {
        let warning = self.permissions.warning.take();
        if let Some(warning) = &warning {
            self.transcript.remove_warning(warning);
        }
        warning.is_some()
    }

    /// Checks the saved permissions at the next poll when the settings file
    /// changed since they were last read, as when another terminal or `quip
    /// settings permissions` saved it. It costs one `stat`, so the terminal
    /// calls it every second while a chat is open and as the `/` menu opens.
    /// Returns whether a check is due.
    pub(super) fn watch_permissions(&mut self) -> bool {
        if self.session.is_none() || self.settings_source.is_none() {
            return false;
        }
        let Some(paths) = &self.paths else {
            return false;
        };
        if self.permissions.stamp != Some(stamp(paths)) {
            self.permissions.check = true;
        }
        self.permissions.check
    }

    /// Whether the chat's extension commands are being listed again after
    /// the permissions changed, reading the saved permissions first: a
    /// command not listed yet may be one of them.
    pub(super) fn relisting_extension_commands(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        self.check_saved_permissions(actions);
        let session = self.session.as_ref().map(|session| session.id);
        session.is_some() && (self.permissions.check || self.permissions.relisting == session)
    }

    /// The chat's commands arrived, listed under the permissions in force.
    pub(super) fn extension_commands_listed(&mut self) {
        self.permissions.relisting = None;
    }

    /// Checks the saved permissions at the next poll when `next` replaces a
    /// run that was running.
    pub(super) fn permissions_after_run(&mut self, next: Option<&Run>) {
        let running = |run: &Run| matches!(run.state, RunState::Running | RunState::Waiting);
        if let Some(previous) = self.run.as_ref().filter(|run| running(run))
            && next.is_none_or(|next| next.id != previous.id || !running(next))
        {
            self.permissions.check = true;
        }
    }

    pub(super) fn check_permissions(&mut self) {
        self.permissions.check = true;
    }

    /// Lists the chat's extension commands again when the saved permissions
    /// are no longer those they were listed under, so commands appear or go
    /// without `/reload`.
    fn relist_extension_commands(
        &mut self,
        actions: &mpsc::Sender<Action>,
        now: Option<AgentPermissions>,
    ) {
        self.permissions.check = false;
        if now != self.permissions.listed_under
            && let Some(session) = &self.session
        {
            match actions.try_send(Action::RefreshExtensionCommands(session.id)) {
                Ok(()) => {
                    self.permissions.listed_under = now;
                    self.permissions.relisting = Some(session.id);
                }
                Err(mpsc::error::TrySendError::Full(_)) => self.permissions.check = true,
                Err(mpsc::error::TrySendError::Closed(_)) => {}
            }
        }
    }

    /// Reads the saved permissions and lists the extension commands again
    /// when they changed. Returns whether the transcript changed.
    fn check_saved_permissions(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        self.permissions.stamp = self.paths.as_ref().map(stamp);
        let now = self.agent_permissions();
        self.relist_extension_commands(actions, now);
        now == Some(AgentPermissions::FULL) && self.permissions_now_full()
    }

    /// Reports a finished write in the status line, as upstream reports a
    /// thinking level: `Agent permissions: full`, followed by what keeps
    /// the file from applying as written, and what a narrowing or file
    /// writes without the shell mean. Returns whether anything changed on
    /// screen. A check or a write that changes the permissions lists the
    /// extension commands again.
    pub(super) fn poll_permissions(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        let checked = self.permissions.check && self.check_saved_permissions(actions);
        let Some(pending) = &mut self.permissions.pending else {
            return checked;
        };
        let result = match pending.result.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return checked,
            Err(TryRecvError::Closed) => {
                Err("Saving agent permissions stopped. Check them with /permissions.".into())
            }
        };
        let name = pending.name;
        self.permissions.pending = None;
        self.status = match result {
            Ok(saved) => {
                let permissions = AgentPermissions::preset(name);
                self.relist_extension_commands(actions, permissions);
                if permissions == Some(AgentPermissions::FULL) && saved.problem.is_none() {
                    self.permissions_now_full();
                }
                // The daemon holding, or a file it reads in part, comes
                // first: it decides whether the change applies as written.
                let mut notes: Vec<_> =
                    saved.problem.iter().map(PermissionsProblem::note).collect();
                notes.extend(
                    permissions
                        .filter(|_| saved.changed)
                        .map(|permissions| permissions.change_notes(saved.previous))
                        .filter(|note| !note.is_empty()),
                );
                if notes.is_empty() {
                    format!("Agent permissions: {name}")
                } else {
                    format!("Agent permissions: {name}. {}", notes.join(" "))
                }
            }
            Err(error) => {
                // An earlier preset may have landed before this one failed.
                self.check_saved_permissions(actions);
                safe_text(&error)
            }
        };
        true
    }
}

#[cfg(test)]
mod tests;
