//! The upstream named keybinding actions (`KEYBINDINGS` in `core/keybindings.js`, with the upstream TUI's
//! `TUI_KEYBINDINGS`), in upstream order, followed by the actions only Quip has.

use std::{ffi::OsString, sync::OnceLock};

/// Where an action is handled. Contexts that receive the same key events are listed together in
/// the conflict surfaces (`keymap/conflicts.rs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Context {
    /// The multi-line editor (upstream TUI `Editor`).
    Editor,
    /// Line input shared by the editor and single-line fields (upstream TUI `Input`).
    Input,
    /// Selection lists, menus and dialogs (upstream TUI `SelectList`).
    Select,
    /// The fullscreen transcript viewport (upstream TUI `tui-alt-screen.js`).
    AltScreen,
    /// The chat's own actions (the upstream custom editor and `onAction` handlers).
    App,
    /// The resume picker.
    SessionPicker,
    /// The session tree.
    Tree,
    /// The session tree's filters.
    TreeFilter,
    /// The model and thinking selectors.
    ModelSelector,
    /// The scoped models selector.
    ScopedModels,
}

/// The keys an action has before any user configuration.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Defaults {
    All(&'static [&'static str]),
    /// Upstream picks different keys on macOS, and on WSL, where it uses its Windows keys.
    Platform {
        unix: &'static [&'static str],
        darwin: &'static [&'static str],
        wsl: &'static [&'static str],
    },
}

impl Defaults {
    pub(crate) fn keys(self, platform: Platform) -> &'static [&'static str] {
        match self {
            Self::All(keys) => keys,
            Self::Platform { wsl, .. } if platform.wsl => wsl,
            Self::Platform { darwin, .. } if platform.darwin => darwin,
            Self::Platform { unix, .. } => unix,
        }
    }
}

/// One action's identity, description and default keys.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ActionInfo {
    pub id: &'static str,
    pub description: &'static str,
    pub defaults: Defaults,
    pub context: Context,
}

/// What the upstream key handling depends on besides the keys themselves. Detected once from the
/// environment, and passed explicitly so tests can choose it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Platform {
    /// macOS: upstream lists `alt` before `ctrl` in two tree bindings and shows `alt` as `option`.
    pub darwin: bool,
    /// Windows Subsystem for Linux, where upstream 1.8.0 uses its Windows default keys because those
    /// terminals intercept Ctrl+Shift+F and Ctrl+Shift+Up/Down.
    pub wsl: bool,
    /// A Windows Terminal session outside SSH, where a legacy 0x08 byte is Ctrl+Backspace rather
    /// than Backspace.
    pub windows_terminal: bool,
}

impl Platform {
    /// The platform this process runs on.
    pub(crate) fn detect() -> Self {
        static PLATFORM: OnceLock<Platform> = OnceLock::new();
        *PLATFORM.get_or_init(|| {
            Self::from_environment(
                std::env::consts::OS,
                |name| std::env::var_os(name),
                || std::fs::read_to_string("/proc/version").ok(),
            )
        })
    }

    /// The upstream `isWSL` and `isWindowsTerminalSession`: a variable counts when it is set and
    /// non-empty. WSL shells set one of the WSL variables; services and some terminals reveal it
    /// only in the kernel release.
    pub(crate) fn from_environment(
        os: &str,
        var: impl Fn(&str) -> Option<OsString>,
        kernel_release: impl FnOnce() -> Option<String>,
    ) -> Self {
        let set = |name: &str| var(name).is_some_and(|value| !value.is_empty());
        let wsl = os == "linux"
            && (["WSL_DISTRO_NAME", "WSL_INTEROP", "WSLENV"]
                .into_iter()
                .any(set)
                || kernel_release().is_some_and(|release| {
                    let release = release.to_ascii_lowercase();
                    release.contains("microsoft") || release.contains("wsl")
                }));
        Self {
            darwin: os == "macos",
            wsl,
            windows_terminal: set("WT_SESSION")
                && !["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"]
                    .into_iter()
                    .any(set),
        }
    }
}

macro_rules! actions {
    ($($variant:ident $id:literal $context:ident $defaults:expr, $description:literal;)*) => {
        /// A named keybinding action.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub(crate) enum Action {
            $($variant,)*
        }

        impl Action {
            /// Every action: the upstream ones in upstream order, then Quip's.
            pub(crate) const ALL: &'static [Action] = &[$(Action::$variant,)*];
        }

        static INFO: &[ActionInfo] = &[$(ActionInfo {
            id: $id,
            description: $description,
            defaults: $defaults,
            context: Context::$context,
        },)*];
    };
}

const fn all(keys: &'static [&'static str]) -> Defaults {
    Defaults::All(keys)
}

/// The upstream Windows keys apply on WSL; macOS and Linux share the rest.
const fn windows(unix: &'static [&'static str], wsl: &'static [&'static str]) -> Defaults {
    Defaults::Platform {
        unix,
        darwin: unix,
        wsl,
    }
}

/// Upstream lists `alt` first on macOS.
const fn mac(unix: &'static [&'static str], darwin: &'static [&'static str]) -> Defaults {
    Defaults::Platform {
        unix,
        darwin,
        wsl: unix,
    }
}

actions! {
    TuiEditorCursorUp "tui.editor.cursorUp" Editor all(&["up"]), "Move cursor up";
    TuiEditorCursorDown "tui.editor.cursorDown" Editor all(&["down"]), "Move cursor down";
    TuiEditorHistoryPrevious "tui.editor.historyPrevious" Editor all(&[]), "Select previous prompt history entry";
    TuiEditorHistoryNext "tui.editor.historyNext" Editor all(&[]), "Select next prompt history entry";
    TuiEditorCursorLeft "tui.editor.cursorLeft" Editor all(&["left", "ctrl+b"]), "Move cursor left";
    TuiEditorCursorRight "tui.editor.cursorRight" Editor all(&["right", "ctrl+f"]), "Move cursor right";
    TuiEditorCursorWordLeft "tui.editor.cursorWordLeft" Editor all(&["alt+left", "ctrl+left", "alt+b"]), "Move cursor word left";
    TuiEditorCursorWordRight "tui.editor.cursorWordRight" Editor all(&["alt+right", "ctrl+right", "alt+f"]), "Move cursor word right";
    TuiEditorCursorLineStart "tui.editor.cursorLineStart" Editor all(&["home", "ctrl+a"]), "Move to line start";
    TuiEditorCursorLineEnd "tui.editor.cursorLineEnd" Editor all(&["end", "ctrl+e"]), "Move to line end";
    TuiEditorJumpForward "tui.editor.jumpForward" Editor all(&["ctrl+]"]), "Jump forward to character";
    TuiEditorJumpBackward "tui.editor.jumpBackward" Editor all(&["ctrl+alt+]"]), "Jump backward to character";
    TuiEditorPageUp "tui.editor.pageUp" Editor all(&["pageUp", "ctrl+pageUp"]), "Page up";
    TuiEditorPageDown "tui.editor.pageDown" Editor all(&["pageDown", "ctrl+pageDown"]), "Page down";
    TuiEditorDeleteCharBackward "tui.editor.deleteCharBackward" Editor all(&["backspace", "shift+backspace"]), "Delete character backward";
    TuiEditorDeleteCharForward "tui.editor.deleteCharForward" Editor all(&["delete", "shift+delete", "ctrl+d"]), "Delete character forward";
    TuiEditorDeleteWordBackward "tui.editor.deleteWordBackward" Editor all(&["ctrl+w", "alt+backspace"]), "Delete word backward";
    TuiEditorDeleteWordForward "tui.editor.deleteWordForward" Editor all(&["alt+d", "alt+delete"]), "Delete word forward";
    TuiEditorDeleteToLineStart "tui.editor.deleteToLineStart" Editor all(&["ctrl+u"]), "Delete to line start";
    TuiEditorDeleteToLineEnd "tui.editor.deleteToLineEnd" Editor all(&["ctrl+k"]), "Delete to line end";
    TuiEditorYank "tui.editor.yank" Editor all(&["ctrl+y"]), "Yank";
    TuiEditorYankPop "tui.editor.yankPop" Editor all(&["alt+y"]), "Yank pop";
    TuiEditorUndo "tui.editor.undo" Editor windows(&["ctrl+-"], &["alt+z"]), "Undo";
    TuiInputNewLine "tui.input.newLine" Input all(&["shift+enter", "ctrl+j"]), "Insert newline";
    TuiInputSubmit "tui.input.submit" Input all(&["enter"]), "Submit input";
    TuiInputTab "tui.input.tab" Input all(&["tab"]), "Tab / autocomplete";
    TuiInputCopy "tui.input.copy" Input all(&["ctrl+c"]), "Copy selection";
    TuiSelectUp "tui.select.up" Select all(&["up"]), "Move selection up";
    TuiSelectDown "tui.select.down" Select all(&["down"]), "Move selection down";
    TuiSelectPageUp "tui.select.pageUp" Select all(&["pageUp"]), "Selection page up";
    TuiSelectPageDown "tui.select.pageDown" Select all(&["pageDown"]), "Selection page down";
    TuiSelectConfirm "tui.select.confirm" Select all(&["enter"]), "Confirm selection";
    TuiSelectCancel "tui.select.cancel" Select all(&["escape", "ctrl+c"]), "Cancel selection";
    TuiAltScreenPageUp "tui.altScreen.pageUp" AltScreen all(&["pageUp"]), "Scroll viewport up one page";
    TuiAltScreenPageDown "tui.altScreen.pageDown" AltScreen all(&["pageDown"]), "Scroll viewport down one page";
    TuiAltScreenHalfPageUp "tui.altScreen.halfPageUp" AltScreen all(&[]), "Scroll viewport up half a page";
    TuiAltScreenHalfPageDown "tui.altScreen.halfPageDown" AltScreen all(&[]), "Scroll viewport down half a page";
    TuiAltScreenLineUp "tui.altScreen.lineUp" AltScreen all(&[]), "Scroll viewport up one line";
    TuiAltScreenLineDown "tui.altScreen.lineDown" AltScreen all(&[]), "Scroll viewport down one line";
    TuiAltScreenPreviousPrompt "tui.altScreen.previousPrompt" AltScreen windows(&["ctrl+shift+up", "ctrl+up"], &["ctrl+up"]), "Jump to previous semantic prompt";
    TuiAltScreenNextPrompt "tui.altScreen.nextPrompt" AltScreen windows(&["ctrl+shift+down", "ctrl+down"], &["ctrl+down"]), "Jump to next semantic prompt";
    TuiAltScreenSearch "tui.altScreen.search" AltScreen windows(&["ctrl+shift+f"], &["ctrl+f"]), "Search the primary scroll view";
    TuiAltScreenSearchNext "tui.altScreen.searchNext" AltScreen all(&["enter", "ctrl+g"]), "Select the next search match";
    TuiAltScreenSearchPrevious "tui.altScreen.searchPrevious" AltScreen all(&["shift+enter", "ctrl+shift+g"]), "Select the previous search match";
    TuiAltScreenSearchClose "tui.altScreen.searchClose" AltScreen all(&["escape"]), "Close transcript search";
    TuiAltScreenTop "tui.altScreen.top" AltScreen all(&["ctrl+home"]), "Scroll viewport to top";
    TuiAltScreenBottom "tui.altScreen.bottom" AltScreen all(&["ctrl+end"]), "Scroll viewport to bottom";
    AppInterrupt "app.interrupt" App all(&["escape"]), "Cancel or abort";
    AppClear "app.clear" App all(&["ctrl+c"]), "Clear editor";
    AppExit "app.exit" App all(&["ctrl+d"]), "Exit when editor is empty";
    AppSuspend "app.suspend" App all(&["ctrl+z"]), "Suspend to background";
    AppThinkingCycle "app.thinking.cycle" App all(&["shift+tab"]), "Cycle thinking level";
    AppThinkingSave "app.thinking.save" ModelSelector all(&["ctrl+s"]), "Save thinking level";
    AppModelCycleForward "app.model.cycleForward" App all(&["ctrl+p"]), "Cycle to next model";
    AppModelCycleBackward "app.model.cycleBackward" App windows(&["shift+ctrl+p"], &["alt+p"]), "Cycle to previous model";
    AppModelSelect "app.model.select" App all(&["ctrl+l"]), "Open model selector";
    AppToolsExpand "app.tools.expand" App all(&["ctrl+o"]), "Toggle tool output";
    AppThinkingToggle "app.thinking.toggle" App all(&["ctrl+t"]), "Toggle thinking blocks";
    AppSessionToggleNamedFilter "app.session.toggleNamedFilter" SessionPicker all(&["ctrl+n"]), "Toggle named session filter";
    AppEditorExternal "app.editor.external" App all(&["ctrl+g"]), "Open external editor";
    AppMessageCopy "app.message.copy" App all(&["ctrl+x"]), "Copy selection or last assistant message";
    AppMessageFollowUp "app.message.followUp" App windows(&["alt+enter"], &["ctrl+q"]), "Queue follow-up message";
    AppMessageDequeue "app.message.dequeue" App windows(&["alt+up"], &["alt+q"]), "Restore queued messages";
    AppClipboardPasteImage "app.clipboard.pasteImage" App windows(&["ctrl+v"], &["alt+v", "ctrl+v"]), "Paste files on macOS, images, or text from clipboard";
    AppSessionNew "app.session.new" App all(&[]), "Start a new session";
    AppSessionTree "app.session.tree" App all(&[]), "Open session tree";
    AppSessionFork "app.session.fork" App all(&[]), "Fork current session";
    AppSessionResume "app.session.resume" App all(&[]), "Resume a session";
    AppTreeFoldOrUp "app.tree.foldOrUp" Tree mac(&["ctrl+left", "alt+left"], &["alt+left", "ctrl+left"]), "Fold tree branch or move up";
    AppTreeUnfoldOrDown "app.tree.unfoldOrDown" Tree mac(&["ctrl+right", "alt+right"], &["alt+right", "ctrl+right"]), "Unfold tree branch or move down";
    AppTreeEditLabel "app.tree.editLabel" Tree all(&["shift+l"]), "Edit tree label";
    AppTreeToggleLabelTimestamp "app.tree.toggleLabelTimestamp" Tree all(&["shift+t"]), "Toggle tree label timestamps";
    AppSessionTogglePath "app.session.togglePath" SessionPicker all(&["ctrl+p"]), "Toggle session path display";
    AppSessionToggleSort "app.session.toggleSort" SessionPicker all(&["ctrl+s"]), "Toggle session sort mode";
    AppSessionRename "app.session.rename" SessionPicker all(&["ctrl+r"]), "Rename session";
    AppSessionDelete "app.session.delete" SessionPicker all(&["ctrl+d"]), "Delete session";
    AppSessionDeleteNoninvasive "app.session.deleteNoninvasive" SessionPicker all(&["ctrl+backspace"]), "Delete session when query is empty";
    AppModelsSave "app.models.save" ModelSelector all(&["ctrl+s"]), "Save model selection";
    AppModelsEnableAll "app.models.enableAll" ScopedModels all(&["ctrl+a"]), "Enable all models";
    AppModelsClearAll "app.models.clearAll" ScopedModels all(&["ctrl+x"]), "Clear all models";
    AppModelsToggleProvider "app.models.toggleProvider" ScopedModels all(&["ctrl+p"]), "Toggle all models for provider";
    AppModelsReorderUp "app.models.reorderUp" ScopedModels all(&["alt+up"]), "Move model up in order";
    AppModelsReorderDown "app.models.reorderDown" ScopedModels all(&["alt+down"]), "Move model down in order";
    AppTreeFilterDefault "app.tree.filter.default" TreeFilter all(&["ctrl+d"]), "Tree filter: default view";
    AppTreeFilterNoTools "app.tree.filter.noTools" TreeFilter all(&["ctrl+t"]), "Tree filter: hide tool results";
    AppTreeFilterUserOnly "app.tree.filter.userOnly" TreeFilter all(&["ctrl+u"]), "Tree filter: user messages only";
    AppTreeFilterLabeledOnly "app.tree.filter.labeledOnly" TreeFilter all(&["ctrl+l"]), "Tree filter: labeled entries only";
    AppTreeFilterAll "app.tree.filter.all" TreeFilter all(&["ctrl+a"]), "Tree filter: show all entries";
    AppTreeFilterCycleForward "app.tree.filter.cycleForward" TreeFilter all(&["ctrl+o"]), "Tree filter: cycle forward";
    AppTreeFilterCycleBackward "app.tree.filter.cycleBackward" TreeFilter all(&["shift+ctrl+o"]), "Tree filter: cycle backward";
    // Quip's own actions. Upstream 1.8 binds none of these keys in its app and editor tables.
    AppAgentsFocus "app.agents.focus" App all(&["down"]), "Focus the agents panel";
    AppItemsInspect "app.items.inspect" App all(&["alt+o"]), "Inspect transcript items";
    AppEditQueued "app.message.editLast" App all(&["shift+left"]), "Choose a queued message to edit";
    AppSshLogin "app.ssh.login" App all(&["f6"]), "Sign in again while reconnecting over SSH";
    AppCopyRemoteDraft "app.session.copyRemoteDraft" SessionPicker all(&["f7"]), "Copy draft text after remote deletion";
    AppAgentsApproval "app.agents.approval" App all(&["alt+a"]), "Review a waiting approval";
    AppImagesView "app.images.view" App all(&["alt+i"]), "Enlarge an image in view";
    AppMemoryMigration "app.memory.migration" App all(&["f9"]), "Review an available chat memory migration";
    AppDismissUpdateNotes "app.update.dismiss" App all(&["f8"]), "Dismiss update notes";
    AppModelsDownload "app.models.download" ModelSelector all(&["d"]), "Download the highlighted model in /model or /settings";
    AppModelsRemove "app.models.remove" ModelSelector all(&["x"]), "Review removal of the highlighted model in /model";
    AppModelsDflash "app.models.dflash" ModelSelector all(&["f"]), "Toggle DFlash-2 for the highlighted model in /settings";
}

/// The number of upstream actions, which come first in [`Action::ALL`].
#[cfg(test)]
pub(crate) const UPSTREAM_ACTIONS: usize = 90;

/// The upstream `KEYBINDING_NAME_MIGRATIONS`: names that upstream keybinding files used before action IDs.
/// A file may still use them; when it also names the action's ID, the ID wins.
pub(crate) const LEGACY_NAMES: &[(&str, Action)] = &[
    ("cursorUp", Action::TuiEditorCursorUp),
    ("cursorDown", Action::TuiEditorCursorDown),
    ("cursorLeft", Action::TuiEditorCursorLeft),
    ("cursorRight", Action::TuiEditorCursorRight),
    ("cursorWordLeft", Action::TuiEditorCursorWordLeft),
    ("cursorWordRight", Action::TuiEditorCursorWordRight),
    ("cursorLineStart", Action::TuiEditorCursorLineStart),
    ("cursorLineEnd", Action::TuiEditorCursorLineEnd),
    ("jumpForward", Action::TuiEditorJumpForward),
    ("jumpBackward", Action::TuiEditorJumpBackward),
    ("pageUp", Action::TuiEditorPageUp),
    ("pageDown", Action::TuiEditorPageDown),
    ("deleteCharBackward", Action::TuiEditorDeleteCharBackward),
    ("deleteCharForward", Action::TuiEditorDeleteCharForward),
    ("deleteWordBackward", Action::TuiEditorDeleteWordBackward),
    ("deleteWordForward", Action::TuiEditorDeleteWordForward),
    ("deleteToLineStart", Action::TuiEditorDeleteToLineStart),
    ("deleteToLineEnd", Action::TuiEditorDeleteToLineEnd),
    ("yank", Action::TuiEditorYank),
    ("yankPop", Action::TuiEditorYankPop),
    ("undo", Action::TuiEditorUndo),
    ("newLine", Action::TuiInputNewLine),
    ("submit", Action::TuiInputSubmit),
    ("tab", Action::TuiInputTab),
    ("copy", Action::TuiInputCopy),
    ("selectUp", Action::TuiSelectUp),
    ("selectDown", Action::TuiSelectDown),
    ("selectPageUp", Action::TuiSelectPageUp),
    ("selectPageDown", Action::TuiSelectPageDown),
    ("selectConfirm", Action::TuiSelectConfirm),
    ("selectCancel", Action::TuiSelectCancel),
    ("interrupt", Action::AppInterrupt),
    ("clear", Action::AppClear),
    ("exit", Action::AppExit),
    ("suspend", Action::AppSuspend),
    ("cycleThinkingLevel", Action::AppThinkingCycle),
    ("cycleModelForward", Action::AppModelCycleForward),
    ("cycleModelBackward", Action::AppModelCycleBackward),
    ("selectModel", Action::AppModelSelect),
    ("expandTools", Action::AppToolsExpand),
    ("toggleThinking", Action::AppThinkingToggle),
    (
        "toggleSessionNamedFilter",
        Action::AppSessionToggleNamedFilter,
    ),
    ("externalEditor", Action::AppEditorExternal),
    ("followUp", Action::AppMessageFollowUp),
    ("dequeue", Action::AppMessageDequeue),
    ("pasteImage", Action::AppClipboardPasteImage),
    ("newSession", Action::AppSessionNew),
    ("tree", Action::AppSessionTree),
    ("fork", Action::AppSessionFork),
    ("resume", Action::AppSessionResume),
    ("treeFoldOrUp", Action::AppTreeFoldOrUp),
    ("treeUnfoldOrDown", Action::AppTreeUnfoldOrDown),
    ("treeEditLabel", Action::AppTreeEditLabel),
    (
        "treeToggleLabelTimestamp",
        Action::AppTreeToggleLabelTimestamp,
    ),
    ("toggleSessionPath", Action::AppSessionTogglePath),
    ("toggleSessionSort", Action::AppSessionToggleSort),
    ("renameSession", Action::AppSessionRename),
    ("deleteSession", Action::AppSessionDelete),
    (
        "deleteSessionNoninvasive",
        Action::AppSessionDeleteNoninvasive,
    ),
];

impl Action {
    pub(crate) fn info(self) -> &'static ActionInfo {
        &INFO[self as usize]
    }

    pub(crate) fn id(self) -> &'static str {
        self.info().id
    }

    pub(crate) fn index(self) -> usize {
        self as usize
    }

    /// The action with this ID. Legacy names are not IDs; see [`LEGACY_NAMES`].
    pub(crate) fn from_id(id: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|action| action.id() == id)
    }

    /// The action a legacy name stands for.
    pub(crate) fn from_legacy_name(name: &str) -> Option<Self> {
        LEGACY_NAMES
            .iter()
            .find_map(|(legacy, action)| (*legacy == name).then_some(*action))
    }

    /// The default keys on this platform, as written.
    pub(crate) fn default_keys(self, platform: Platform) -> &'static [&'static str] {
        self.info().defaults.keys(platform)
    }

    /// Whether upstream has this action. Quip's own actions follow the upstream ones.
    #[cfg(test)]
    pub(crate) fn is_upstream(self) -> bool {
        self.index() < UPSTREAM_ACTIONS
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn ids_are_unique_and_found_by_id() {
        assert_eq!(Action::ALL.len(), INFO.len());
        assert_eq!(Action::ALL.len(), UPSTREAM_ACTIONS + 12);
        let mut seen = HashSet::new();
        for (index, action) in Action::ALL.iter().enumerate() {
            assert_eq!(action.index(), index);
            assert!(seen.insert(action.id()), "duplicate {}", action.id());
            assert_eq!(Action::from_id(action.id()), Some(*action));
        }
        assert_eq!(Action::from_id("cursorUp"), None);
        assert_eq!(Action::from_id("app.sesion.new"), None);
        assert!(Action::TuiEditorCursorUp.is_upstream());
        assert!(Action::AppTreeFilterCycleBackward.is_upstream());
        for action in [
            Action::AppAgentsFocus,
            Action::AppItemsInspect,
            Action::AppImagesView,
            Action::AppAgentsApproval,
            Action::AppModelsDownload,
            Action::AppModelsRemove,
            Action::AppModelsDflash,
        ] {
            assert!(!action.is_upstream());
        }
    }

    #[test]
    fn legacy_names_map_to_ids_and_are_not_ids() {
        let mut seen = HashSet::new();
        for (name, action) in LEGACY_NAMES {
            assert!(seen.insert(*name), "duplicate legacy name {name}");
            assert_eq!(Action::from_legacy_name(name), Some(*action));
            assert_eq!(Action::from_id(name), None);
        }
        assert_eq!(Action::from_legacy_name("app.interrupt"), None);
    }

    #[test]
    fn platform_detection_follows_upstream() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| OsString::from(value))
            }
        };
        let linux = Platform::from_environment("linux", env(&[]), || None);
        assert_eq!(linux, Platform::default());
        let mac = Platform::from_environment("macos", env(&[]), || unreachable!());
        assert_eq!(
            mac,
            Platform {
                darwin: true,
                ..Platform::default()
            }
        );
        for name in ["WSL_DISTRO_NAME", "WSL_INTEROP", "WSLENV"] {
            let var = |wanted: &str| (wanted == name).then(|| OsString::from("Ubuntu"));
            assert!(
                Platform::from_environment("linux", var, || None).wsl,
                "{name}"
            );
            // Only Linux is WSL, and an empty variable does not count.
            assert!(!Platform::from_environment("macos", var, || None).wsl);
            let empty = |wanted: &str| (wanted == name).then(OsString::new);
            assert!(!Platform::from_environment("linux", empty, || None).wsl);
        }
        for release in [
            "Linux version 5.15.153.1-microsoft-standard-WSL2",
            "Linux version 4.4.0-19041-Microsoft",
        ] {
            let found = Platform::from_environment("linux", env(&[]), || Some(release.into()));
            assert!(found.wsl, "{release}");
        }
        let plain = Platform::from_environment("linux", env(&[]), || {
            Some("Linux version 6.8.0-generic".into())
        });
        assert!(!plain.wsl);

        let terminal = Platform::from_environment("linux", env(&[("WT_SESSION", "1")]), || None);
        assert!(terminal.windows_terminal);
        for ssh in ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY"] {
            let var = |name: &str| (name == "WT_SESSION" || name == ssh).then(|| "1".into());
            let remote = Platform::from_environment("linux", var, || None);
            assert!(!remote.windows_terminal, "{ssh}");
        }
        let empty = Platform::from_environment("linux", env(&[("WT_SESSION", "")]), || None);
        assert!(!empty.windows_terminal);
    }

    #[test]
    fn defaults_follow_the_platform() {
        let wsl = Platform {
            wsl: true,
            ..Platform::default()
        };
        let darwin = Platform {
            darwin: true,
            ..Platform::default()
        };
        let linux = Platform::default();
        for platform in [linux, darwin, wsl] {
            assert_eq!(Action::AppModelsDownload.default_keys(platform), ["d"]);
            assert_eq!(Action::AppModelsRemove.default_keys(platform), ["x"]);
            assert_eq!(Action::AppModelsDflash.default_keys(platform), ["f"]);
        }
        assert_eq!(Action::TuiEditorUndo.default_keys(linux), ["ctrl+-"]);
        assert_eq!(Action::TuiEditorUndo.default_keys(darwin), ["ctrl+-"]);
        assert_eq!(Action::TuiEditorUndo.default_keys(wsl), ["alt+z"]);
        assert_eq!(
            Action::AppTreeFoldOrUp.default_keys(darwin),
            ["alt+left", "ctrl+left"]
        );
        assert_eq!(
            Action::AppTreeFoldOrUp.default_keys(wsl),
            ["ctrl+left", "alt+left"]
        );
    }
}
