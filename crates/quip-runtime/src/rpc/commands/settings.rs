//! Serialize saved settings edits with other mutations. Only an embedding
//! client with a settings writer can change the machine's preferences.

use super::{Data, Outcome, Ticket, fields};
use crate::rpc::{RpcSetting, Shared, hydrate::chat_models};
use quip_types::{
    ClientAction, LifecycleCommand, QueueMode, QueueModes, ServerResult,
    rpc::{RpcError, RpcErrorCode},
};
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
struct Toggle {
    enabled: bool,
}

#[derive(Deserialize)]
struct Delivery {
    mode: String,
}

pub(super) async fn set(shared: &Shared, ticket: &Ticket, command: &str, record: Value) -> Outcome {
    let edit = match command {
        "set_auto_retry" => RpcSetting::AutoRetry(fields::<Toggle>(command, record)?.enabled),
        "set_auto_compaction" => {
            RpcSetting::AutoCompaction(fields::<Toggle>(command, record)?.enabled)
        }
        _ => {
            let Delivery { mode } = fields(command, record)?;
            let mode = match mode.as_str() {
                "one-at-a-time" => QueueMode::OneAtATime,
                "all" => QueueMode::All,
                _ => {
                    return Err(RpcError::invalid_request(format!(
                        "Invalid mode \"{mode}\". Valid values: all, one-at-a-time"
                    )));
                }
            };
            if command == "set_steering_mode" {
                RpcSetting::Steering(mode)
            } else {
                RpcSetting::FollowUp(mode)
            }
        }
    };
    let Some(writer) = shared.context.settings.clone() else {
        // A read-only host can acknowledge a queue mode the daemon already
        // uses. Match get_state, including its fallback for older daemons.
        if let RpcSetting::Steering(mode) | RpcSetting::FollowUp(mode) = edit {
            let pool = shared.pool();
            let mut lease = pool.general().await?;
            let preferences = chat_models(&mut lease, pool.binding.session_id)
                .await?
                .turn_preferences;
            let defaults = QueueModes::default();
            let current = if matches!(edit, RpcSetting::Steering(_)) {
                preferences.map_or(defaults.steering, |p| p.steering)
            } else {
                preferences.map_or(defaults.follow_up, |p| p.follow_up)
            };
            if mode == current {
                return Ok(Data::None);
            }
        }
        return Err(RpcError::new(
            RpcErrorCode::Unsupported,
            "This RPC host cannot edit saved settings",
        ));
    };
    // The socket identifies only a state directory. A client can reach the
    // correct socket with a different config directory, including its default.
    // Check the current binding on every edit, before opening any file.
    let pool = shared.pool();
    pool.binding.check()?;
    let ServerResult::Lifecycle(status) = pool
        .control(ClientAction::Lifecycle(LifecycleCommand::Inspect))
        .await?
    else {
        return Err(RpcError::new(
            RpcErrorCode::Internal,
            "Could not verify the running daemon",
        ));
    };
    let identity = status.identity;
    // A saved chat survives a daemon restart on these directories.
    // An ephemeral chat belongs to its creating process alone.
    pool.binding.check()?;
    if (pool.binding.ephemeral_chat() && identity.pid != pool.binding.daemon_pid)
        || identity.state_dir != pool.paths.state
        || identity.config_dir != pool.paths.config
    {
        return Err(RpcError::new(
            RpcErrorCode::Conflict,
            "The running daemon or its directories differ. Reconnect with the daemon's state and config directories.",
        ));
    }
    ticket.submit()?;
    tokio::task::spawn_blocking(move || writer.save(edit))
        .await
        .map_err(|_| RpcError::new(RpcErrorCode::Internal, "Failed to save settings"))??;
    Ok(Data::None)
}
