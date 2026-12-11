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
//! A chat keeps its thread between steps (CP §5): its next step continues
//! the thread when the history only grew and nothing else changed, by
//! injecting the new items and starting a turn, or by answering the held
//! calls, after injecting any message the user queued meanwhile. Anything
//! else releases the thread and starts a fresh one. A pipe keeps at most
//! [`MAX_LIVE_THREADS`] session threads, releases one unused for
//! [`IDLE_TTL`], and runs a step on a thread released when it ends when
//! session threads are off, the step has no chat key, or every live thread
//! is busy (CP §5.5). Each request to the daemon has a watchdog, and so has
//! the stream; a cancel interrupts the turn. Every live thread has a lease
//! in Quip's state directory, and the sweep releases the threads a crashed
//! Quip or a lost connection left behind (CP §14.2).
//!
//! This is milestone C1. The projection profile, the error mapping, the echo
//! audit and calibration are C2's; selection and the surfaces C3's.

mod audit;
mod calibrate;
mod catalog;
mod encode;
mod errors;
mod lease;
mod loopback;
mod pipe;
mod project;
mod provider;
mod replay;
mod session;
mod stream;

pub use audit::{AGENTS_PREFIX, Scaffold, audit, check_item};
pub use calibrate::{
    CALIBRATION_DIR, CALIBRATION_LIMIT, CalibrationRecord, CalibrationStore, CalibrationTarget,
    CodexBinary, MIN_CODEX_PIPE, TESTED_CODEX_PIPE, calibrate, find_binary, tested, too_old,
};
pub use catalog::{
    CatalogFile, PURE_CONTEXT_WINDOW, PURE_TRUNCATION_BYTES, PureCatalog, pure_entry,
};
pub use encode::{ImageFacts, ImageFormat, JPEG_QUALITY, check_pairs, fit_images};
pub use errors::{LOGIN, LOGIN_MESSAGE, RATE_LIMIT_FLOOR_MS, retried_error, turn_error};
pub use lease::{LEASE_DIR, LeaseRecord, has_leftovers};
pub use loopback::{Loopback, MAX_REQUESTS, Reply};
pub use pipe::{CALIBRATION_FAILED, CodexPipe, PipeNotice, SweepReport, VERSION_BLOCKED};
pub use project::{
    CHUNK_BYTES, INJECT_ENVELOPE_BYTES, ITEM_TOO_LARGE, MAX_ITEM_BYTES, Projected, check_items,
    chunk, history_name, limits_for, measure, project, project_response,
};
pub use provider::{
    BUILT_IN_PROVIDERS, CodexPipeProvider, CodexPipeSettings, ECHO_WAIT, Expected,
    GLOBAL_INSTRUCTIONS, check_started,
};
pub use quip_codex_pipe::ServiceTier;
pub use session::{
    CANCEL_WAIT, CONNECTION_IDLE, IDLE_TTL, MAX_LIVE_THREADS, PipeOptions, RPC_WATCHDOG,
};
pub use stream::{
    CodexPipeStream, ECHO_TURN_PREFIX, HeldCall, PURITY, SETTLE, ThreadUse, foreign_name,
    is_echo_turn,
};
