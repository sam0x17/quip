//! The claude-session transport (`claude-cli-transport.md`, CT): one
//! throwaway `claude -p` per model request, resuming a temporary session
//! file that holds Quip's projected history, so that Claude Code supplies
//! its login and its HTTP client and nothing else.
//!
//! This part builds what a step runs (milestone T1, first half):
//!
//! - **Command** ([`args`], [`environment`], [`control_variables`],
//!   [`Overlay`]): the fixed flag set with nothing secret or large on it,
//!   and the environment of each profile ([`Profile`]) without the
//!   variables of an enclosing Claude Code session ([`REMOVED_VARIABLES`]).
//!
//! The stream-json and control protocol, the per-event SSE mapping, the
//! tool-call return and `ModelProvider::ClaudeSession` are the second half
//! of milestone T1; the projection, calibration and audit are T2.

mod command;

pub use command::{
    Audit, CALIBRATION_API_KEY, CALIBRATION_KEPT, Controls, MCP_CONFIG, MCP_SERVER, Overlay,
    Profile, REMOVED_PREFIXES, REMOVED_VARIABLES, StepArgs, args, control_variables, environment,
    is_removed,
};
