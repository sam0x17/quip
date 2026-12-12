//! Token counters shared by conversation fitting and external providers.
//!
//! Every counter starts from the bytes the executor's estimate renders for a
//! message ([`crate::compaction::message_bytes`]), so the same history costs
//! the same everywhere it is measured:
//!
//! - [`TokenCounter::QuipConservative`] is `bytes + ceil(bytes / 8)` per
//!   message, identical to [`crate::compaction::estimate_messages`].
//!   [`TokenCounter::QuipExact`] plans with the same estimate; the exact count
//!   needs the engine and is checked by the caller.
//! - [`TokenCounter::ClaudeEstimate`] is `ceil(bytes / 2.8 × 1.10)` and
//!   [`TokenCounter::OpenAiEstimate`] is `ceil(bytes / 3.0 × 1.10)`, computed
//!   in integers as `ceil(bytes × 11 / 28)` and `ceil(bytes × 11 / 30)`, plus
//!   framing: [`MESSAGE_FRAMING_TOKENS`] per message and
//!   [`TOOL_BLOCK_FRAMING_TOKENS`] per structured tool block.

use crate::compaction::message_bytes;
use quip_types::{ContentBlock, Message, Role, TokenCounter};

/// Framing an external destination adds per message.
pub const MESSAGE_FRAMING_TOKENS: u64 = 8;

/// Framing an external destination adds per tool call or tool result.
pub const TOOL_BLOCK_FRAMING_TOKENS: u64 = 24;

/// Tokens for `bytes` of rendered text, without framing.
pub fn count_bytes(counter: TokenCounter, bytes: u64) -> u64 {
    match counter {
        TokenCounter::QuipExact | TokenCounter::QuipConservative => {
            bytes.saturating_add(bytes.div_ceil(8))
        }
        TokenCounter::ClaudeEstimate => ceil_ratio(bytes, 11, 28),
        TokenCounter::OpenAiEstimate => ceil_ratio(bytes, 11, 30),
    }
}

/// Tokens for a piece of text, without framing.
pub fn count_text(counter: TokenCounter, text: &str) -> u64 {
    count_bytes(counter, text.len() as u64)
}

/// Framing for `messages` messages holding `tool_blocks` tool calls and
/// results. Quip's own rendering already includes its framing.
pub fn framing(counter: TokenCounter, messages: u64, tool_blocks: u64) -> u64 {
    match counter {
        TokenCounter::QuipExact | TokenCounter::QuipConservative => 0,
        TokenCounter::ClaudeEstimate | TokenCounter::OpenAiEstimate => messages
            .saturating_mul(MESSAGE_FRAMING_TOKENS)
            .saturating_add(tool_blocks.saturating_mul(TOOL_BLOCK_FRAMING_TOKENS)),
    }
}

/// Tokens for one message, framing included.
pub fn count_message(counter: TokenCounter, message: &Message) -> u64 {
    let tool_blocks = message
        .content
        .iter()
        .filter(|block| matches!(block, ContentBlock::ToolCall { .. }))
        .count() as u64
        + u64::from(message.role == Role::Tool);
    count_bytes(counter, message_bytes(message, true)).saturating_add(framing(
        counter,
        1,
        tool_blocks,
    ))
}

/// Tokens for messages, each counted and rounded on its own.
pub fn count_messages(counter: TokenCounter, messages: &[Message]) -> u64 {
    messages
        .iter()
        .map(|message| count_message(counter, message))
        .fold(0_u64, u64::saturating_add)
}

fn ceil_ratio(bytes: u64, numerator: u64, denominator: u64) -> u64 {
    let product = u128::from(bytes) * u128::from(numerator);
    u64::try_from(product.div_ceil(u128::from(denominator))).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compaction::estimate_messages;

    #[test]
    fn counters_match_fixed_byte_counts() {
        let cases = [
            (0, [0, 0, 0]),
            (1, [2, 1, 1]),
            (8, [9, 4, 3]),
            (28, [32, 11, 11]),
            (30, [34, 12, 11]),
            (1_000, [1_125, 393, 367]),
            (1_000_000, [1_125_000, 392_858, 366_667]),
        ];
        for (bytes, [quip, claude, openai]) in cases {
            assert_eq!(count_bytes(TokenCounter::QuipConservative, bytes), quip);
            assert_eq!(count_bytes(TokenCounter::QuipExact, bytes), quip);
            assert_eq!(count_bytes(TokenCounter::ClaudeEstimate, bytes), claude);
            assert_eq!(count_bytes(TokenCounter::OpenAiEstimate, bytes), openai);
        }
        // Large inputs neither overflow nor wrap.
        assert_eq!(
            count_bytes(TokenCounter::QuipConservative, u64::MAX),
            u64::MAX
        );
        assert!(count_bytes(TokenCounter::ClaudeEstimate, u64::MAX) > u64::MAX / 3);
    }

    #[test]
    fn framing_costs_apply_to_external_counters_only() {
        assert_eq!(framing(TokenCounter::ClaudeEstimate, 3, 2), 3 * 8 + 2 * 24);
        assert_eq!(framing(TokenCounter::OpenAiEstimate, 1, 0), 8);
        assert_eq!(framing(TokenCounter::QuipConservative, 3, 2), 0);
        let call = Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolCall {
                call_id: "imp_1".into(),
                name: "Read".into(),
                arguments: serde_json::json!({"path": "a"}),
                item: None,
            }],
            tool_call_id: None,
            model: None,
            usage: None,
        };
        let mut result = Message::text(Role::Tool, "contents");
        result.tool_call_id = Some("imp_1".into());
        let bytes = |message: &Message| message_bytes(message, true);
        assert_eq!(
            count_message(TokenCounter::ClaudeEstimate, &call),
            count_bytes(TokenCounter::ClaudeEstimate, bytes(&call)) + 8 + 24
        );
        assert_eq!(
            count_message(TokenCounter::OpenAiEstimate, &result),
            count_bytes(TokenCounter::OpenAiEstimate, bytes(&result)) + 8 + 24
        );
        // The conservative counter is the executor's estimate exactly.
        let messages = [call, result, Message::text(Role::User, "ünïcode")];
        assert_eq!(
            count_messages(TokenCounter::QuipConservative, &messages),
            estimate_messages(&messages).tokens
        );
    }
}
