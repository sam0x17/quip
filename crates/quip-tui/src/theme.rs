//! Pi-compatible color themes: Pi's theme color grammar and theme settings (see the crate's
//! PI-LICENSE).
//!
//! Themes belong to the client. Nothing here crosses IPC or reaches the daemon.

// The theme controller wires these readers into the running client.
#![allow(dead_code)]

pub(crate) mod color;
pub(crate) mod setting;

#[cfg(test)]
mod oracle;

/// The background a theme is designed for, or the terminal's own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Appearance {
    Dark,
    Light,
}

/// JavaScript's `\s` and `String.prototype.trim` set: Unicode `Zs`, the ASCII controls TAB, LF,
/// VT, FF and CR, the line and paragraph separators, and the byte order mark. Unlike Rust's
/// `char::is_whitespace`, it excludes NEL (U+0085).
pub(crate) fn is_js_space(ch: char) -> bool {
    const OTHERS: [char; 9] = [
        ' ', '\u{a0}', '\u{1680}', '\u{2028}', '\u{2029}', '\u{202f}', '\u{205f}', '\u{3000}',
        '\u{feff}',
    ];
    ('\t'..='\r').contains(&ch) || ('\u{2000}'..='\u{200a}').contains(&ch) || OTHERS.contains(&ch)
}

/// JavaScript's `String.prototype.trim`.
pub(crate) fn js_trim(text: &str) -> &str {
    text.trim_matches(is_js_space)
}
