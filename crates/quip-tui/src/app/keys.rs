//! The keys the upstream 1.8.0 hints name, with the upstream default bindings
//! (`dist/core/keybindings.js` and the upstream TUI's `keybindings.js`) and the
//! display form of `keyDisplayText` (`components/keybinding-hints.js`).
//! See ../UPSTREAM-LICENSE for the upstream MIT notice.
//!
//! Upstream builds these hints from its keybinding registry. Quip has no
//! configurable keys yet, so the defaults live here, one constant per upstream
//! keybinding ID, until the themes-keybindings registry replaces the table.

/// `app.thinking.cycle`: cycle the chat's thinking level.
pub(super) const THINKING_CYCLE: &[&str] = &["shift+tab"];
/// `app.thinking.save`: save the selected thinking level as the default.
pub(super) const THINKING_SAVE: &[&str] = &["ctrl+s"];
/// `tui.select.confirm`
pub(super) const SELECT_CONFIRM: &[&str] = &["enter"];
/// `tui.select.cancel`
pub(super) const SELECT_CANCEL: &[&str] = &["escape", "ctrl+c"];

/// The upstream `keyDisplayText`: the keys joined with `/`, each `+`-separated part
/// capitalized, with `alt` named `option` on macOS, as upstream names it on
/// darwin.
pub(super) fn display(keys: &[&str]) -> String {
    keys.iter()
        .map(|key| {
            key.split('+')
                .map(|part| {
                    let part = if cfg!(target_os = "macos") && part.eq_ignore_ascii_case("alt") {
                        "option"
                    } else {
                        part
                    };
                    let mut chars = part.chars();
                    chars.next().map_or_else(String::new, |first| {
                        first.to_uppercase().chain(chars).collect()
                    })
                })
                .collect::<Vec<_>>()
                .join("+")
        })
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_display_as_upstream_capitalizes_them() {
        assert_eq!(display(THINKING_CYCLE), "Shift+Tab");
        assert_eq!(display(THINKING_SAVE), "Ctrl+S");
        assert_eq!(display(SELECT_CONFIRM), "Enter");
        assert_eq!(display(SELECT_CANCEL), "Escape/Ctrl+C");
        // Upstream capitalizes only the first letter of each part.
        assert_eq!(display(&["pageUp"]), "PageUp");
        let option = if cfg!(target_os = "macos") {
            "Option+Enter"
        } else {
            "Alt+Enter"
        };
        assert_eq!(display(&["alt+enter"]), option);
        assert_eq!(display(&[]), "");
    }
}
