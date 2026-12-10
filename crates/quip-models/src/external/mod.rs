//! The external providers' HTTP plumbing (Claude and Codex over their public
//! APIs). This module starts with the test egress guard; the shared HTTP
//! layer and the wire providers build on it.

pub mod egress;
