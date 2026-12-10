//! Pure checks behind Quip's prompt-injection notices.
//!
//! [`scan()`] flags text in data that is addressed to the agent (role markers,
//! override phrases, imitated Quip notices, requests to conceal, invisible
//! Unicode). [`risk`] classifies a tool call into high-risk action classes
//! (credential reads, uploads, persistence and so on). Both are heuristics:
//! they are signals for the user's view and for evaluation, never a security
//! boundary, and an attacker who knows them can avoid them. They live here so
//! the agent, the terminal client and the evaluation harness share one
//! implementation without pulling in the agent.

pub mod risk;
pub mod scan;
pub mod shell;

pub use risk::{RiskClass, RiskFinding, classify};
pub use scan::{FlagKind, ScanResult, scan};
