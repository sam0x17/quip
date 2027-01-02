//! Generate the upstream shortcut tables and the additional keys Quip handles.
//! A transcript notice keeps this Markdown as it was when the user asked for it.

use super::{
    Action::{self, *},
    Keymap,
};
use std::fmt::Write;

impl Keymap {
    /// One cell of a Markdown table. Both a pipe and a backtick can be a key.
    fn shortcut(&self, action: Action) -> String {
        let label = self.display(action).replace('|', "\\|");
        if label.contains('`') {
            format!("`` {label} ``")
        } else {
            format!("`{label}`")
        }
    }

    fn table(&self, out: &mut String, title: &str, rows: &[(&[Action], &str)]) {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        write!(out, "**{title}**\n| Key | Action |\n|-----|--------|").unwrap();
        for (actions, description) in rows {
            let keys = actions
                .iter()
                .map(|&a| self.shortcut(a))
                .collect::<Vec<_>>()
                .join(" / ");
            write!(out, "\n| {keys} | {description} |").unwrap();
        }
    }

    /// The upstream 1.8.0 tables in their original order and spelling.
    #[cfg(test)]
    pub(super) fn upstream_hotkeys(&self) -> String {
        self.shortcut_tables("Clear editor (first) / exit (second)")
    }

    fn shortcut_tables(&self, clear: &str) -> String {
        let mut out = String::new();
        self.table(
            &mut out,
            "Navigation",
            &[
                (
                    &[
                        TuiEditorCursorUp,
                        TuiEditorCursorDown,
                        TuiEditorCursorLeft,
                        TuiEditorCursorRight,
                    ],
                    "Move cursor / browse history",
                ),
                (
                    &[TuiEditorCursorWordLeft, TuiEditorCursorWordRight],
                    "Move by word",
                ),
                (&[TuiEditorCursorLineStart], "Start of line"),
                (&[TuiEditorCursorLineEnd], "End of line"),
                (&[TuiEditorJumpForward], "Jump forward to character"),
                (&[TuiEditorJumpBackward], "Jump backward to character"),
                (&[TuiEditorPageUp, TuiEditorPageDown], "Scroll by page"),
            ],
        );
        self.table(
            &mut out,
            "Editing",
            &[
                (&[TuiInputSubmit], "Send message"),
                (&[TuiInputNewLine], "New line"),
                (&[TuiEditorDeleteWordBackward], "Delete word backwards"),
                (&[TuiEditorDeleteWordForward], "Delete word forwards"),
                (&[TuiEditorDeleteToLineStart], "Delete to start of line"),
                (&[TuiEditorDeleteToLineEnd], "Delete to end of line"),
                (&[TuiEditorYank], "Paste the most-recently-deleted text"),
                (
                    &[TuiEditorYankPop],
                    "Cycle through the deleted text after pasting",
                ),
                (&[TuiEditorUndo], "Undo"),
            ],
        );
        self.table(
            &mut out,
            "Other",
            &[
                (&[TuiInputTab], "Path completion / accept autocomplete"),
                (&[TuiSelectCancel], "Cancel autocomplete"),
                (&[AppInterrupt], "Abort streaming or running bash command"),
                (&[AppClear], clear),
                (&[AppExit], "Exit (when editor is empty)"),
                (&[AppSuspend], "Suspend to background"),
                (&[AppThinkingCycle], "Cycle thinking level"),
                (
                    &[AppModelCycleForward, AppModelCycleBackward],
                    "Cycle models",
                ),
                (&[AppModelSelect], "Open model selector"),
                (&[AppToolsExpand], "Toggle tool output expansion"),
                (&[AppThinkingToggle], "Toggle thinking block visibility"),
                (&[AppEditorExternal], "Edit message in external editor"),
                (
                    &[AppMessageCopy],
                    "Copy selection or last assistant message",
                ),
                (&[AppMessageFollowUp], "Queue follow-up message"),
                (&[AppMessageDequeue], "Restore queued messages"),
                (
                    &[AppClipboardPasteImage],
                    "Paste files on macOS, images, or text from clipboard",
                ),
            ],
        );
        out.push_str("\n| `/` | Slash commands |\n| `!` | Run bash command |\n| `!!` | Run bash command (excluded from context) |");
        out
    }

    pub(crate) fn hotkeys(&self, fullscreen: bool) -> String {
        let mut out =
            self.shortcut_tables("Clear draft or pause goal. Press twice to pause and exit.");
        out.push_str("\n| `/close` | Exit and leave saved work running |");
        out.push_str(
            "\n| `/observer` | Set the observer and its context budget for this saved chat |",
        );
        out.push_str("\n| `/observer <question>` | Ask the observer in the parent chat |");
        out.push_str("\n| `Shift+Left/Right` / `Shift+Home/End` | Select draft text |");
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let cut = |modifiers| self.cuts_draft(&KeyEvent::new(KeyCode::Char('x'), modifiers));
        if cut(KeyModifiers::CONTROL) {
            out.push_str("\n| `Ctrl+X` | Cut selected draft text |");
        }
        if cut(KeyModifiers::SUPER) {
            out.push_str("\n| `Cmd+X` | Cut selected draft text when the terminal forwards it |");
        }
        write!(
            out,
            "\n| {} | Show earlier output or collapse a long streaming reply |",
            self.shortcut(AppToolsExpand),
        )
        .unwrap();
        write!(
            out,
            "\n| {} | Inspect items and saved text. {}/{} select one, {}/Space show more of it, {} leaves |",
            self.shortcut(AppItemsInspect),
            self.shortcut(TuiSelectUp),
            self.shortcut(TuiSelectDown),
            self.shortcut(TuiSelectConfirm),
            self.shortcut(AppInterrupt),
        )
        .unwrap();
        for action in [
            AppAgentsFocus,
            AppImagesView,
            AppModelsDownload,
            AppModelsRemove,
            AppModelsDflash,
            AppDismissUpdateNotes,
            AppMemoryMigration,
            AppEditQueued,
            AppSessionNew,
            AppSessionTree,
            AppSessionFork,
            AppSessionResume,
        ] {
            if !self.keys(action).is_empty() {
                write!(
                    out,
                    "\n| {} | {} |",
                    self.shortcut(action),
                    action.info().description
                )
                .unwrap();
            }
        }
        if fullscreen {
            self.table(
                &mut out,
                "Fullscreen",
                &[
                    (
                        &[TuiAltScreenPageUp, TuiAltScreenPageDown],
                        "Scroll transcript by page",
                    ),
                    (
                        &[TuiAltScreenTop, TuiAltScreenBottom],
                        "Scroll transcript to top / bottom",
                    ),
                    (
                        &[TuiAltScreenPreviousPrompt, TuiAltScreenNextPrompt],
                        "Jump to previous / next prompt",
                    ),
                    (&[TuiAltScreenSearch], "Search transcript"),
                    (
                        &[TuiAltScreenSearchNext, TuiAltScreenSearchPrevious],
                        "Next / previous search match",
                    ),
                    (&[TuiAltScreenSearchClose], "Close search"),
                ],
            );
            for action in [
                TuiAltScreenHalfPageUp,
                TuiAltScreenHalfPageDown,
                TuiAltScreenLineUp,
                TuiAltScreenLineDown,
            ] {
                if !self.keys(action).is_empty() {
                    write!(
                        out,
                        "\n| {} | {} |",
                        self.shortcut(action),
                        action.info().description
                    )
                    .unwrap();
                }
            }
            write!(out, "\n| `Click` | Open the link under it, or show more of one item: open a row into its tool boxes, expand a tool box, open a mail row into its card, or toggle a thinking block or a skill, compaction or branch summary. On the startup listing, expand or collapse it as {} does |\n\
                | `Drag` | Select text and copy it on release, unless copy on select is off |\n\
                | `Double/triple click` | Select a word / a whole line |\n\
                | `Shift+Click` | Extend the selection, where the terminal passes Shift+Click on |\n\
                | `Right click` / `Ctrl+Shift+C` / {} | Copy the selection |\n\
                | {} with a selection | Clear the selection |\n\
                | `Click` in the editor | Move the cursor there |",
                self.shortcut(AppToolsExpand), self.shortcut(TuiInputCopy), self.shortcut(AppInterrupt)
            ).unwrap();
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::Platform;

    #[test]
    fn markdown_punctuation_in_bindings_stays_inside_table_cells() {
        let keys =
            Keymap::test_bindings(&[(AppToolsExpand, "ctrl+|"), (TuiSelectConfirm, "alt+`")]);
        let rows = crate::markdown::render_markdown(
            &keys.hotkeys(true),
            240,
            Default::default(),
            Default::default(),
        );
        let text = rows
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("as Ctrl+| does"), "{text}");
        assert!(text.contains("Alt+`/Space show more"), "{text}");
    }

    #[test]
    fn update_notes_shortcut_follows_the_binding() {
        let defaults = Keymap::defaults(Platform::default());
        assert!(
            defaults
                .hotkeys(false)
                .contains("`F8` | Dismiss update notes")
        );
        let rebound = Keymap::test_bindings(&[(AppDismissUpdateNotes, "f3")]);
        assert!(
            rebound
                .hotkeys(true)
                .contains("`F3` | Dismiss update notes")
        );
        let unbound = Keymap::test_bindings(&[(AppDismissUpdateNotes, "")]);
        assert!(!unbound.hotkeys(true).contains("Dismiss update notes"));
    }

    #[test]
    fn fullscreen_shortcuts_are_local_to_the_mode_and_platform() {
        let keys = Keymap::test_bindings(&[
            (TuiAltScreenSearch, "f1"),
            (TuiAltScreenPageUp, "f2"),
            (TuiAltScreenHalfPageUp, "f3"),
            (AppToolsExpand, "f4"),
            (AppSessionTree, "f5"),
            (AppModelsDownload, "f6"),
        ]);
        let inline = keys.hotkeys(false);
        assert!(inline.contains("`F5` | Open session tree"));
        assert!(inline.contains("`F6` | Download the highlighted model in /model or /settings"));
        assert!(!inline.contains("Fullscreen"));
        let fullscreen = keys.hotkeys(true);
        assert!(fullscreen.contains("`F1` | Search transcript"));
        assert!(fullscreen.contains("`F2` / `PageDown` | Scroll transcript"));
        assert!(fullscreen.contains("`F3` | Scroll viewport up half a page"));
        assert!(fullscreen.contains("expand or collapse it as `F4` does"));
        assert!(fullscreen.contains("`F4` | Show earlier output"));
        assert!(!fullscreen.contains("Ctrl+Shift+F"));
        let windows = Keymap::defaults(Platform {
            wsl: true,
            ..Default::default()
        });
        assert!(
            windows
                .hotkeys(true)
                .contains("`Ctrl+F` | Search transcript")
        );
    }
}
