//! The upstream theme tokens (`theme-tokens.js`), in the order theme files and the upstream schema use.

use crate::palette;
use Slot::{Background as Bg, Foreground as Fg};

/// Whether a token colors text or the cells behind it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Slot {
    Foreground,
    Background,
}

#[derive(Debug)]
pub(crate) struct Token {
    pub(crate) name: &'static str,
    pub(crate) slot: Slot,
    /// The token whose color an omitted optional token takes. Required tokens have none.
    pub(crate) fallback: Option<&'static str>,
    /// The upstream description of the token, checked against upstream's.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) description: &'static str,
}

impl Token {
    /// The token's slot in a [`palette::StyleTable`].
    pub(crate) fn role(&self) -> usize {
        palette::role_index(self.name)
            .unwrap_or_else(|| panic!("theme token {} has no palette role", self.name))
    }
}

pub(crate) const TOKEN_COUNT: usize = 56;

const fn token(name: &'static str, slot: Slot, description: &'static str) -> Token {
    Token {
        name,
        slot,
        fallback: None,
        description,
    }
}

const fn optional(
    name: &'static str,
    slot: Slot,
    fallback: &'static str,
    description: &'static str,
) -> Token {
    Token {
        name,
        slot,
        fallback: Some(fallback),
        description,
    }
}

pub(crate) static TOKENS: [Token; TOKEN_COUNT] = [
    token(
        "accent",
        Fg,
        "Primary accent color (logo, selected items, cursor)",
    ),
    token("border", Fg, "Normal borders"),
    token("borderAccent", Fg, "Highlighted borders"),
    token("borderMuted", Fg, "Subtle borders"),
    token("success", Fg, "Success states"),
    token("error", Fg, "Error states"),
    token("warning", Fg, "Warning states"),
    token("muted", Fg, "Secondary/dimmed text"),
    token("dim", Fg, "Very dimmed text (more subtle than muted)"),
    token("text", Fg, "Default text color (usually empty string)"),
    token("thinkingText", Fg, "Thinking block text color"),
    optional(
        "scrollbarTrack",
        Fg,
        "muted",
        "Fullscreen scrollbar track foreground (falls back to muted when omitted)",
    ),
    optional(
        "scrollbarThumb",
        Fg,
        "text",
        "Fullscreen scrollbar thumb foreground (falls back to text when omitted)",
    ),
    token("selectedBg", Bg, "Selected item background"),
    optional(
        "searchMatchBg",
        Bg,
        "selectedBg",
        "Transcript search match background and current-match text (falls back to selectedBg when omitted)",
    ),
    optional(
        "searchMatchText",
        Fg,
        "text",
        "Transcript search match text and current-match background (falls back to text when omitted)",
    ),
    token("userMessageBg", Bg, "User message background"),
    token("userMessageText", Fg, "User message text color"),
    token(
        "customMessageBg",
        Bg,
        "Custom message background (hook-injected messages)",
    ),
    token("customMessageText", Fg, "Custom message text color"),
    token("customMessageLabel", Fg, "Custom message type label color"),
    token("toolPendingBg", Bg, "Tool execution box (pending state)"),
    token("toolSuccessBg", Bg, "Tool execution box (success state)"),
    token("toolErrorBg", Bg, "Tool execution box (error state)"),
    token("toolTitle", Fg, "Tool execution box title color"),
    token("toolOutput", Fg, "Tool execution box output text color"),
    token("mdHeading", Fg, "Markdown heading text"),
    token("mdLink", Fg, "Markdown link text"),
    token("mdLinkUrl", Fg, "Markdown link URL"),
    token("mdCode", Fg, "Markdown inline code"),
    token("mdCodeBlock", Fg, "Markdown code block content"),
    token("mdCodeBlockBorder", Fg, "Markdown code block fences"),
    token("mdQuote", Fg, "Markdown blockquote text"),
    token("mdQuoteBorder", Fg, "Markdown blockquote border"),
    token("mdHr", Fg, "Markdown horizontal rule"),
    token("mdListBullet", Fg, "Markdown list bullets/numbers"),
    token("toolDiffAdded", Fg, "Added lines in tool diffs"),
    token("toolDiffRemoved", Fg, "Removed lines in tool diffs"),
    token("toolDiffContext", Fg, "Context lines in tool diffs"),
    token("syntaxComment", Fg, "Syntax highlighting: comments"),
    token("syntaxKeyword", Fg, "Syntax highlighting: keywords"),
    token("syntaxFunction", Fg, "Syntax highlighting: function names"),
    token("syntaxVariable", Fg, "Syntax highlighting: variable names"),
    token("syntaxString", Fg, "Syntax highlighting: string literals"),
    token("syntaxNumber", Fg, "Syntax highlighting: number literals"),
    token("syntaxType", Fg, "Syntax highlighting: type names"),
    token("syntaxOperator", Fg, "Syntax highlighting: operators"),
    token("syntaxPunctuation", Fg, "Syntax highlighting: punctuation"),
    token("thinkingOff", Fg, "Thinking level border: off"),
    token("thinkingMinimal", Fg, "Thinking level border: minimal"),
    token("thinkingLow", Fg, "Thinking level border: low"),
    token("thinkingMedium", Fg, "Thinking level border: medium"),
    token("thinkingHigh", Fg, "Thinking level border: high"),
    token("thinkingXhigh", Fg, "Thinking level border: xhigh"),
    optional(
        "thinkingMax",
        Fg,
        "thinkingXhigh",
        "Thinking level border: max (falls back to thinkingXhigh when omitted)",
    ),
    token("bashMode", Fg, "Editor border color in bash mode"),
];

/// The position of a token in [`TOKENS`].
pub(crate) fn find(name: &str) -> Option<usize> {
    TOKENS.iter().position(|token| token.name == name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn every_token_has_its_own_palette_role_and_a_same_slot_fallback() {
        let roles: BTreeSet<_> = TOKENS.iter().map(Token::role).collect();
        assert_eq!(roles, (1..palette::ROLE_COUNT).collect());
        for token in &TOKENS {
            assert_eq!(
                find(token.name).map(|index| &TOKENS[index].name),
                Some(&token.name)
            );
            if let Some(fallback) = token.fallback {
                let fallback = &TOKENS[find(fallback).unwrap()];
                assert_eq!(fallback.slot, token.slot, "{}", token.name);
                assert_eq!(fallback.fallback, None, "{}", token.name);
            }
        }
    }
}
