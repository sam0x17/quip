//! The claude-session transport (`claude-cli-transport.md`, CT): one
//! throwaway `claude -p` per model request, resuming a temporary session
//! file that holds Quip's projected history, so that Claude Code supplies
//! its login and its HTTP client and nothing else.
//!
//! This part runs the process and leaves nothing behind (milestone T1,
//! first half):
//!
//! - **Directories** ([`ClaudeSessionHost`], [`StepDir`]): an owner-only
//!   step directory per request under `$QUIP_STATE/claude-session/run/`,
//!   holding the session, Quip's system prompt, the settings overlay and the
//!   child's `pid` record, and a short owner-only scratch directory under
//!   `/tmp/quip-cs-<uid>/` for Claude Code's `CLAUDE_CODE_TMPDIR`, whose
//!   messaging socket must fit a Unix socket path; the shared, empty
//!   neutral working directory; the isolated profile's config dir; and a
//!   calibration run's fresh `HOME` and config dir.
//! - **Command** ([`args`], [`environment`], [`control_variables`],
//!   [`Overlay`]): the fixed flag set with nothing secret or large on it,
//!   and the environment of each profile ([`Profile`]) without the
//!   variables of an enclosing Claude Code session ([`REMOVED_VARIABLES`]).
//! - **Process** ([`StepProcess`]): `claude` in its own process group,
//!   stdout read line by line under the startup and idle watchdogs and the
//!   size caps, the group killed with `SIGKILL` on a cancel, a watchdog or a
//!   cap, and again before the leader is reaped; its peak memory.
//! - **Sweep** ([`sweep()`]): at start, the children, step directories and
//!   scratch directories of a daemon that ended without cleaning up.
//!
//! The request runs through it (milestone T1, second half):
//!
//! - **Encoding** ([`encode()`]): the request as the step's session file,
//!   system prompt, tools and final user message, from the direct path's
//!   projection.
//! - **Protocol** ([`protocol`]): the `initialize` and user frames on stdin,
//!   Quip's in-process MCP server, which lists the request's tools and
//!   answers no `tools/call`, the `can_use_tool` denial and the stdout
//!   frames.
//! - **Stream** ([`ClaudeSessionStream`]): each `stream_event` through the
//!   direct path's SSE mapper, the asks held until `message_stop` and then
//!   denied with `interrupt`, the post-stop grace, the hard stops, the
//!   second-request guard, and the watchdog and cap failures as model
//!   errors.
//! - **Provider** ([`ClaudeSessionProvider`]): `ModelProvider::ClaudeSession`.
//!
//! Nothing routes to it yet: selection, its notice and settings are
//! milestone T3; the projection profile, calibration, the audit and the
//! rest of the error mapping are T2.

mod audit;
mod command;
mod context;
mod encode;
mod errors;
pub mod loopback;
mod process;
pub mod protocol;
mod provider;
mod step;
mod stream;
mod sweep;

pub use audit::{
    AuditReport, Expectations, Finding, RESEND_LINE, Records, RequestRecord, STRIP_LINE, Verdict,
    audit, digest, scan_debug_log,
};
pub use command::{
    Audit, CALIBRATION_API_KEY, CALIBRATION_KEPT, Controls, MCP_CONFIG, MCP_SERVER, Overlay,
    Profile, REMOVED_PREFIXES, REMOVED_VARIABLES, StepArgs, args, control_variables, environment,
    is_removed,
};
pub use context::{
    HOST_TEXT, PINNED_KINDS, Templates, lines_text, pinned_lines, pinned_message_text, utc_date,
};
pub use encode::{Encoded, SessionPlan, encode};
pub use errors::{RATE_LIMIT_FLOOR_MS, SIGNED_OUT};
pub use process::{
    BUSY_RETRY, EXIT_GRACE, IDLE_LIMIT, KillReason, Launch, LaunchError, Limits, MAX_LINE,
    MAX_OUTPUT, MAX_STDERR, RSS_INTERVAL, STARTUP_LIMIT, StepCommand, StepError, StepExit,
    StepProcess, find_claude,
};
pub use protocol::RateLimitInfo;
pub use provider::{ClaudeSessionProvider, ClaudeSessionSettings};
pub use step::{
    CALIBRATION_PREFIX, CONFIG_DIR, CWD_DIR, CalibrationDirs, ClaudeSessionHost, DEBUG_FILE,
    LOCK_SUFFIX, MAX_SOCKET_PATH, OVERLAY_FILE, PID_FILE, RUN_DIR, SCRATCH_PREFIX, SESSION_DIR,
    STATE_DIR, STEP_PREFIX, SYSTEM_FILE, StepDir, default_scratch_root, socket_path_len,
};
pub use stream::{ClaudeSessionStream, Drift, ExitReport, POST_STOP_GRACE, StepReport, step_error};
pub use sweep::{KEPT_BACKUPS, SweepReport, has_leftovers, sweep, sweep_with_scratch};
