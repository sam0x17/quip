//! `hello`, `ping` and `cancel`, which run at once and never wait for other
//! requests.

use super::{Data, Outcome, fields};
use crate::rpc::{SERVED_CAPABILITIES, Shared, unexpected};
use quip_types::{
    ClientAction, ServerResult,
    rpc::{
        HelloCommand, HelloData, RPC_MIN_VERSION, RPC_PROTOCOL, RPC_VERSION, RpcCapability,
        RpcError, RpcErrorCode,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

/// Negotiates the protocol version and the optional features this build
/// serves. Names this build does not know or does not serve are not
/// accepted.
pub(super) fn hello(shared: &Arc<Shared>, record: Value) -> Outcome {
    let hello: HelloCommand = fields("hello", record)?;
    let Some(version) = hello.negotiated_version() else {
        return Err(RpcError::new(
            RpcErrorCode::VersionMismatch,
            format!(
                "{RPC_PROTOCOL} speaks versions {RPC_MIN_VERSION} to {RPC_VERSION}; hello asked for {} versions {:?}",
                hello.protocol, hello.versions
            ),
        ));
    };
    let mut accepted: Vec<RpcCapability> = Vec::new();
    for capability in hello
        .capabilities
        .iter()
        .filter_map(|name| RpcCapability::from_name(name))
    {
        if SERVED_CAPABILITIES.contains(&capability) && !accepted.contains(&capability) {
            accepted.push(capability);
        }
    }
    let data = HelloData {
        version,
        capabilities: accepted
            .iter()
            .map(|capability| capability.name().into())
            .collect(),
    };
    *shared.capabilities.lock().expect("capability lock") = accepted;
    Ok(Data::Value(
        serde_json::to_value(data).expect("hello data serializes"),
    ))
}

/// Asks the daemon for its status on the control connection.
pub(super) async fn ping(shared: &Arc<Shared>) -> Outcome {
    let pool = shared.pool();
    let status = tokio::time::timeout(shared.tuning.request, pool.control(ClientAction::Status))
        .await
        .map_err(|_| {
            RpcError::new(
                RpcErrorCode::DaemonTimeout,
                "the quip daemon did not answer in time",
            )
        })??;
    let ServerResult::Status { daemon_pid, .. } = status else {
        return Err(unexpected("status"));
    };
    Ok(Data::Value(json!({
        "daemonPid": daemon_pid,
        "eventCursor": pool.binding.cursor(),
    })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Cancel {
    target_id: String,
}

/// Cancels the request in flight with `targetId`.
pub(super) fn cancel(shared: &Arc<Shared>, record: Value) -> Outcome {
    let Cancel { target_id } = fields("cancel", record)?;
    let state = shared.requests.cancel(&target_id);
    Ok(Data::Value(json!({ "state": state.name() })))
}
