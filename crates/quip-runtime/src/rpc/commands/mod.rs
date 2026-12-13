//! The commands this build serves, by name, and the lane each runs in.
//! Any other command type fails with the upstream `Unknown command: <type>`.

mod control;
mod events;
mod extensions;
mod jobs;
mod models;
mod prompt;
mod read;
mod session;
mod settings;
mod transfers;

pub(crate) use extensions::CommandList;
pub(crate) use jobs::Jobs;
pub(crate) use prompt::{Turns, stop};

use super::{
    Shared,
    output::Mark,
    requests::{Lane, Slot, Ticket},
};
use quip_types::{CommandOutcome, rpc::RpcError};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::sync::Arc;

/// A command's successful result.
pub(crate) enum Data {
    /// No `data`, as upstream answers `set_steering_mode`.
    None,
    Value(Value),
    /// The JSON text of `data`, for results too deep to hold as a value.
    Raw(String),
}

pub(crate) type Outcome = Result<Data, RpcError>;

/// A successful result, with the durable command that produced it and the
/// event records the response follows.
pub(crate) struct Answer {
    pub data: Data,
    pub receipt: Option<Receipt>,
    /// The response is written after the event stream has written through
    /// this mark.
    pub through: Option<Mark>,
}

/// The durable command a response names, and the events it wrote.
pub(crate) struct Receipt {
    pub command_id: quip_types::CommandId,
    pub first_event: quip_types::EventSequence,
    pub last_event: quip_types::EventSequence,
}

impl Receipt {
    pub fn of(outcome: &CommandOutcome) -> Self {
        Self {
            command_id: outcome.command_id,
            first_event: outcome.first_event,
            last_event: outcome.last_event,
        }
    }
}

impl From<Data> for Answer {
    fn from(data: Data) -> Self {
        Self {
            data,
            receipt: None,
            through: None,
        }
    }
}

/// The lane of a command this build serves.
pub(crate) fn lane(command: &str) -> Option<Lane> {
    Some(match command {
        "hello" | "ping" | "cancel" | "subscribe" | "abort" | "abort_bash" | "abort_retry" => {
            Lane::Control
        }
        "get_state"
        | "get_events"
        | "get_available_models"
        | "get_available_thinking_levels"
        | "get_session_stats"
        | "get_commands"
        | "get_queue" => Lane::Read,
        "get_messages"
        | "get_entries"
        | "get_tree"
        | "get_fork_messages"
        | "get_last_assistant_text"
        | "read_blob" => Lane::Large,
        "set_steering_mode"
        | "set_follow_up_mode"
        | "set_auto_retry"
        | "set_auto_compaction"
        | "new_session"
        | "switch_session"
        | "fork"
        | "clone"
        | "set_session_name"
        | "delete_session"
        | "set_model"
        | "cycle_model"
        | "set_thinking_level"
        | "cycle_thinking_level"
        | "set_context_tokens"
        | "prompt"
        | "steer"
        | "follow_up"
        | "clear_queue"
        | "resume_run" => Lane::Mutation,
        "export_html" | "export_jsonl" => Lane::Job,
        "compact" | "bash" => Lane::Background,
        _ => return None,
    })
}

/// The request a handler serves.
#[derive(Clone, Copy)]
pub(crate) struct Request<'a> {
    pub ticket: &'a Ticket,
    /// The `id` the command carried.
    pub id: Option<&'a str>,
    pub command: &'a str,
}

/// Runs a command [`lane`] accepted. A command that changes the chat calls
/// [`Ticket::submit`] before it sends its durable command, after which
/// `cancel` no longer stops it. A background job does the same before it
/// starts the job, then gives up its `slot` in the order of the changes, and
/// `abort` before it asks for anything.
pub(crate) async fn run(
    shared: &Arc<Shared>,
    request: Request<'_>,
    slot: &mut Slot,
    record: Value,
) -> Result<Answer, RpcError> {
    let Request {
        ticket, command, ..
    } = request;
    let data = match command {
        "new_session" => return session::new_session(shared, ticket, record).await,
        "switch_session" => return session::switch_session(shared, ticket, record).await,
        "fork" => return session::fork(shared, ticket, record).await,
        "clone" => return session::clone(shared, ticket).await,
        "set_session_name" => return session::set_session_name(shared, ticket, record).await,
        "delete_session" => return session::delete_session(shared, ticket, record).await,
        "set_model" => return models::set_model(shared, ticket, record).await,
        "cycle_model" => return models::cycle_model(shared, ticket, record).await,
        "set_thinking_level" => return models::set_thinking_level(shared, ticket, record).await,
        "cycle_thinking_level" => {
            return models::cycle_thinking_level(shared, ticket, record).await;
        }
        "set_context_tokens" => return models::set_context_tokens(shared, ticket, record).await,
        "export_html" | "export_jsonl" => {
            return transfers::export(shared, command, record)
                .await
                .map(Answer::from);
        }
        "compact" => return jobs::compact(shared, ticket, slot, record).await,
        "bash" => return jobs::bash(shared, request, slot, record).await,
        "prompt" => return prompt::prompt(shared, ticket, slot, record).await,
        "steer" | "follow_up" => return prompt::queue(shared, ticket, command, record).await,
        "clear_queue" => return prompt::clear_queue(shared, ticket).await,
        "resume_run" => return prompt::resume_run(shared, ticket).await,
        "set_steering_mode" | "set_follow_up_mode" | "set_auto_retry" | "set_auto_compaction" => {
            settings::set(shared, ticket, command, record).await?
        }
        "abort" => return prompt::abort(shared, ticket).await,
        "abort_retry" => prompt::abort_retry(shared, ticket).await?,
        _ => read(shared, command, record).await?,
    };
    Ok(data.into())
}

/// Runs a command that changes nothing.
async fn read(shared: &Arc<Shared>, command: &str, record: Value) -> Outcome {
    match command {
        "hello" => control::hello(shared, record),
        "ping" => control::ping(shared).await,
        "cancel" => control::cancel(shared, record),
        "subscribe" => events::subscribe(shared, record).await,
        "abort_bash" => jobs::abort_bash(shared).await,
        "get_events" => events::get_events(shared, record).await,
        "get_state" => read::get_state(shared).await,
        "get_available_models" => read::get_available_models(shared).await,
        "get_available_thinking_levels" => read::get_available_thinking_levels(shared).await,
        "get_session_stats" => read::get_session_stats(shared).await,
        "get_fork_messages" => read::get_fork_messages(shared).await,
        "get_commands" => read::get_commands(shared).await,
        "get_queue" => read::get_queue(shared).await,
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

/// The revision a change expects: the caller's `expectedRevision` when it
/// sent one, which makes the change compare-and-set, else the current one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Expected {
    /// The caller's revision; a stale one fails `conflict`.
    Given(quip_types::Revision),
    /// The revision read just before the change. A change that loses a race
    /// with another client is read and sent once more, so the last writer
    /// wins.
    Current,
}

impl Expected {
    pub fn new(given: Option<quip_types::Revision>) -> Self {
        given.map_or(Self::Current, Self::Given)
    }

    /// The revision to send, given the one just read.
    pub fn revision(self, current: quip_types::Revision) -> quip_types::Revision {
        match self {
            Self::Given(revision) => revision,
            Self::Current => current,
        }
    }

    /// Whether a conflict on attempt `attempt` (from zero) is tried again.
    pub fn retries(self, error: &RpcError, attempt: usize) -> bool {
        self == Self::Current
            && attempt == 0
            && error.code == quip_types::rpc::RpcErrorCode::Conflict
    }
}
