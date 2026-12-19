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
//! Before injecting, a step fits images to the detail Codex gives the model,
//! original detail for a model with its unified image budget, and refuses an
//! unpaired call or output ([`fit_images`], [`ImageDetail`], [`check_pairs`]).
//! Codex's echoes of a fresh thread's scaffold, which only a model on the
//! Responses Lite shape has ([`tools_in_history`]), and of every injected item
//! are audited before `turn/start`, without the history metadata Codex stamps
//! on each ([`audit()`], CP §12.1), and its records of answered calls after the
//! fact. Turn errors map onto EP's classes ([`turn_error`]); Codex's first
//! visible retry fails the step and interrupts the turn, and a bad request
//! about replayed reasoning is retried once without seals. What Quip's replay
//! of a response would change is kept as a replay record for this endpoint and
//! model (CP §6.3). The version policy refuses a Codex older than
//! [`MIN_CODEX_PIPE`], runs a tested one, and calibrates any other once against
//! a private app-server with a [`Loopback`] upstream before it runs
//! ([`calibrate()`], [`CalibrationStore`], CP §12.2-§12.3). A calibration that
//! fails for its surroundings ([`environmental`]) keeps no record and runs
//! again after a backoff, and [`CodexPipe::recalibrate`] forgets a version's
//! records. A Codex that refuses raw events runs on the degrade path only on a
//! version whose calibration allowed it (CP §12.4). Each notice is handed out
//! once ([`CodexPipe::take_notices`]). The pipe keeps the login
//! `account/read` reported per connection ([`CodexPipe::account`]) until
//! Codex says it changed or a step is unauthorized, and the plan usage Codex
//! reports ([`CodexPipe::plan_usage`]). Selection, the notices' delivery and
//! the surfaces are in `quip-runtime` (CP §3, milestone C3).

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

pub use audit::{
    AGENTS_PREFIX, HISTORY_METADATA, Scaffold, audit, check_item, tools_in_history, without_ids,
};
pub use calibrate::{
    CALIBRATION_DIR, CALIBRATION_LIMIT, CalibrationRecord, CalibrationStore, CalibrationTarget,
    CodexBinary, MIN_CODEX_PIPE, TESTED_CODEX_PIPE, calibrate, environmental, find_binary, tested,
    too_old,
};
pub use catalog::{
    CATALOG_RETENTION, CatalogFile, PURE_CONTEXT_WINDOW, PURE_TRUNCATION_BYTES, PureCatalog,
    pure_entry,
};
pub use encode::{ImageDetail, ImageFacts, ImageFormat, JPEG_QUALITY, check_pairs, fit_images};
pub use errors::{LOGIN, LOGIN_MESSAGE, RATE_LIMIT_FLOOR_MS, retried_error, turn_error};
pub use lease::{LEASE_DIR, LeaseRecord, has_leftovers};
pub use loopback::{Loopback, MAX_REQUESTS, Reply};
pub use pipe::{
    CALIBRATION_FAILED, CALIBRATION_UNFINISHED, CodexPipe, DaemonPresence, PipeNotice, PlanUsage,
    SweepReport, VERSION_BLOCKED,
};
pub use project::{
    CHUNK_BYTES, INJECT_ENVELOPE_BYTES, ITEM_TOO_LARGE, MAX_ITEM_BYTES, Projected, check_items,
    chunk, history_name, limits_for, measure, project, project_response,
};
pub use provider::{
    BUILT_IN_PROVIDERS, CodexPipeProvider, CodexPipeSettings, ECHO_WAIT, Expected,
    GLOBAL_INSTRUCTIONS, check_started,
};
pub use quip_codex_pipe::{
    AccountKind, AccountSummary, Error as PipeError, ServerInfo, ServiceTier, addressable,
};
pub use session::{
    CALIBRATION_RETRY, CALIBRATION_RETRY_MAX, CANCEL_WAIT, CONNECTION_IDLE, IDLE_TTL,
    MAX_LIVE_THREADS, PipeOptions, RPC_WATCHDOG,
};
pub use stream::{
    CodexPipeStream, ECHO_TURN_PREFIX, HeldCall, PURITY, SETTLE, ThreadUse, foreign_name,
    is_echo_turn,
};
