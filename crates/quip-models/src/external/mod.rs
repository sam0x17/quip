//! The external providers' HTTP plumbing (Claude and Codex over their public
//! APIs): the test egress guard and the shared HTTP layer the wire providers
//! send through.

pub mod egress;
pub mod http;
