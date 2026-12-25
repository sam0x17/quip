//! A forced restart cannot be retried safely after losing its reply.

use super::{Update, Worker, connect, refusal};
use crate::TuiError;
use quip_runtime::{RuntimeError, RuntimePaths};
use quip_types::{
    ClientAction, EngineBackend, EngineCommand, ErrorCode, ProtocolError, ServerResult,
};
use std::time::Duration;

const UNKNOWN: &str = "Engine restart outcome unknown. Check `quip engine status` on the connected host before trying again.";
const ROUTER_STOPPED: &str = "The llama.cpp router stopped, but Quip could not confirm that all workers exited. Automatic loading is off.";
const STILL_WAITING: &str = "Quip still cannot confirm that all llama.cpp workers exited.";

#[derive(Debug)]
pub(crate) enum RestartFailure {
    WorkerExitUnconfirmed(&'static str),
    Other(String),
}

fn restart_failure(error: &ProtocolError) -> RestartFailure {
    // The daemon sends this diagnosis as text. Match only its direct
    // refusal, since a later status failure can include an earlier error.
    match error.code {
        ErrorCode::Internal if error.message.starts_with(ROUTER_STOPPED) => {
            RestartFailure::WorkerExitUnconfirmed(ROUTER_STOPPED)
        }
        ErrorCode::Busy if error.message.starts_with(STILL_WAITING) => {
            RestartFailure::WorkerExitUnconfirmed(STILL_WAITING)
        }
        ErrorCode::Busy => RestartFailure::Other(format!("Engine is busy. {}", refusal(error))),
        // The final status read or waking goals can fail even after the
        // replacement starts. Keep the reason without inviting a replay.
        ErrorCode::Internal => RestartFailure::Other(format!("{UNKNOWN} {}", refusal(error))),
        _ => RestartFailure::Other(format!("Engine restart failed. {}", refusal(error))),
    }
}

impl Worker {
    pub(super) fn restart_engine(&self) {
        // Leave the chat connection and any in-flight prompt receipt alone.
        // The restart can outlast the ordinary two-second request timeout.
        let paths = self.paths.clone();
        let updates = self.updates.clone();
        tokio::spawn(async move {
            tokio::select! {
                biased;
                _ = updates.closed() => {}
                update = restart_once(&paths) => { let _ = updates.send(update).await; }
            }
        });
    }
}

async fn restart_once(paths: &RuntimePaths) -> Update {
    let mut client = match connect(paths).await {
        Ok(client) => client,
        Err(TuiError::Runtime(RuntimeError::Remote(error)))
            if quip_runtime::refused_as_older(&error) =>
        {
            return Update::Upgrade { draft: None };
        }
        Err(_) => {
            return Update::EngineRestarted(Err(RestartFailure::Other(
                "Engine restart was not sent. Quip could not reach the daemon.".into(),
            )));
        }
    };
    let command = ClientAction::Engine(EngineCommand::Restart { force: true });
    let response = tokio::time::timeout(Duration::from_secs(120), client.request(command)).await;
    let result = match response {
        Ok(Ok(ServerResult::Engine(status)))
            if matches!(
                status.backend,
                EngineBackend::LlamaCpp | EngineBackend::Omlx
            ) && !status.inhibited
                && status.process_id.is_some() =>
        {
            Ok(())
        }
        Ok(Err(RuntimeError::Remote(error))) if quip_runtime::refused_as_older(&error) => {
            return Update::Upgrade { draft: None };
        }
        Ok(Err(RuntimeError::Remote(error))) => Err(restart_failure(&error)),
        _ => Err(RestartFailure::Other(UNKNOWN.into())),
    };
    Update::EngineRestarted(result)
}
