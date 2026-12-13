//! Fake servers, failure injection and shared fixtures for Quip's own tests.
#![doc = include_str!("../README.md")]

pub mod bounded;
pub mod canary;
pub mod dirs;
pub mod extension;
pub mod fault;
pub mod fixture_bin;
pub mod http;
pub mod ledger;
pub mod mcp;
pub mod oracle;
pub mod process;
pub mod provider;
#[cfg(feature = "pty")]
pub mod pty;
pub mod pty_exec;
pub mod rpc_fixture;
pub mod script;
pub mod sse;
