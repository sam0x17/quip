#![cfg(feature = "server")]
use quip_runtime::{Client, RuntimeError, RuntimePaths, serve};
use quip_test_support::{
    bounded::bounded,
    daemon::{DaemonFixture, ask},
    dirs::RuntimeDirs,
    store_oracle::consistent,
};
use quip_types::*;

#[path = "failure_matrix/binding.rs"]
mod binding;
#[path = "failure_matrix/concurrency.rs"]
mod concurrency;
#[path = "failure_matrix/process.rs"]
mod process;
#[path = "failure_matrix/streams.rs"]
mod streams;

fn paths(dirs: &RuntimeDirs) -> RuntimePaths {
    RuntimePaths::new(&dirs.state, &dirs.config).unwrap()
}

async fn cursor(client: &mut Client) -> EventSequence {
    let ServerResult::Status { last_event, .. } = ask(client, ClientAction::Status).await else {
        panic!("expected daemon status")
    };
    last_event
}
