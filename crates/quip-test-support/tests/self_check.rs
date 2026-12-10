//! Self-tests for quip-test-support. Building this target also makes Cargo
//! build the package's binaries.

#[path = "self_check/bounded.rs"]
mod bounded;
#[path = "self_check/canary.rs"]
mod canary;
#[path = "self_check/dirs.rs"]
mod dirs;
#[path = "self_check/fault.rs"]
mod fault;
#[path = "self_check/http.rs"]
mod http;
#[path = "self_check/manifest.rs"]
mod manifest;
#[path = "self_check/oracle.rs"]
mod oracle;
#[path = "self_check/process.rs"]
mod process;
#[path = "self_check/provider.rs"]
mod provider;

/// The panic message of a task that panicked.
fn panic_message(error: tokio::task::JoinError) -> String {
    let payload = error.into_panic();
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| {
            payload
                .downcast_ref::<&str>()
                .map(|text| (*text).to_owned())
        })
        .unwrap_or_default()
}
