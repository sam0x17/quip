//! Key conflicts that can lose a key press.
//!
//! Pi's `getConflicts` counts any key claimed by two configured actions, wherever they apply,
//! and never shows the result. Quip reports a key only when two actions on the same surface
//! claim it, at least one of them from the user's file, and the pair is not one the defaults
//! on this platform already share on purpose ([`ALLOWED`]). The report names the action that
//! runs first.

use super::{Action, Keymap, actions::Context};
use Action::*;

/// A place that receives key events, with the actions that apply there in the order Pi tries
/// them. An earlier action takes a key from a later one.
pub(crate) struct Surface {
    pub name: &'static str,
    pub contexts: &'static [Context],
    pub order: &'static [Action],
}

/// Every surface. `app.suspend` is taken before any of them, so it comes first everywhere.
pub(crate) const SURFACES: &[Surface] = &[
    Surface {
        name: "chat editor",
        contexts: &[
            Context::App,
            Context::AltScreen,
            Context::Select,
            Context::Editor,
            Context::Input,
        ],
        order: &[
            AppSuspend,
            // The fullscreen layer.
            TuiAltScreenSearch,
            TuiAltScreenPageUp,
            TuiAltScreenPageDown,
            TuiAltScreenHalfPageUp,
            TuiAltScreenHalfPageDown,
            TuiAltScreenLineUp,
            TuiAltScreenLineDown,
            TuiAltScreenPreviousPrompt,
            TuiAltScreenNextPrompt,
            TuiAltScreenTop,
            TuiAltScreenBottom,
            // Pi's custom editor, with the completion menu's paging first.
            TuiSelectPageUp,
            TuiSelectPageDown,
            AppClipboardPasteImage,
            AppInterrupt,
            AppExit,
            TuiEditorHistoryPrevious,
            TuiEditorHistoryNext,
            AppMessageFollowUp,
            // Pi's `onAction` handlers, then Quip's.
            AppClear,
            AppThinkingCycle,
            AppModelCycleForward,
            AppModelCycleBackward,
            AppModelSelect,
            AppToolsExpand,
            AppThinkingToggle,
            AppEditorExternal,
            AppMessageCopy,
            AppMessageDequeue,
            AppSessionNew,
            AppSessionTree,
            AppSessionFork,
            AppSessionResume,
            AppAgentsFocus,
            AppItemsInspect,
            AppAgentsApproval,
            // pi-tui's editor, with the completion menu's keys first.
            TuiInputCopy,
            TuiEditorUndo,
            TuiSelectCancel,
            TuiSelectUp,
            TuiSelectDown,
            TuiInputTab,
            TuiSelectConfirm,
            TuiEditorDeleteToLineEnd,
            TuiEditorDeleteToLineStart,
            TuiEditorDeleteWordBackward,
            TuiEditorDeleteWordForward,
            TuiEditorDeleteCharBackward,
            TuiEditorDeleteCharForward,
            TuiEditorYank,
            TuiEditorYankPop,
            TuiEditorCursorLineStart,
            TuiEditorCursorLineEnd,
            TuiEditorCursorWordLeft,
            TuiEditorCursorWordRight,
            TuiInputNewLine,
            TuiInputSubmit,
            TuiEditorCursorUp,
            TuiEditorCursorDown,
            TuiEditorCursorRight,
            TuiEditorCursorLeft,
            TuiEditorPageUp,
            TuiEditorPageDown,
            TuiEditorJumpForward,
            TuiEditorJumpBackward,
        ],
    },
    Surface {
        name: "transcript search",
        contexts: &[
            Context::App,
            Context::AltScreen,
            Context::Select,
            Context::Editor,
            Context::Input,
        ],
        order: &[
            AppSuspend,
            TuiAltScreenSearch,
            TuiAltScreenSearchNext,
            TuiAltScreenSearchPrevious,
            TuiAltScreenSearchClose,
            TuiAltScreenPageUp,
            TuiAltScreenPageDown,
            TuiAltScreenHalfPageUp,
            TuiAltScreenHalfPageDown,
            TuiAltScreenLineUp,
            TuiAltScreenLineDown,
            TuiAltScreenPreviousPrompt,
            TuiAltScreenNextPrompt,
            TuiAltScreenTop,
            TuiAltScreenBottom,
            // Pi's `Input`.
            TuiSelectCancel,
            TuiEditorUndo,
            TuiInputSubmit,
            TuiEditorDeleteCharBackward,
            TuiEditorDeleteCharForward,
            TuiEditorDeleteWordBackward,
            TuiEditorDeleteWordForward,
            TuiEditorDeleteToLineStart,
            TuiEditorDeleteToLineEnd,
            TuiEditorYank,
            TuiEditorYankPop,
            TuiEditorCursorLeft,
            TuiEditorCursorRight,
            TuiEditorCursorLineStart,
            TuiEditorCursorLineEnd,
            TuiEditorCursorWordLeft,
            TuiEditorCursorWordRight,
        ],
    },
    Surface {
        name: "rename dialog",
        contexts: &[
            Context::App,
            Context::Select,
            Context::Editor,
            Context::Input,
        ],
        order: &[
            AppSuspend,
            AppClear,
            TuiSelectCancel,
            TuiEditorUndo,
            TuiInputSubmit,
            TuiEditorDeleteCharBackward,
            TuiEditorDeleteCharForward,
            TuiEditorDeleteWordBackward,
            TuiEditorDeleteWordForward,
            TuiEditorDeleteToLineStart,
            TuiEditorDeleteToLineEnd,
            TuiEditorYank,
            TuiEditorYankPop,
            TuiEditorCursorLeft,
            TuiEditorCursorRight,
            TuiEditorCursorLineStart,
            TuiEditorCursorLineEnd,
            TuiEditorCursorWordLeft,
            TuiEditorCursorWordRight,
        ],
    },
    Surface {
        name: "session picker",
        contexts: &[
            Context::App,
            Context::SessionPicker,
            Context::Select,
            Context::Editor,
            Context::Input,
        ],
        order: &[
            AppSuspend,
            TuiInputTab,
            AppSessionToggleSort,
            AppSessionToggleNamedFilter,
            AppSessionTogglePath,
            AppSessionDelete,
            AppSessionRename,
            AppSessionDeleteNoninvasive,
            TuiSelectUp,
            TuiSelectDown,
            TuiSelectPageUp,
            TuiSelectPageDown,
            TuiSelectConfirm,
            TuiSelectCancel,
            // The query's `Input`.
            TuiEditorUndo,
            TuiInputSubmit,
            TuiEditorDeleteCharBackward,
            TuiEditorDeleteCharForward,
            TuiEditorDeleteWordBackward,
            TuiEditorDeleteWordForward,
            TuiEditorDeleteToLineStart,
            TuiEditorDeleteToLineEnd,
            TuiEditorYank,
            TuiEditorYankPop,
            TuiEditorCursorLeft,
            TuiEditorCursorRight,
            TuiEditorCursorLineStart,
            TuiEditorCursorLineEnd,
            TuiEditorCursorWordLeft,
            TuiEditorCursorWordRight,
        ],
    },
    Surface {
        name: "session tree",
        contexts: &[
            Context::App,
            Context::Tree,
            Context::TreeFilter,
            Context::Select,
        ],
        order: &[
            AppSuspend,
            AppClear,
            AppTreeFoldOrUp,
            AppTreeUnfoldOrDown,
            AppTreeEditLabel,
            AppTreeToggleLabelTimestamp,
            AppMessageCopy,
            AppTreeFilterDefault,
            AppTreeFilterNoTools,
            AppTreeFilterUserOnly,
            AppTreeFilterLabeledOnly,
            AppTreeFilterAll,
            AppTreeFilterCycleForward,
            AppTreeFilterCycleBackward,
            TuiSelectUp,
            TuiSelectDown,
            TuiSelectPageUp,
            TuiSelectPageDown,
            TuiSelectConfirm,
            TuiSelectCancel,
        ],
    },
    Surface {
        name: "model selector",
        contexts: &[
            Context::App,
            Context::ModelSelector,
            Context::Select,
            Context::Editor,
            Context::Input,
        ],
        order: &[
            AppSuspend,
            TuiSelectUp,
            TuiSelectDown,
            TuiSelectPageUp,
            TuiSelectPageDown,
            TuiSelectConfirm,
            TuiSelectCancel,
            AppThinkingSave,
            AppModelsSave,
            // The search `Input`.
            TuiEditorUndo,
            TuiInputSubmit,
            TuiEditorDeleteCharBackward,
            TuiEditorDeleteCharForward,
            TuiEditorDeleteWordBackward,
            TuiEditorDeleteWordForward,
            TuiEditorDeleteToLineStart,
            TuiEditorDeleteToLineEnd,
            TuiEditorYank,
            TuiEditorYankPop,
            TuiEditorCursorLeft,
            TuiEditorCursorRight,
            TuiEditorCursorLineStart,
            TuiEditorCursorLineEnd,
            TuiEditorCursorWordLeft,
            TuiEditorCursorWordRight,
        ],
    },
    Surface {
        name: "scoped models",
        contexts: &[
            Context::App,
            Context::ScopedModels,
            Context::ModelSelector,
            Context::Select,
            Context::Editor,
            Context::Input,
        ],
        order: &[
            AppSuspend,
            TuiSelectUp,
            TuiSelectDown,
            TuiSelectPageUp,
            TuiSelectPageDown,
            TuiSelectConfirm,
            TuiSelectCancel,
            AppModelsEnableAll,
            AppModelsClearAll,
            AppModelsToggleProvider,
            AppModelsReorderUp,
            AppModelsReorderDown,
            AppModelsSave,
            // The search `Input`.
            TuiEditorUndo,
            TuiInputSubmit,
            TuiEditorDeleteCharBackward,
            TuiEditorDeleteCharForward,
            TuiEditorDeleteWordBackward,
            TuiEditorDeleteWordForward,
            TuiEditorDeleteToLineStart,
            TuiEditorDeleteToLineEnd,
            TuiEditorYank,
            TuiEditorYankPop,
            TuiEditorCursorLeft,
            TuiEditorCursorRight,
            TuiEditorCursorLineStart,
            TuiEditorCursorLineEnd,
            TuiEditorCursorWordLeft,
            TuiEditorCursorWordRight,
        ],
    },
    Surface {
        name: "settings",
        contexts: &[Context::App, Context::Select],
        order: &[
            AppSuspend,
            TuiSelectUp,
            TuiSelectDown,
            TuiSelectPageUp,
            TuiSelectPageDown,
            TuiSelectConfirm,
            TuiSelectCancel,
        ],
    },
    Surface {
        name: "agent panel",
        contexts: &[Context::App, Context::AgentPanel, Context::Select],
        order: &[
            AppSuspend,
            TuiSelectCancel,
            AppClear,
            AppThinkingCycle,
            AppModelCycleForward,
            AppModelCycleBackward,
            AppModelSelect,
            AppToolsExpand,
            AppThinkingToggle,
            AppEditorExternal,
            AppMessageCopy,
            AppMessageDequeue,
            AppSessionNew,
            AppSessionTree,
            AppSessionFork,
            AppSessionResume,
            AppAgentsFocus,
            AppItemsInspect,
            AppAgentsApproval,
        ],
    },
];

/// The pairs of actions whose default keys overlap on a surface on some platform. The
/// defaults share these keys on purpose (state decides which action runs), so they never
/// warn on a platform where the defaults share them ([`allowed`]). `ALLOWED` is checked
/// against the defaults by a test; each pair is in [`Action`] order.
pub(crate) const ALLOWED: &[(Action, Action)] = &[
    (TuiEditorCursorUp, TuiSelectUp),
    (TuiEditorCursorDown, TuiSelectDown),
    (TuiEditorCursorDown, AppAgentsFocus),
    // On WSL, where Pi's Windows keys make search ctrl+f.
    (TuiEditorCursorRight, TuiAltScreenSearch),
    (TuiEditorCursorLineStart, AppModelsEnableAll),
    (TuiEditorPageUp, TuiSelectPageUp),
    (TuiEditorPageUp, TuiAltScreenPageUp),
    (TuiEditorPageDown, TuiSelectPageDown),
    (TuiEditorPageDown, TuiAltScreenPageDown),
    (TuiEditorDeleteCharForward, AppExit),
    (TuiEditorDeleteCharForward, AppSessionDelete),
    // A legacy line feed (ctrl+j) is also enter.
    (TuiInputNewLine, TuiInputSubmit),
    (TuiInputNewLine, TuiSelectConfirm),
    (TuiInputSubmit, TuiSelectConfirm),
    (TuiInputSubmit, TuiAltScreenSearchNext),
    (TuiInputCopy, TuiSelectCancel),
    (TuiInputCopy, AppClear),
    (TuiSelectDown, AppAgentsFocus),
    (TuiSelectPageUp, TuiAltScreenPageUp),
    (TuiSelectPageDown, TuiAltScreenPageDown),
    (TuiSelectCancel, TuiAltScreenSearchClose),
    (TuiSelectCancel, AppInterrupt),
    (TuiSelectCancel, AppClear),
    (AppThinkingSave, AppModelsSave),
];

/// Whether a listed pair's default keys overlap on the platform of `defaults`. A pair whose
/// defaults share a key only on another platform still warns here, since a press is lost.
fn allowed(defaults: &Keymap, a: Action, b: Action) -> bool {
    ALLOWED.contains(&(a.min(b), a.max(b))) && share_a_key(defaults, a, b)
}

/// Whether some key press matches a key of each action.
fn share_a_key(keymap: &Keymap, a: Action, b: Action) -> bool {
    let platform = keymap.platform();
    keymap.keys(a).iter().any(|first| {
        keymap
            .keys(b)
            .iter()
            .any(|second| first.overlaps(second, &platform))
    })
}

/// One line per key two actions on the same surface claim, when the user's file set at least
/// one of them and the defaults do not already share it:
/// `ctrl+l: app.session.new and app.model.select both apply in the chat editor; app.model.select runs first`.
/// Each pair and key is reported once, for the first surface where they meet.
pub(crate) fn conflicts(keymap: &Keymap) -> Vec<String> {
    let platform = keymap.platform();
    let defaults = Keymap::defaults(platform);
    let mut reported: Vec<(Action, Action, &str)> = Vec::new();
    let mut lines = Vec::new();
    for surface in SURFACES {
        for (index, &winner) in surface.order.iter().enumerate() {
            for &loser in &surface.order[index + 1..] {
                let loser_configured = keymap.configured(loser);
                if !(keymap.configured(winner) || loser_configured)
                    || allowed(&defaults, winner, loser)
                {
                    continue;
                }
                for first in keymap.keys(winner) {
                    for second in keymap.keys(loser) {
                        if !first.overlaps(second, &platform) {
                            continue;
                        }
                        // Name the key as the user's file spells it.
                        let key = if loser_configured { second } else { first }.raw();
                        let pair = (winner.min(loser), winner.max(loser), key);
                        if reported.contains(&pair) {
                            continue;
                        }
                        reported.push(pair);
                        lines.push(format!(
                            "{key}: {} and {} both apply in the {}; {} runs first",
                            loser.id(),
                            winner.id(),
                            surface.name,
                            winner.id(),
                        ));
                    }
                }
            }
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::{KeyId, Platform};
    use std::collections::BTreeSet;

    fn platforms() -> [Platform; 4] {
        [
            Platform::default(),
            Platform {
                darwin: true,
                ..Platform::default()
            },
            Platform {
                wsl: true,
                ..Platform::default()
            },
            Platform {
                wsl: true,
                windows_terminal: true,
                ..Platform::default()
            },
        ]
    }

    fn keymap(platform: Platform, overrides: &[(Action, &[&str])]) -> Keymap {
        Keymap::new(
            platform,
            overrides
                .iter()
                .map(|(action, keys)| {
                    let keys = keys.iter().map(|key| KeyId::parse(key).unwrap()).collect();
                    (*action, keys)
                })
                .collect(),
        )
    }

    #[test]
    fn surfaces_list_each_action_once_in_its_context() {
        let mut covered: BTreeSet<&Action> = BTreeSet::new();
        for surface in SURFACES {
            let mut seen = BTreeSet::new();
            for action in surface.order {
                assert!(
                    seen.insert(action),
                    "{} twice in the {}",
                    action.id(),
                    surface.name
                );
                assert!(
                    surface.contexts.contains(&action.info().context),
                    "{} in the {}",
                    action.id(),
                    surface.name
                );
            }
            assert_eq!(surface.order.first(), Some(&AppSuspend), "{}", surface.name);
            covered.extend(seen);
        }
        let missing: Vec<_> = Action::ALL
            .iter()
            .filter(|action| !covered.contains(action))
            .map(|action| action.id())
            .collect();
        assert!(missing.is_empty(), "{missing:?}");
    }

    #[test]
    fn allowed_pairs_are_the_overlaps_in_the_defaults() {
        let mut overlaps = BTreeSet::new();
        for platform in platforms() {
            let keymap = Keymap::defaults(platform);
            for surface in SURFACES {
                for (index, &a) in surface.order.iter().enumerate() {
                    for &b in &surface.order[index + 1..] {
                        if share_a_key(&keymap, a, b) {
                            overlaps.insert((a.min(b), a.max(b)));
                        }
                    }
                }
            }
        }
        let listed: BTreeSet<_> = ALLOWED.iter().copied().collect();
        assert_eq!(listed.len(), ALLOWED.len(), "ALLOWED repeats a pair");
        assert!(
            listed == overlaps,
            "ALLOWED should be:\n{}",
            overlaps
                .iter()
                .map(|(a, b)| format!("    ({a:?}, {b:?}),\n"))
                .collect::<String>()
        );
    }

    #[test]
    fn the_defaults_never_conflict() {
        for platform in platforms() {
            assert_eq!(conflicts(&Keymap::defaults(platform)), Vec::<String>::new());
            // Writing out every default changes nothing.
            let every: Vec<_> = Action::ALL
                .iter()
                .map(|action| (*action, action.default_keys(platform)))
                .collect();
            assert_eq!(conflicts(&keymap(platform, &every)), Vec::<String>::new());
        }
    }

    #[test]
    fn a_user_key_that_loses_a_press_names_the_winner() {
        assert_eq!(
            conflicts(&keymap(
                Platform::default(),
                &[(AppSessionNew, &["ctrl+l"])]
            )),
            [
                "ctrl+l: app.session.new and app.model.select both apply in the chat editor; \
                 app.model.select runs first"
            ]
        );
        // The configured action can be the winner, and a legacy spelling counts.
        assert_eq!(
            conflicts(&keymap(
                Platform::default(),
                &[(AppModelSelect, &["ctrl+i"])]
            )),
            [
                "ctrl+i: tui.input.tab and app.model.select both apply in the chat editor; \
                 app.model.select runs first"
            ]
        );
        // Both configured, on several surfaces: reported once, where they first meet.
        assert_eq!(
            conflicts(&keymap(
                Platform::default(),
                &[
                    (TuiEditorYank, &["ctrl+q"]),
                    (TuiEditorDeleteCharBackward, &["backspace", "ctrl+q"]),
                ]
            )),
            [
                "ctrl+q: tui.editor.yank and tui.editor.deleteCharBackward both apply in the \
                 chat editor; tui.editor.deleteCharBackward runs first"
            ]
        );
    }

    #[test]
    fn keys_on_different_surfaces_never_conflict() {
        for (action, key) in [
            // ctrl+l is app.model.select in the chat editor and a tree filter in the tree.
            (AppSessionToggleSort, "ctrl+l"),
            // ctrl+t is app.thinking.toggle in the chat editor.
            (AppModelsEnableAll, "ctrl+t"),
            (AppTreeEditLabel, "ctrl+g"),
        ] {
            assert_eq!(
                conflicts(&keymap(Platform::default(), &[(action, &[key])])),
                Vec::<String>::new(),
                "{}",
                action.id()
            );
        }
    }

    #[test]
    fn a_pair_is_allowed_only_where_the_defaults_share_a_key() {
        // Search is ctrl+f only on WSL, where it shares the key with cursorRight by default.
        let [linux, darwin, wsl, windows_terminal] = platforms();
        for platform in [linux, darwin] {
            assert_eq!(
                conflicts(&keymap(platform, &[(TuiAltScreenSearch, &["ctrl+f"])])),
                [
                    "ctrl+f: tui.editor.cursorRight and tui.altScreen.search both apply in the \
                     chat editor; tui.altScreen.search runs first"
                ],
                "{platform:?}"
            );
        }
        for platform in [wsl, windows_terminal] {
            assert_eq!(
                conflicts(&keymap(platform, &[(TuiAltScreenSearch, &["ctrl+f"])])),
                Vec::<String>::new(),
                "{platform:?}"
            );
        }
    }

    #[test]
    fn allowed_pairs_stay_quiet_when_configured() {
        // The defaults already share escape between app.interrupt and tui.select.cancel.
        assert_eq!(
            conflicts(&keymap(
                Platform::default(),
                &[(AppInterrupt, &["escape", "alt+c"])]
            )),
            Vec::<String>::new()
        );
    }
}
