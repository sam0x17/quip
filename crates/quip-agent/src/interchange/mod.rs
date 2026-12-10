//! Moving conversations between Quip, Claude Code and Codex: importing their
//! transcripts as prepared Quip nodes, and fitting a conversation into a
//! destination's context window.
//!
//! - [`plan`] picks which turns a destination receives and how.
//! - [`extractive`] writes the deterministic summary block.

pub mod extractive;
pub mod plan;
