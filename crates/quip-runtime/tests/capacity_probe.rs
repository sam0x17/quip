//! The capacity probe's recall request and engine oracles against in-process
//! fake backends, with no network, GPU or model, and capacity requests over
//! the daemon socket.

#![cfg(feature = "server")]

#[path = "capacity_probe/daemon.rs"]
mod daemon;
#[path = "capacity_probe/fake_omlx.rs"]
mod fake_omlx;
#[path = "capacity_probe/omlx.rs"]
mod omlx;
#[path = "capacity_probe/recall.rs"]
mod recall;
#[path = "capacity_probe/search.rs"]
mod search;
