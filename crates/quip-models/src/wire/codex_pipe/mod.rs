//! The codex-pipe transport (`codex-pipe-transport.md`, CP): model steps on
//! ephemeral threads in the user's own Codex app-server daemon, through the
//! `quip-codex-pipe` client, so that Codex supplies its login and HTTP client
//! and nothing else.
//!
//! Each step starts a fresh thread whose base instructions are Quip's system
//! prompt and whose only tools are Quip's, as the `quip` dynamic-tool
//! namespace, with the per-thread overrides that switch off every Codex
//! feature that adds content or runs anything, the pure catalog
//! ([`PureCatalog`]), no execution environment and a neutral working
//! directory. The history goes in as raw Responses items, in
//! `thread/inject_items` frames of at most 8 MiB; once Codex has echoed it,
//! with no MCP server starting for the thread meanwhile, `turn/start` with
//! empty input makes Codex send exactly one request. The response streams
//! back as `ModelEvent`s, mapped by the direct path's Responses mapper, and
//! the model's tool calls return to Quip's loop: their `item/tool/call`
//! requests are held, never answered, and the thread is released when the
//! step ends.
//!
//! This is milestone C1's first half: per-step threads (CP §5.5). Session
//! threads, cancel with its wait, watchdogs, leases and the sweep are the
//! second half; the projection profile, the error mapping, the echo audit
//! and calibration are C2's; selection and the surfaces C3's.

mod catalog;
mod project;
mod provider;
mod stream;

pub use catalog::{
    CatalogFile, PURE_CONTEXT_WINDOW, PURE_TRUNCATION_BYTES, PureCatalog, pure_entry,
};
pub use project::{
    CHUNK_BYTES, INJECT_ENVELOPE_BYTES, ITEM_TOO_LARGE, MAX_ITEM_BYTES, Projected, check_items,
    chunk, history_name, limits_for, measure, project,
};
pub use provider::{
    BUILT_IN_PROVIDERS, CodexPipe, CodexPipeProvider, CodexPipeSettings, ECHO_WAIT, Expected,
    GLOBAL_INSTRUCTIONS, check_started,
};
pub use quip_codex_pipe::ServiceTier;
pub use stream::{
    CodexPipeStream, ECHO_TURN_PREFIX, HeldCall, PURITY, SETTLE, foreign_name, is_echo_turn,
};
