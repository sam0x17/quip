//! Pi 1.8.0's `/reload` (`interactive-mode.js` `handleReloadCommand`): the refusals while a
//! response streams or compaction runs, then the daemon's half and the terminal's own files
//! read together, and their effects in Pi's order once both are in. The daemon's half runs on
//! the network worker; the terminal's keybinding file, settings and theme files are read off
//! the UI thread. Nothing changes until both arrive, and a failed daemon half changes nothing
//! at all, as in Pi.
//!
//! This is the pipeline mcp MR10 specifies (`ClientLoad`, Pi's refusals, one status line),
//! built here with the keymap and theme parts themes-keybindings TK7 adds. Pi's reload box,
//! its warnings after a reload and the model and MCP refreshes come with mcp MR10.
//! See ../PI-LICENSE for the upstream MIT notice.

use super::{App, Screen};
use crate::{
    Presentation,
    keymap::Platform,
    network::Action,
    presentation::{self, Keybindings},
    settings::Source,
    theme::registry::Registry,
};
use quip_runtime::RuntimePaths;
use quip_types::{Appearance, ResourceInventory, SessionId, TurnPhase};
use std::{path::PathBuf, sync::Arc};
use tokio::sync::{
    mpsc,
    oneshot::{self, error::TryRecvError},
};

#[cfg(test)]
mod tests;

/// Pi's text while a reload runs. Pi shows it in a box in the editor's place, which mcp MR10
/// adds; until then it is the status line.
const RELOADING: &str =
    "Reloading keybindings, extensions, skills, prompts, themes, and context files...";
/// Pi's status after a reload.
const RELOADED: &str =
    "Reloaded keybindings, extensions, skills, prompts, themes, and context files";
/// The status after a reload with no chat open, which reads only the terminal's own files. Pi
/// always has a session, so this one is Quip's.
const RELOADED_CLIENT: &str = "Reloaded keybindings and themes";
const WAIT_FOR_RESPONSE: &str = "Wait for the current response to finish before reloading.";
const WAIT_FOR_COMPACTION: &str = "Wait for compaction to finish before reloading.";

/// What the terminal reads itself on `/reload`, off the UI thread: Pi's
/// `keybindings.reload()`, its settings and its resource loader's themes.
pub(crate) struct ClientLoad {
    /// The saved appearance with its theme setting, or `None` when the settings could not be
    /// read, which keeps the current ones.
    pub(crate) appearance: Option<Appearance>,
    /// The keybinding file read again.
    pub(crate) keybindings: Keybindings,
    /// The theme files loaded again, in Pi's precedence order.
    pub(crate) themes: Registry,
    /// The saved `theme_paths` those theme files were loaded from.
    pub(crate) theme_paths: Vec<PathBuf>,
}

/// Reads the terminal's own files for `/reload`. Settings that cannot be read load the themes
/// of `kept_theme_paths`, the saved `theme_paths` in use, as Pi keeps its last settings. It
/// blocks, so call it off the UI thread.
pub(crate) fn load_client(
    paths: &RuntimePaths,
    source: Option<&dyn Source>,
    options: &Presentation,
    platform: Platform,
    kept_theme_paths: &[PathBuf],
) -> ClientLoad {
    ClientLoad::from(presentation::load(
        paths,
        source,
        options,
        platform,
        kept_theme_paths,
    ))
}

impl From<presentation::Loaded> for ClientLoad {
    fn from(loaded: presentation::Loaded) -> Self {
        Self {
            appearance: loaded.snapshot.map(|snapshot| snapshot.draft.appearance),
            keybindings: loaded.keybindings,
            themes: loaded.themes,
            theme_paths: loaded.theme_paths,
        }
    }
}

/// A `/reload` waiting for its halves.
pub(super) struct Reload {
    /// The chat whose resources the daemon reloads, or `None` when no chat is open and only
    /// the terminal's own files are read.
    session_id: Option<SessionId>,
    /// The daemon's answer, once it arrived.
    daemon: Option<Result<ResourceInventory, String>>,
    client: Client,
    /// The settings panel's message when its "Apply saved settings / reload resources" started
    /// this reload. It shows once the reload has cleared the earlier notices.
    notice: Option<String>,
}

/// The terminal's half.
enum Client {
    Reading(oneshot::Receiver<ClientLoad>),
    /// Read, or `None` when the terminal has no files to read, as in tests without paths.
    Read(Option<Box<ClientLoad>>),
}

impl App {
    /// `/reload`: Pi's refusals, then the daemon reloads the chat's resources while the
    /// terminal reads its own files. Without a chat, only the terminal's files are read.
    /// Returns false when the request could not be sent, which keeps the draft.
    pub(super) fn start_reload(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        if let Some(warning) = self.reload_refusal() {
            self.status.clear();
            self.transcript.add_warning(warning.into());
            self.scroll.scroll_to_end();
            return true;
        }
        if self.reload.is_some() {
            return true;
        }
        let session_id = self.session.as_ref().map(|session| session.id);
        if let Some(session_id) = session_id
            && !self.send(actions, Action::ReloadResources(session_id))
        {
            return false;
        }
        self.status = RELOADING.into();
        let client = match self.paths.clone() {
            Some(paths) => Client::Reading(read_client(
                paths,
                self.settings_source.clone(),
                self.presentation.clone(),
                self.keymap.platform(),
                self.theme_paths.clone(),
            )),
            None => Client::Read(None),
        };
        self.reload = Some(Reload {
            session_id,
            daemon: None,
            client,
            notice: None,
        });
        true
    }

    /// The settings panel's "Apply saved settings / reload resources" applied the saved
    /// settings: run `/reload`'s path, with the panel's `message` shown where the reload
    /// leaves it, or at once when no reload starts.
    pub(super) fn reload_after_apply(&mut self, actions: &mpsc::Sender<Action>, message: String) {
        if self.reload_refusal().is_some() {
            // The refusal answers the reload that follows the panel's message.
            self.notice(message);
            self.start_reload(actions);
            return;
        }
        if self.reload.is_none() && !self.start_reload(actions) {
            self.notice(message);
            return;
        }
        if let Some(reload) = &mut self.reload {
            reload.notice = Some(message);
        }
    }

    /// `/reload` while a command's receipt is pending. Pi's refusals need no receipt, so they
    /// answer at once and clear the editor; any other `/reload` waits for the receipt with the
    /// draft kept, as other input does, which `None` says.
    pub(super) fn reload_while_pending(&mut self, actions: &mpsc::Sender<Action>) -> Option<bool> {
        (self.editor.text().trim() == "/reload" && self.reload_refusal().is_some())
            .then(|| self.command("/reload", actions))
    }

    /// Pi's refusal while compaction runs, manual or automatic, or a branch summary, which
    /// Pi's `isCompacting` includes, or while a response streams.
    fn reload_refusal(&self) -> Option<&'static str> {
        let compacting = self.is_working()
            && self
                .preview
                .as_ref()
                .is_some_and(|preview| preview.phase == TurnPhase::Compacting);
        if self.compaction.is_some() || self.branch_summary_working() || compacting {
            Some(WAIT_FOR_COMPACTION)
        } else if self.is_working() {
            Some(WAIT_FOR_RESPONSE)
        } else {
            None
        }
    }

    /// The daemon's answer for the reload of `session_id`. An answer for a reload that ended,
    /// such as one for a chat left meanwhile, is dropped.
    pub(super) fn reload_answered(
        &mut self,
        session_id: SessionId,
        result: Result<ResourceInventory, String>,
    ) {
        if let Some(reload) = self
            .reload
            .as_mut()
            .filter(|reload| reload.session_id == Some(session_id))
        {
            reload.daemon.get_or_insert(result);
        }
    }

    /// Whether a reload waits for its halves, which the UI tick polls.
    pub(super) fn reloading(&self) -> bool {
        self.reload.is_some()
    }

    /// Whether the reload stands in the editor's place, where Pi's box takes every key and
    /// pasted text until the reload ends, so nothing reaches the draft or is sent meanwhile.
    /// The status line stands in for the box until mcp MR10 draws it. The picker, the dialogs,
    /// the model and settings panels and the tree draw before it and keep their keys.
    pub(super) fn reload_shown(&self) -> bool {
        self.reload.is_some()
            && self.screen != Screen::Picker
            && self.delete_dialog.is_none()
            && self.rename_dialog.is_none()
            && self.import_prompt.is_none()
            && self.models.modal.is_none()
            && self.settings.is_none()
            && (self.tree.is_none() || self.branch_summary_working())
    }

    /// Finishes the reload once both halves arrived. A reload whose chat is no longer the
    /// attached one ends without a message, as Pi's ends with its session, and so does one
    /// started without a chat once a chat opened, whose notices and listing it must not touch.
    /// Returns whether the screen changed.
    pub(super) fn poll_reload(&mut self) -> bool {
        let attached = self.session.as_ref().map(|session| session.id);
        let Some(reload) = self.reload.as_mut() else {
            return false;
        };
        if reload.session_id != attached {
            self.reload = None;
            if self.status == RELOADING {
                self.status.clear();
            }
            return true;
        }
        if let Client::Reading(receiver) = &mut reload.client {
            reload.client = Client::Read(match receiver.try_recv() {
                Ok(load) => Some(Box::new(load)),
                Err(TryRecvError::Empty) => return false,
                // The read stopped; nothing of the terminal's changes.
                Err(TryRecvError::Closed) => None,
            });
        }
        if reload.session_id.is_some() && reload.daemon.is_none() {
            return false;
        }
        let reload = self.reload.take().expect("a reload with both halves");
        self.finish_reload(reload);
        true
    }

    /// Pi's effects after `session.reload()`, in its order.
    fn finish_reload(&mut self, reload: Reload) {
        if self.status == RELOADING {
            self.status.clear();
        }
        let Client::Read(client) = reload.client else {
            unreachable!("the terminal's half was read");
        };
        let inventory = match reload.daemon {
            Some(Err(message)) => {
                if let Some(notice) = reload.notice {
                    self.notice(notice);
                }
                self.transcript
                    .add_error(format!("Error: Reload failed: {message}"));
                self.scroll.scroll_to_end();
                return;
            }
            Some(Ok(inventory)) => Some(inventory),
            None => None,
        };
        // Pi rebuilds the chat from its session, which drops earlier status, warning and error
        // lines, and reads `hideThinkingBlock` again; the Ctrl+O state stays. Pi's Ctrl+T saves
        // its choice, so Pi reads that choice back; this terminal's Ctrl+T does not save, so
        // its choice stays unless the saved one changed since it was last applied.
        self.transcript.clear_notices();
        if let Some(notice) = reload.notice {
            self.notice(notice);
        }
        if let Some(client) = client {
            if let Some(appearance) = &client.appearance
                && self.saved_hide_thinking != Some(appearance.hide_thinking)
            {
                self.saved_hide_thinking = Some(appearance.hide_thinking);
                self.thinking = !appearance.hide_thinking;
                self.transcript.set_visibility(self.thinking, self.tools);
            }
            // Pi's `keybindings.reload()`. A file that cannot be read keeps the keymap in use.
            self.apply_keybindings(client.keybindings);
            // Pi's `setRegisteredThemes` and `applyFromSettings`: the theme files and the saved
            // setting read again, `--use-theme` kept, and the terminal asked for its colors
            // again, keeping those it reported before.
            let setting = client.appearance.map(|appearance| appearance.theme);
            self.theme_paths = client.theme_paths;
            let notice = self.theme.reload(client.themes, setting);
            self.theme_applied(notice);
            self.query_colors = true;
        }
        if let Some(inventory) = inventory {
            let menu_open = self.input.menu.open();
            self.input.menu.set_templates(&inventory.templates);
            if menu_open {
                self.refresh_completion();
            }
            self.resources = inventory;
        }
        let status = if reload.session_id.is_some() {
            RELOADED
        } else {
            RELOADED_CLIENT
        };
        self.transcript.add_notice(status.into(), true);
        self.scroll.scroll_to_end();
    }
}

/// Reads the terminal's files on a blocking worker.
fn read_client(
    paths: RuntimePaths,
    source: Option<Arc<dyn Source>>,
    options: Presentation,
    platform: Platform,
    kept_theme_paths: Vec<PathBuf>,
) -> oneshot::Receiver<ClientLoad> {
    let (sender, receiver) = oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let _ = sender.send(load_client(
            &paths,
            source.as_deref(),
            &options,
            platform,
            &kept_theme_paths,
        ));
    });
    receiver
}
