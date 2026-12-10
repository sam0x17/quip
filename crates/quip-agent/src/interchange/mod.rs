//! Moving conversations between Quip, Claude Code and Codex: importing their
//! transcripts as prepared Quip nodes, and fitting a conversation into a
//! destination's context window.
//!
//! - [`import`] converts what `quip_external_session` read into prepared
//!   nodes with boundary notices and paired tool calls.
//! - [`ir`] derives turns from Quip nodes for planning.
//! - [`plan`] picks which turns a destination receives and how.
//! - [`extractive`] writes the deterministic summary block.
//! - [`fit`] renders a plan for a Quip chat as one checkpoint.

pub mod extractive;
pub mod fit;
pub mod import;
pub mod ir;
pub mod plan;
