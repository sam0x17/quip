//! Fake servers, failure injection and shared fixtures for Quip's own tests.
#![doc = include_str!("../README.md")]

pub mod bounded;
pub mod canary;
#[cfg(feature = "runtime")]
pub mod daemon;
pub mod dirs;
pub mod extension;
pub mod fault;
pub mod fixture_bin;
pub mod http;
#[cfg(feature = "journal")]
pub mod journal;
pub mod ledger;
pub mod mcp;
pub mod oracle;
#[cfg(feature = "tools")]
pub mod pid;
pub mod process;
#[cfg(feature = "process-daemon")]
pub mod process_daemon;
pub mod provider;
#[cfg(feature = "pty")]
pub mod pty;
pub mod pty_exec;
pub mod rpc_fixture;
pub mod script;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod small_volume;
pub mod sse;
#[cfg(feature = "store")]
pub mod store_oracle;
