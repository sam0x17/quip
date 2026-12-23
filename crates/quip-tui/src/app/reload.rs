//! `/reload`, after the reference agent 1.8.0's (`interactive-mode.js`
//! `handleReloadCommand`): the refusals while a response streams or compaction
//! runs, the box that takes the editor's place, and the effects in their
//! order once both halves are read. The daemon's half runs on the network
//! worker; the terminal's own files are read off the UI thread. Nothing
//! changes until both arrive, and a failed daemon half changes nothing at all.
//! The upstream MIT notice is the license file in this crate's `src`
//! directory.

use super::{
    App, Screen,
    listing::{ClientDiagnostic, ClientResources, ClientSection, ClientSource},
};
use crate::{
    Presentation,
    keymap::Platform,
    network::Action,
    palette::role,
    presentation::{self, Keybindings},
    settings::{Snapshot, Source},
    theme::registry::{self, Registry},
    transcript::text_rows,
};
use quip_runtime::RuntimePaths;
use quip_types::{
    Appearance, DiagnosticSeverity, McpReload, ResourceCollision, ResourceDiagnostic,
    ResourceReload, ResourceScope, SessionId, TurnPhase, UiPreferences,
};
use ratatui::text::Line;
use std::{path::PathBuf, sync::Arc};
use tokio::sync::{
    mpsc,
    oneshot::{self, error::TryRecvError},
};

#[cfg(test)]
mod tests;

/// The reference agent's text in the reload box.
const RELOADING: &str =
    "Reloading keybindings, extensions, skills, prompts, themes, and context files...";
/// The reference agent's status after a reload.
const RELOADED: &str =
    "Reloaded keybindings, extensions, skills, prompts, themes, and context files";
const WAIT_FOR_RESPONSE: &str = "Wait for the current response to finish before reloading.";
const WAIT_FOR_COMPACTION: &str = "Wait for compaction to finish before reloading.";
/// [`App::send`]'s status when the worker's queue is full.
const QUEUE_BUSY: &str = "Client queue is busy; try again shortly.";

/// What the terminal reads itself on `/reload`, off the UI thread: the
/// keybinding file, the saved settings and the theme files.
pub(crate) struct ClientLoad {
    /// Whether the newly loaded engine supports a local GPU settings draft.
    gpu_settings: Option<bool>,
    /// The saved appearance with its theme setting, or `None` when the
    /// settings could not be read, which keeps the current one.
    pub(crate) appearance: Option<Appearance>,
    /// The saved `[ui]`, or `None` when the settings could not be read,
    /// which keeps the values in use. `/reload` applies it with
    /// [`App::reload_ui`].
    pub(crate) ui: Option<UiPreferences>,
    /// The keybinding file read again.
    pub(crate) keybindings: Keybindings,
    /// The theme files loaded again, in precedence order.
    pub(crate) themes: Registry,
    /// The saved `theme_paths` those theme files were loaded from.
    pub(crate) theme_paths: Vec<PathBuf>,
    /// The listing's entries and diagnostics from the terminal's own loads.
    pub(crate) resources: ClientResources,
}

/// Reads the terminal's own files for `/reload`. Settings that cannot be
/// read load the themes of `kept_theme_paths`, the saved `theme_paths` in
/// use, so the last settings that loaded stay in use. It blocks, so call it
/// off the UI thread.
pub(crate) fn load_client(
    paths: &RuntimePaths,
    source: Option<&dyn Source>,
    options: &Presentation,
    platform: Platform,
    kept_theme_paths: &[PathBuf],
    ssh_keybindings: Option<&std::path::Path>,
) -> ClientLoad {
    let settings = source.and_then(|source| source.open(paths).ok());
    let loaded = presentation::load(
        presentation::Directories::new(paths, ssh_keybindings),
        settings.as_ref(),
        options,
        platform,
        kept_theme_paths,
    );
    ClientLoad::new(settings, loaded)
}

impl ClientLoad {
    /// What `/reload` read: `settings`, or `None` when they could not be
    /// read, and the presentation files `loaded` with them.
    pub(crate) fn new(settings: Option<Snapshot>, loaded: presentation::Loaded) -> Self {
        Self {
            gpu_settings: settings
                .as_ref()
                .map(|settings| settings.draft.gpus.is_some()),
            ui: settings.as_ref().map(|settings| settings.preferences.ui),
            appearance: settings.map(|settings| settings.draft.appearance),
            resources: presentation_resources(&loaded),
            keybindings: loaded.keybindings,
            themes: loaded.themes,
            theme_paths: loaded.theme_paths,
        }
    }
}

/// Build both client sections from the same startup or reload attempt.
/// A rejected file is reported even though the previous keymap stays active.
pub(super) fn presentation_resources(loaded: &presentation::Loaded) -> ClientResources {
    let mut resources = theme_resources(&loaded.themes);
    let bindings = &loaded.keybindings;
    let diagnostic = |message: &String, severity| ClientDiagnostic {
        section: ClientSection::KeybindingIssues,
        diagnostic: ResourceDiagnostic {
            severity,
            path: bindings
                .path
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            message: message.clone(),
            collision: None,
        },
    };
    resources.diagnostics.extend(
        bindings
            .issues
            .iter()
            .map(|issue| diagnostic(issue, DiagnosticSeverity::Warning)),
    );
    if let Err(reason) = &bindings.keymap {
        resources
            .diagnostics
            .push(diagnostic(reason, DiagnosticSeverity::Error));
    }
    resources
}

/// What the theme files add to the listing: each loaded theme file with the
/// label of where it came from, and `[Theme conflicts]`: each path that
/// loaded nothing and each file a name's first file kept from loading.
pub(crate) fn theme_resources(themes: &Registry) -> ClientResources {
    let text = |path: &std::path::Path| path.to_string_lossy().into_owned();
    let sources = themes
        .sources()
        .map(|source| ClientSource {
            path: text(source.path),
            scope: match source.label {
                registry::LABEL_PROJECT => ResourceScope::Project,
                registry::LABEL_TEMPORARY => ResourceScope::Path,
                _ => ResourceScope::User,
            },
            label: Some(source.label),
        })
        .collect();
    let diagnostics = themes
        .diagnostics()
        .into_iter()
        .map(|diagnostic| ClientDiagnostic {
            section: ClientSection::ThemeConflicts,
            diagnostic: ResourceDiagnostic {
                severity: DiagnosticSeverity::Warning,
                path: Some(text(diagnostic.path)),
                message: diagnostic.message,
                collision: diagnostic.collision.map(|collision| ResourceCollision {
                    name: collision.name.to_owned(),
                    winner_path: text(collision.winner_path),
                    loser_path: text(collision.loser_path),
                }),
            },
        })
        .collect();
    ClientResources {
        sources,
        diagnostics,
    }
}

/// The reference agent's warnings after a reload, in its order: the settings
/// file's error in the place of the reference agent's `models.json error`, the
/// saved settings that apply only when the daemon restarts, then why the chat's
/// MCP servers kept running.
fn reload_warnings(
    settings_error: Option<&str>,
    restart_pending: &[String],
    mcp: &McpReload,
) -> Vec<String> {
    let mut warnings = Vec::new();
    if let Some(error) = settings_error {
        warnings.push(format!("settings.toml error: {error}"));
    }
    if !restart_pending.is_empty() {
        warnings.push(format!(
            "Settings need a daemon restart to apply: {}. Choose \"Apply saved settings / reload resources\" in /settings.",
            restart_pending.join(", ")
        ));
    }
    if let McpReload::NotRestarted { reason } = mcp {
        warnings.push(reason.clone());
    }
    warnings
}

/// A `/reload` waiting for its halves.
pub(super) struct Reload {
    /// The chat whose resources the daemon reloads, or `None` when no chat
    /// is open and only the terminal's own files are read.
    session_id: Option<SessionId>,
    /// The daemon's answer, once it arrived.
    daemon: Option<Result<ResourceReload, String>>,
    client: Client,
    /// The settings panel's message when its "Apply saved settings /
    /// reload resources" row started this reload. It shows once the
    /// rebuild has dropped the earlier lines, ahead of the reload's
    /// warnings and status, or before the error when the reload fails.
    notice: Option<String>,
}

/// The terminal's half.
enum Client {
    Reading(oneshot::Receiver<ClientLoad>),
    /// Read, or `None` when the terminal has no files to read, as in tests
    /// without paths, or the read stopped.
    Read(Option<Box<ClientLoad>>),
}

impl App {
    /// `/reload`: the reference agent's refusals, then the box in the editor's
    /// place while the daemon reloads the chat's resources and the terminal
    /// reads its own files. Without a chat, only the terminal's files are read.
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
            && !self.send(actions, Action::Reload(session_id))
        {
            return false;
        }
        // The reference agent's `resetExtensionUI`.
        self.close_mcp_dialogs();
        self.input.menu.close();
        self.status.clear();
        let client = match self.paths.clone() {
            Some(paths) => Client::Reading(read_client(
                paths,
                self.settings_source.clone(),
                self.presentation.clone(),
                self.keymap.platform(),
                self.theme_paths.clone(),
                self.ssh_keybindings.clone(),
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

    /// The settings panel's "Apply saved settings / reload resources"
    /// applied the saved settings: run `/reload`'s path, with the panel's
    /// `message` shown where the reload leaves it, or at once when no
    /// reload starts.
    pub(super) fn reload_after_apply(&mut self, actions: &mpsc::Sender<Action>, message: String) {
        if self.reload_refusal().is_some() {
            // The refusal answers the reload that follows the panel's
            // message.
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

    /// `/reload` while a command's receipt is pending. The reference agent's
    /// refusals need no receipt, so they answer at once and clear the editor;
    /// any other `/reload` waits for the receipt with the draft kept, as other
    /// input does, which `None` says.
    pub(super) fn reload_while_pending(
        &mut self,
        text: &str,
        actions: &mpsc::Sender<Action>,
    ) -> Option<bool> {
        (text.trim() == "/reload" && self.reload_refusal().is_some())
            .then(|| self.command(text, actions))
    }

    /// The reference agent's refusal while compaction runs, manual or
    /// automatic, or a branch summary, which the reference agent's
    /// `isCompacting` includes, or while a response streams.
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

    /// The daemon's answer for the reload of `session_id`. An answer for a
    /// reload that ended, such as one for a chat left meanwhile, is dropped.
    pub(super) fn reload_answered(
        &mut self,
        session_id: SessionId,
        result: Result<ResourceReload, String>,
    ) {
        if let Some(reload) = self
            .reload
            .as_mut()
            .filter(|reload| reload.session_id == Some(session_id))
        {
            reload.daemon.get_or_insert(result);
        }
    }

    /// After a `/settings` save of a draft: the daemon lists a chat's prompt
    /// paths and extensions from the saved settings, so the listing reads
    /// them again, quietly. "Apply saved settings / reload resources" runs
    /// [`App::reload_after_apply`] instead.
    pub(super) fn read_resources_after_save(&self, actions: &mpsc::Sender<Action>) {
        if let Some(session) = &self.session {
            let _ = actions.try_send(Action::ReadResources(session.id));
        }
    }

    /// Whether a reload waits for its halves, which the UI tick polls.
    pub(super) fn reloading(&self) -> bool {
        self.reload.is_some()
    }

    /// Finishes the reload once both halves arrived. A reload whose chat is no
    /// longer the attached one ends without a message, as the reference agent's
    /// ends with its session. Returns whether the screen changed.
    pub(super) fn poll_reload(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        let attached = self.session.as_ref().map(|session| session.id);
        let Some(reload) = self.reload.as_mut() else {
            return false;
        };
        if reload.session_id.is_some() && reload.session_id != attached {
            self.reload = None;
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
        self.finish_reload(reload, actions);
        true
    }

    /// The reference agent's effects after `session.reload()`, in its order.
    fn finish_reload(&mut self, reload: Reload, actions: &mpsc::Sender<Action>) {
        let Client::Read(client) = reload.client else {
            unreachable!("the terminal's half was read");
        };
        let daemon = match reload.daemon {
            Some(Err(message)) => {
                if let Some(notice) = reload.notice {
                    self.notice(notice);
                }
                self.transcript
                    .add_error(format!("Error: Reload failed: {message}"));
                self.scroll.scroll_to_end();
                return;
            }
            daemon => daemon.and_then(Result::ok),
        };
        // The reference agent rebuilds the chat from its session, which drops
        // earlier status, warning and error lines, and reads
        // `hideThinkingBlock` again; the Ctrl+O state stays. Ctrl+T and Show
        // thinking save the choice as the reference agent's Ctrl+T does, but
        // such a save can be refused, for example without a settings file,
        // so this terminal's choice stays unless the saved one changed since
        // it was last applied or saved here.
        self.transcript.clear_notices();
        if let Some(notice) = reload.notice {
            self.notice(notice);
        }
        if let Some(client) = client {
            let client = *client;
            if let Some(enabled) = client.gpu_settings {
                self.gpu_settings = enabled;
            }
            if let Some(appearance) = &client.appearance
                && self.saved_hide_thinking != Some(appearance.hide_thinking)
            {
                self.saved_hide_thinking = Some(appearance.hide_thinking);
                self.thinking = !appearance.hide_thinking;
                self.transcript.set_visibility(self.thinking, self.tools);
            }
            // The keybinding file read again. A file that cannot be read
            // keeps the keymap in use.
            self.apply_keybindings(client.keybindings);
            // The saved `[ui]`, with what the terminal can show under its
            // `[ui.terminal]`, so the theme below draws with its 24-bit
            // color.
            if let Some(ui) = client.ui {
                self.preferences.reloaded_quiet_startup = Some(ui.quiet_startup);
                self.reload_ui(ui);
            }
            // The theme files and the saved setting read again, with
            // `--use-theme` kept, and the terminal asked for its colors
            // again, keeping those it reported before.
            let setting = client.appearance.map(|appearance| appearance.theme);
            self.theme_paths = client.theme_paths;
            self.client_resources = client.resources;
            let notice = self.theme.reload(client.themes, setting);
            self.theme_applied(notice);
            self.query_colors = true;
        }
        let mut warnings = Vec::new();
        if let Some(reload) = daemon {
            let menu_open = self.input.menu.open();
            self.input.menu.set_inventory(&reload.inventory);
            if menu_open {
                self.refresh_completion();
            }
            // A daemon without inference, or one from before the field,
            // reports no live settings.
            let (error, pending) = reload.settings.as_ref().map_or((None, &[][..]), |live| {
                (live.error.as_deref(), live.restart_pending.as_slice())
            });
            warnings = reload_warnings(error, pending, &reload.mcp);
            // A fresh daemon offer on explicit reload means a failed or
            // cancelled reviewer can be retried. Keep ignoring unsolicited
            // inventory updates that might predate the decision.
            if reload.inventory.memory_migration.is_some()
                && let Some(id) = self.session.as_ref().map(|session| session.id)
            {
                self.migration.decided.remove(&id);
            }
            self.resources = reload.inventory;
        }
        for warning in warnings {
            self.transcript.add_warning(warning);
        }
        self.transcript.add_notice(RELOADED.into(), true);
        self.scroll.scroll_to_end();
        // The daemon may list other models now, and the chat's MCP servers
        // connect again, which warns about the ones that need attention.
        if let Some(session_id) = reload.session_id {
            for action in [
                Action::ReadChatModels(session_id),
                Action::McpReloaded(session_id),
            ] {
                if actions.try_send(action).is_err() {
                    self.status = QUEUE_BUSY.into();
                }
            }
            // Resources that changed since the folder's decision wait for
            // review, which the trust question asks about.
            self.trust_reloaded(session_id);
            self.send_trust_reads(actions);
        }
    }

    /// Whether the reload box is the dock on screen, which takes every key and
    /// pasted text, as the reference agent's focused box does. The `/mcp`
    /// dialogs, the picker, the dialogs, the model and settings panels and the
    /// tree draw before it.
    pub(super) fn reload_shown(&self) -> bool {
        self.reload.is_some()
            && !self.mcp.is_open()
            && self.screen != Screen::Picker
            && self.delete_dialog.is_none()
            && self.rename_dialog.is_none()
            && self.import_prompt.is_none()
            && !self.models.shown()
            && self.settings.is_none()
            && (self.tree.is_none() || self.branch_summary_working())
    }

    /// The reference agent's reload box under the dock's blank line, or `None`
    /// when no reload runs; [`App::reload_shown`] says when these rows are on
    /// screen.
    pub(super) fn reload_rows(&self, width: u16) -> Option<Vec<Line<'static>>> {
        self.reload.as_ref()?;
        let border = role("border");
        let rule = Line::styled("─".repeat(usize::from(width)), border);
        let mut rows = vec![rule.clone(), Line::raw("")];
        rows.extend(text_rows(RELOADING, width, role("muted")));
        rows.extend([Line::raw(""), rule]);
        Some(rows)
    }
}

/// Reads the terminal's files on a blocking worker.
fn read_client(
    paths: RuntimePaths,
    source: Option<Arc<dyn Source>>,
    options: Presentation,
    platform: Platform,
    kept_theme_paths: Vec<PathBuf>,
    ssh_keybindings: Option<PathBuf>,
) -> oneshot::Receiver<ClientLoad> {
    let (sender, receiver) = oneshot::channel();
    tokio::task::spawn_blocking(move || {
        let _ = sender.send(load_client(
            &paths,
            source.as_deref(),
            &options,
            platform,
            &kept_theme_paths,
            ssh_keybindings.as_deref(),
        ));
    });
    receiver
}
