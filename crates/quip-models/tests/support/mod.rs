//! Shared test support for the external providers: loopback fakes and
//! privacy sentinels.
#![allow(dead_code)]

pub mod fake_providers;
#[path = "../../../quip-external-config/tests/support/sentinel.rs"]
pub mod sentinel;
