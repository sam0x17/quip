//! The commands this build serves, by name, and the lane each runs in.
//! Any other command type fails with Pi's `Unknown command: <type>`.

mod control;
mod events;
mod read;

use super::{Shared, requests::Lane};
use quip_types::rpc::RpcError;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::sync::Arc;

/// A command's successful result.
pub(crate) enum Data {
    /// No `data`, as Pi answers `set_steering_mode`.
    None,
    Value(Value),
    /// The JSON text of `data`, for results too deep to hold as a value.
    Raw(String),
}

pub(crate) type Outcome = Result<Data, RpcError>;

/// The lane of a command this build serves.
pub(crate) fn lane(command: &str) -> Option<Lane> {
    Some(match command {
        "hello" | "ping" | "cancel" | "subscribe" => Lane::Control,
        "get_state"
        | "get_events"
        | "get_available_models"
        | "get_available_thinking_levels"
        | "get_session_stats"
        | "get_commands"
        | "get_queue"
        | "set_steering_mode"
        | "set_follow_up_mode" => Lane::Read,
        "get_messages"
        | "get_entries"
        | "get_tree"
        | "get_fork_messages"
        | "get_last_assistant_text"
        | "read_blob" => Lane::Large,
        _ => return None,
    })
}

/// Runs a command [`lane`] accepted.
pub(crate) async fn run(shared: &Arc<Shared>, command: &str, record: Value) -> Outcome {
    match command {
        "hello" => control::hello(shared, record),
        "ping" => control::ping(shared).await,
        "cancel" => control::cancel(shared, record),
        "subscribe" => events::subscribe(shared, record).await,
        "get_events" => events::get_events(shared, record).await,
        "get_state" => read::get_state(shared).await,
        "get_available_models" => read::get_available_models(shared).await,
        "get_available_thinking_levels" => read::get_available_thinking_levels(shared).await,
        "get_session_stats" => read::get_session_stats(shared).await,
        "get_fork_messages" => read::get_fork_messages(shared).await,
        "get_commands" => read::get_commands(shared).await,
        "get_queue" => read::get_queue(shared).await,
        "set_steering_mode" | "set_follow_up_mode" => read::set_queue_mode(command, record),
        "get_messages" => read::get_messages(shared, record).await,
        "get_entries" => read::get_entries(shared, record).await,
        "get_tree" => read::get_tree(shared, record).await,
        "get_last_assistant_text" => read::get_last_assistant_text(shared).await,
        "read_blob" => read::read_blob(shared, record).await,
        _ => unreachable!("lane() accepts only the commands run() serves"),
    }
}

/// A command's own fields, ignoring those it does not know.
pub(crate) fn fields<T: DeserializeOwned>(command: &str, record: Value) -> Result<T, RpcError> {
    serde_json::from_value(record)
        .map_err(|error| RpcError::invalid_request(format!("Invalid {command} command: {error}")))
}
