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
//! refuse one. Any other message goes to the turn (`prompt.rs`).
//!
//! A message is checked against the chat's commands as `get_commands` last
//! listed them. Listing starts every enabled extension, so only the first
//! `/` message of a binding before any `get_commands` lists them itself,
//! and it gives up its place in the order of the changes meanwhile. When it
//! names no command, it takes a new place, after the changes read while it
//! listed them.

use super::{Answer, Data};
use crate::rpc::{
    Shared, daemon_error,
    pool::{Lease, Pool},
    requests::{Slot, Ticket},
    unexpected,
};
use quip_types::{
    ClientAction, CommandId, ExtensionCommandInfo, ExtensionCommandList, ExtensionCommandOutcome,
    ExtensionCommandRequest, MAX_EXTENSION_COMMAND_ARGUMENT_BYTES, ServerResult,
    rpc::{RpcError, RpcErrorCode},
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

/// The daemon bounds each call by the extension's own timeout (at most ten
/// minutes) plus startup and cancellation grace. Listing starts every
/// enabled extension in turn.
const REPLY_TIMEOUT: Duration = Duration::from_secs(15 * 60);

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

/// The bound chat's extension commands as the daemon last listed them.
#[derive(Default)]
pub(crate) struct CommandList {
    listed: Mutex<Option<Listed>>,
    /// Held by the message that lists them, so messages sent together list
    /// them once.
    listing: tokio::sync::Mutex<()>,
}

struct Listed {
    /// The binding whose chat was listed.
    generation: u64,
    commands: Arc<[ExtensionCommandInfo]>,
}

impl CommandList {
    /// Keeps the commands listed for the `generation`th binding. A listing
    /// that reports a diagnostic, as when an extension could not start or
    /// the daemon was too busy to start one, is not kept, so the next
    /// message lists them again.
    pub fn keep(&self, generation: u64, list: &ExtensionCommandList) {
        if !list.diagnostics.is_empty() {
            return self.forget(generation);
        }
        let mut listed = self.listed.lock().expect("command list lock");
        if listed
            .as_ref()
            .is_none_or(|listed| listed.generation <= generation)
        {
            *listed = Some(Listed {
                generation,
                commands: list.commands.clone().into(),
            });
        }
    }

    /// Forgets the commands of the `generation`th binding.
    fn forget(&self, generation: u64) {
        let mut listed = self.listed.lock().expect("command list lock");
        if listed
            .as_ref()
            .is_some_and(|listed| listed.generation == generation)
        {
            *listed = None;
        }
    }

    fn get(&self, generation: u64) -> Option<Arc<[ExtensionCommandInfo]>> {
        let listed = self.listed.lock().expect("command list lock");
        listed
            .as_ref()
            .filter(|listed| listed.generation == generation)
            .map(|listed| listed.commands.clone())
    }
}

/// The chat's extension command called `name`, if any, from the commands
/// last listed, else from a listing on `lease`, opened when needed.
async fn find(
    shared: &Shared,
    pool: &Arc<Pool>,
    lease: &mut Option<Lease>,
    name: &str,
) -> Result<Option<ExtensionCommandInfo>, RpcError> {
    let generation = pool.binding.generation;
    let list = &shared.command_list;
    let mut commands = list.get(generation);
    let _listing = match commands {
        Some(_) => None,
        None => {
            let listing = list.listing.lock().await;
            commands = list.get(generation);
            Some(listing)
        }
    };
    let commands = match commands {
        Some(commands) => commands,
        None => {
            let list = ClientAction::ListExtensionCommands {
                session_id: pool.binding.session_id,
                reload: false,
            };
            let lease = match lease {
                Some(lease) => lease,
                None => lease.insert(pool.dedicated().await?),
            };
            let ServerResult::ExtensionCommands(list) = ask(lease, list).await? else {
                return Err(unexpected("extension commands"));
            };
            shared.command_list.keep(generation, &list);
            list.commands.into()
        }
    };
    Ok(commands
        .iter()
        .find(|command| command.name == name)
        .cloned())
}

/// [`find`], giving up the message's place in the order of the changes
/// while the commands are listed, which can take minutes. A message that
/// names no command then takes a new place and waits for it.
async fn lookup(
    shared: &Shared,
    pool: &Arc<Pool>,
    slot: &mut Slot,
    lease: &mut Option<Lease>,
    name: &str,
) -> Result<Option<ExtensionCommandInfo>, RpcError> {
    if shared.command_list.get(pool.binding.generation).is_some() {
        return find(shared, pool, lease, name).await;
    }
    slot.leave();
    let found = find(shared, pool, lease, name).await?;
    if found.is_none() {
        *slot = Slot::take(&shared.order);
        slot.ready().await;
    }
    Ok(found)
}

/// `prompt`: runs the extension command the message names, or returns
/// `None` when it names none.
pub(super) async fn prompt(
    shared: &Arc<Shared>,
    ticket: &Ticket,
    slot: &mut Slot,
    message: &str,
) -> Result<Option<Answer>, RpcError> {
    let Some(invocation) = Invocation::parse(message) else {
        return Ok(None);
    };
    let pool = shared.pool();
    let mut lease = None;
    let Some(command) = lookup(shared, &pool, slot, &mut lease, invocation.name).await? else {
        return Ok(None);
    };
    // The command changes nothing in the chat, so it holds up none of the
    // changes read after it, and `abort` leaves it running.
    slot.leave();
    ticket.not_turn_input();
    if invocation.arguments.len() > MAX_EXTENSION_COMMAND_ARGUMENT_BYTES {
        return Err(RpcError::invalid_request(
            "Extension command arguments exceed 16 KiB.",
        ));
    }
    let mut lease = match lease {
        Some(lease) => lease,
        None => pool.dedicated().await?,
    };
    let run = ExtensionCommandRequest {
        session_id: pool.binding.session_id,
        extension: command.extension,
        command: command.name,
        arguments: invocation.arguments.to_owned(),
    };
    let ran = ask(&mut lease, ClientAction::RunExtensionCommand(Box::new(run))).await;
    drop(lease);
    let ServerResult::ExtensionCommand(outcome) = ran.inspect_err(|_| {
        // The list may name a command the chat no longer has.
        shared.command_list.forget(pool.binding.generation);
    })?
    else {
        return Err(unexpected("extension command"));
    };
    for record in records(&outcome) {
        let line = serde_json::to_vec(&record).expect("records serialize");
        shared.output.event(line).await;
    }
    shared.output.fence().await;
    Ok(Some(Data::Value(json!({"disposition": "handled"})).into()))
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
pub(super) async fn refuse_queued(
    shared: &Arc<Shared>,
    slot: &mut Slot,
    message: &str,
) -> Result<(), RpcError> {
    let Some(invocation) = Invocation::parse(message) else {
        return Ok(());
    };
    let pool = shared.pool();
    match lookup(shared, &pool, slot, &mut None, invocation.name).await? {
        Some(_) => Err(RpcError::invalid_request(format!(
            "Extension command \"/{}\" cannot be queued. Use prompt() or execute the command when not streaming.",
            invocation.name
        ))),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::ExtensionPanel;

    #[test]
    fn the_list_kept_is_the_newest_binding_s_without_diagnostics() {
        let list = CommandList::default();
        let listing = |names: &[&str], diagnostics: &[&str]| ExtensionCommandList {
            commands: names
                .iter()
                .map(|name| ExtensionCommandInfo {
                    extension: "hello".into(),
                    name: (*name).into(),
                    description: String::new(),
                    argument_hint: None,
                })
                .collect(),
            diagnostics: diagnostics.iter().map(|text| (*text).into()).collect(),
        };
        let names = |generation| {
            list.get(generation).map(|commands| {
                commands
                    .iter()
                    .map(|command| command.name.clone())
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(names(0), None);
        list.keep(1, &listing(&["hello"], &[]));
        assert_eq!(names(1), Some(vec!["hello".to_owned()]));
        assert_eq!(names(0), None, "another binding's chat has its own");
        // A command still running on the last binding lists that chat.
        list.keep(0, &listing(&["old"], &[]));
        assert_eq!(names(1), Some(vec!["hello".to_owned()]));
        // A listing an extension failed is listed again next time.
        list.keep(1, &listing(&[], &["too many chats are using extensions"]));
        assert_eq!(names(1), None);
        list.keep(2, &listing(&["bye"], &[]));
        list.forget(1);
        assert_eq!(names(2), Some(vec!["bye".to_owned()]));
        list.forget(2);
        assert_eq!(names(2), None);
    }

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
