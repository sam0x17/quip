//! Extension commands sent through `prompt`, and their refusal by `steer`
//! and `follow_up`.
//!
//! A `prompt` whose message is `/name arguments`, where `name` is one of
//! the chat's extension commands as `get_commands` lists them, runs that
//! command at once, whatever the chat's run is doing. It runs on a daemon
//! connection of its own, since an extension may take minutes to start and
//! answer; `cancel` closes that connection, which cancels the command in
//! the daemon. Its outcome becomes records the host shows: the output as an
//! `extension_ui_request` with method `notify`, a panel as one with method
//! `setWidget`, and a failure as `extension_error`. The response,
//! `{disposition: "handled"}`, follows them.
//!
//! An extension command never waits in the queue: `steer` and `follow_up`
//! refuse one. Prompts that start or steer a turn are not served yet.

use super::{Answer, Data, Outcome, fields};
use crate::rpc::{Shared, daemon_error, pool::Lease, requests::Slot, unexpected};
use quip_types::{
    ClientAction, CommandId, ExtensionCommandInfo, ExtensionCommandOutcome,
    ExtensionCommandRequest, MAX_EXTENSION_COMMAND_ARGUMENT_BYTES, ServerResult, SessionId,
    rpc::{RpcError, RpcErrorCode},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

/// The daemon bounds each call by the extension's own timeout (at most ten
/// minutes) plus startup and cancellation grace. Listing starts every
/// enabled extension in turn.
const REPLY_TIMEOUT: Duration = Duration::from_secs(15 * 60);

#[derive(Deserialize)]
struct Message {
    message: String,
}

/// A message that names a command: `/name arguments`.
#[derive(Debug, PartialEq, Eq)]
struct Invocation<'a> {
    name: &'a str,
    arguments: &'a str,
}

impl<'a> Invocation<'a> {
    /// The command a message names, split at the first space after the
    /// name: a newline or tab belongs to the name, so `/hello\nAda` names
    /// no command.
    fn parse(message: &'a str) -> Option<Self> {
        let invocation = message.strip_prefix('/')?;
        let (name, arguments) = invocation.split_once(' ').unwrap_or((invocation, ""));
        (!name.is_empty()).then_some(Self { name, arguments })
    }
}

/// Sends one request on a dedicated connection, waiting as long as an
/// extension may take.
async fn ask(lease: &mut Lease, action: ClientAction) -> Result<ServerResult, RpcError> {
    tokio::time::timeout(REPLY_TIMEOUT, lease.client().request(action))
        .await
        .map_err(|_| {
            RpcError::new(
                RpcErrorCode::DaemonTimeout,
                "the quip daemon did not answer the extension command in time",
            )
        })?
        .map_err(daemon_error)
}

/// The chat's extension command called `name`, if any.
async fn find(
    lease: &mut Lease,
    session_id: SessionId,
    name: &str,
) -> Result<Option<ExtensionCommandInfo>, RpcError> {
    let list = ClientAction::ListExtensionCommands {
        session_id,
        reload: false,
    };
    let ServerResult::ExtensionCommands(list) = ask(lease, list).await? else {
        return Err(unexpected("extension commands"));
    };
    Ok(list
        .commands
        .into_iter()
        .find(|command| command.name == name))
}

fn not_served(command: &str) -> RpcError {
    RpcError::new(
        RpcErrorCode::Unsupported,
        format!("This build runs only extension commands through {command}"),
    )
}

/// `prompt`: runs the extension command its message names.
pub(super) async fn prompt(
    shared: &Arc<Shared>,
    slot: &mut Slot,
    record: Value,
) -> Result<Answer, RpcError> {
    let Message { message } = fields("prompt", record)?;
    let Some(invocation) = Invocation::parse(&message) else {
        return Err(not_served("prompt"));
    };
    let pool = shared.pool();
    let session_id = pool.binding.session_id;
    let mut lease = pool.dedicated().await?;
    let Some(command) = find(&mut lease, session_id, invocation.name).await? else {
        return Err(not_served("prompt"));
    };
    if invocation.arguments.len() > MAX_EXTENSION_COMMAND_ARGUMENT_BYTES {
        return Err(RpcError::invalid_request(
            "Extension command arguments exceed 16 KiB.",
        ));
    }
    // The command runs beside the changes read after it.
    slot.leave();
    let run = ExtensionCommandRequest {
        session_id,
        extension: command.extension,
        command: command.name,
        arguments: invocation.arguments.to_owned(),
    };
    let ServerResult::ExtensionCommand(outcome) =
        ask(&mut lease, ClientAction::RunExtensionCommand(Box::new(run))).await?
    else {
        return Err(unexpected("extension command"));
    };
    drop(lease);
    for record in records(&outcome) {
        let line = serde_json::to_vec(&record).expect("records serialize");
        shared.output.event(line).await;
    }
    shared.output.fence().await;
    Ok(Data::Value(json!({"disposition": "handled"})).into())
}

/// The records that show an extension command's outcome, in the order the
/// terminal interface shows them: a failure alone, else the output, then
/// the panel.
fn records(outcome: &ExtensionCommandOutcome) -> Vec<Value> {
    if let Some(failure) = &outcome.failure {
        return vec![json!({
            "type": "extension_error",
            "extensionPath": format!("command:{}", outcome.command),
            "event": "command",
            "error": failure,
            "extension": outcome.extension,
        })];
    }
    let mut records = Vec::new();
    let output = outcome.output.trim_end();
    if !output.is_empty() {
        records.push(json!({
            "type": "extension_ui_request",
            "id": CommandId::new().to_string(),
            "method": "notify",
            "message": output,
            "notifyType": if outcome.is_error { "error" } else { "info" },
        }));
    }
    if let Some(panel) = &outcome.panel {
        records.push(json!({
            "type": "extension_ui_request",
            "id": CommandId::new().to_string(),
            "method": "setWidget",
            "widgetKey": format!("{}:{}", panel.extension, panel.name),
            "widgetLines": panel.lines,
            "widgetTitle": panel.title,
        }));
    }
    records
}

/// `steer` and `follow_up`: an extension command cannot wait in the queue.
pub(super) async fn queue(shared: &Arc<Shared>, command: &str, record: Value) -> Outcome {
    let Message { message } = fields(command, record)?;
    if let Some(invocation) = Invocation::parse(&message) {
        let pool = shared.pool();
        let mut lease = pool.dedicated().await?;
        if find(&mut lease, pool.binding.session_id, invocation.name)
            .await?
            .is_some()
        {
            return Err(RpcError::invalid_request(format!(
                "Extension command \"/{}\" cannot be queued. Use prompt() or execute the command when not streaming.",
                invocation.name
            )));
        }
    }
    Err(RpcError::new(
        RpcErrorCode::Unsupported,
        format!("This build does not queue messages with {command} yet"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::ExtensionPanel;

    #[test]
    fn a_command_is_named_up_to_the_first_space() {
        assert_eq!(
            Invocation::parse("/hello Grace Hopper"),
            Some(Invocation {
                name: "hello",
                arguments: "Grace Hopper",
            })
        );
        assert_eq!(
            Invocation::parse("/hello  two\nlines\n"),
            Some(Invocation {
                name: "hello",
                arguments: " two\nlines\n",
            })
        );
        // Other whitespace is part of the name, which then names no command.
        assert_eq!(
            Invocation::parse("/hello\nAda"),
            Some(Invocation {
                name: "hello\nAda",
                arguments: "",
            })
        );
        assert_eq!(
            Invocation::parse("/hello\tAda Lovelace"),
            Some(Invocation {
                name: "hello\tAda",
                arguments: "Lovelace",
            })
        );
        assert_eq!(
            Invocation::parse("/status"),
            Some(Invocation {
                name: "status",
                arguments: "",
            })
        );
        assert_eq!(Invocation::parse("hello"), None);
        assert_eq!(Invocation::parse("/ hello"), None);
        assert_eq!(Invocation::parse("/"), None);
    }

    fn outcome() -> ExtensionCommandOutcome {
        ExtensionCommandOutcome {
            extension: "hello".into(),
            command: "hello".into(),
            output: "Hello, Grace!\n".into(),
            is_error: false,
            panel: Some(ExtensionPanel {
                extension: "hello".into(),
                name: "status".into(),
                title: "Hello extension".into(),
                lines: vec!["Greetings: 1".into()],
            }),
            failure: None,
        }
    }

    #[test]
    fn output_notifies_and_a_panel_sets_a_widget() {
        let records = records(&outcome());
        assert_eq!(records.len(), 2, "{records:?}");
        assert_eq!(records[0]["type"], "extension_ui_request");
        assert_eq!(records[0]["method"], "notify");
        assert_eq!(records[0]["message"], "Hello, Grace!");
        assert_eq!(records[0]["notifyType"], "info");
        assert_eq!(records[1]["method"], "setWidget");
        assert_eq!(records[1]["widgetKey"], "hello:status");
        assert_eq!(records[1]["widgetLines"], json!(["Greetings: 1"]));
        assert_eq!(records[1]["widgetTitle"], "Hello extension");
        assert_ne!(records[0]["id"], records[1]["id"]);
        let quiet = ExtensionCommandOutcome {
            output: " \n".into(),
            is_error: true,
            panel: None,
            ..outcome()
        };
        assert!(super::records(&quiet).is_empty());
        let error = ExtensionCommandOutcome {
            output: "No such name".into(),
            is_error: true,
            panel: None,
            ..outcome()
        };
        assert_eq!(super::records(&error)[0]["notifyType"], "error");
    }

    #[test]
    fn a_failure_is_an_extension_error_alone() {
        let failed = ExtensionCommandOutcome {
            failure: Some("the extension stopped".into()),
            ..outcome()
        };
        assert_eq!(
            records(&failed),
            [json!({
                "type": "extension_error",
                "extensionPath": "command:hello",
                "event": "command",
                "error": "the extension stopped",
                "extension": "hello",
            })]
        );
    }
}
