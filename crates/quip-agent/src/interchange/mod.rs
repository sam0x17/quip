//! Moving conversations between Quip, Claude Code and Codex: importing their
//! transcripts as prepared Quip nodes, fitting a conversation into a
//! destination's context window, and exporting a chat for either tool.
//!
//! - [`import`] converts what `quip_external_session` read into prepared
//!   nodes with boundary notices and paired tool calls.
//! - [`ir`] derives turns from Quip nodes for planning.
//! - [`plan`] picks which turns a destination receives and how.
//! - [`extractive`] writes the deterministic summary block.
//! - [`fit`] renders a plan for a Quip chat as one checkpoint.
//! - [`export`] renders a plan as a Claude Code session's or Codex rollout's
//!   writer entries.
//! - [`ledger`] maps a prepared import to import-ledger entries and finding
//!   counts.

pub mod export;
pub mod extractive;
pub mod fit;
pub mod import;
pub mod ir;
pub mod ledger;
pub mod plan;
