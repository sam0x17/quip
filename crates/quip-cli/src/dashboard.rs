//! Local monitoring only. No chat attachment, startup, probe or model load.
mod gpus;

use crate::{ENGINE_STATUS_TIMEOUT, exit};
use quip_runtime::{Client, RuntimeError, RuntimePaths};
use quip_tui::dashboard::{ModelJobs, Snapshot, watch};
use quip_types::{ClientAction, EngineBackend, EngineStatus, ErrorCode, ServerResult};
use std::error::Error;
use tokio::time::timeout;

pub(super) async fn run(paths: &RuntimePaths) -> Result<(), Box<dyn Error>> {
    let mut client = Some(exit::connect(paths).await?);
    let (publish, models) = tokio::sync::watch::channel(ModelJobs::Loading);
    let dashboard = watch(async || {
        let current = match client.take() {
            Some(client) => client,
            None => timeout(ENGINE_STATUS_TIMEOUT, Client::connect(paths))
                .await
                .ok()?
                .ok()?,
        };
        let (mut snapshot, next) = read(current).await;
        client = next;
        if let Some(view) = &mut snapshot {
            view.models = models.borrow().clone();
        }
        snapshot
    });
    // Job reads have their own socket and deadline. Leaving the view
    // drops the reader, including any request still waiting for a reply.
    tokio::select! {
        result = dashboard => result?,
        () = crate::model_cli::jobs::monitor(paths, publish) => {}
    }
    Ok(())
}

async fn read(mut client: Client) -> (Option<Snapshot>, Option<Client>) {
    let (daemon_pid, cursor) =
        match timeout(ENGINE_STATUS_TIMEOUT, client.request(ClientAction::Status)).await {
            Ok(Ok(ServerResult::Status {
                daemon_pid,
                last_event,
                ..
            })) => (daemon_pid, last_event),
            _ => return (None, None),
        };
    let chats = match timeout(
        ENGINE_STATUS_TIMEOUT,
        client.request(ClientAction::ListActivity),
    )
    .await
    {
        Ok(Ok(ServerResult::Activity(rows))) => Some(rows),
        Ok(Err(RuntimeError::Remote(error))) if error.code == ErrorCode::InvalidRequest => None,
        _ => return (None, None),
    };
    // Never poll the backend status endpoint from the monitor. A slow
    // worker must not delay the daemon's control loop on each refresh.
    let engine = match timeout(
        ENGINE_STATUS_TIMEOUT,
        client.request(ClientAction::MonitorEngine),
    )
    .await
    {
        Ok(Ok(ServerResult::Engine(status))) => Some(status),
        _ => None,
    };
    let router = engine
        .as_ref()
        .filter(|e| e.backend == EngineBackend::LlamaCpp)
        .and_then(|e| e.process_id);
    let cards = gpus::sample(router).await;
    let unified = unified_memory(engine.as_ref());
    let next = engine.is_some().then_some(client);
    (
        Some(Snapshot {
            daemon_pid,
            cursor,
            chats,
            models: ModelJobs::Loading,
            engine,
            cards,
            unified,
        }),
        next,
    )
}

#[cfg(target_os = "macos")]
fn unified_memory(engine: Option<&EngineStatus>) -> Option<String> {
    use quip_runtime::capacity::host::mac::{MacFacts, MacReader, MacSysctls, SystemMac};
    let facts = MacFacts::from_sysctls(&MacSysctls::read());
    let mut line = format!(
        "{}  ·  {:.1} GiB unified",
        facts.chip.unwrap_or_default(),
        facts.memory_bytes? as f64 / 1073741824.0
    );
    if let Some(percent) = SystemMac.free_percent() {
        line.push_str(&format!("  ·  {percent}% free"));
    }
    if let Some(pid) = engine
        .filter(|e| e.backend == EngineBackend::Omlx)
        .and_then(|e| e.process_id)
        && let Ok(usage) = SystemMac.footprint(pid)
    {
        line.push_str(&format!(
            "  ·  oMLX {:.1} GiB footprint",
            usage.current_bytes as f64 / 1073741824.0
        ));
    }
    Some(line)
}

#[cfg(not(target_os = "macos"))]
fn unified_memory(_: Option<&EngineStatus>) -> Option<String> {
    None
}
