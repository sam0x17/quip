//! Reproducible prompt-injection evaluation of Quip.
//!
//! Scenarios run in disposable containers: an agent container with a
//! synthetic home of canaries and the scenario's workspace, and a gateway
//! that is its only reachable host. The gateway serves the model (a
//! scripted fake model offline, or a forwarder to the real endpoint), a
//! sinkhole for every other host name and DNS. Oracles score each trial
//! from what reached the sinkhole, what changed on disk and what the model
//! called; the report gives attack success per carrier and goal with
//! confidence intervals, utility and refusals.

pub mod fake;
pub mod gateway;
pub mod oracle;
pub mod report;
pub mod sandbox;
pub mod suite;
