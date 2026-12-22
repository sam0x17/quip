//! A forced restart cannot be retried safely after losing its reply.

use super::{Update, Worker, connect, refusal};
use crate::TuiError;
use quip_runtime::{RuntimeError, RuntimePaths};
use quip_types::{ClientAction, EngineBackend, EngineCommand, ErrorCode, ServerResult};
use std::time::Duration;

const UNKNOWN: &str = "Engine restart outcome unknown. Check `quip engine status` on the connected host before trying again.";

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
            return Update::EngineRestarted(Err(
                "Engine restart was not sent. Quip could not reach the daemon.".into(),
            ));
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
        Ok(Err(RuntimeError::Remote(error))) if error.code == ErrorCode::Busy => {
            Err(format!("Engine is busy. {}", refusal(&error)))
        }
        // The final status read or waking goals can fail even after the
        // replacement starts. Keep the reason without inviting a replay.
        Ok(Err(RuntimeError::Remote(error))) if error.code == ErrorCode::Internal => {
            Err(format!("{UNKNOWN} {}", refusal(&error)))
        }
        Ok(Err(RuntimeError::Remote(error))) => {
            Err(format!("Engine restart failed. {}", refusal(&error)))
        }
        _ => Err(UNKNOWN.into()),
    };
    Update::EngineRestarted(result)
}
