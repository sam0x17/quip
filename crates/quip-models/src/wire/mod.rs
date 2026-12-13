//! The hosted providers' wire formats, each over the shared HTTP layer in
//! [`crate::external::http`].

pub mod anthropic;
pub mod claude_session;
pub mod codex_pipe;
pub mod common;
pub mod ids;
pub mod responses;
pub mod seals;
pub mod stream;
pub mod tools;
