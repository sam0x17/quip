//! Client requests for extension status and user-invoked extension commands.
//! Commands run as tasks so a slow extension cannot stall the control loop.
//! A task is cancelled when its client disconnects or a forced stop drains
//! the daemon, and an ordinary stop waits while one is running.

use super::{Control, Supervisor, protocol, store_error};
use crate::{ephemeral::EphemeralChat, extensions::ChatScope};
use quip_agent::executor::Journal;
use quip_tools::{
    extension::{validate_command_name, validate_extension_name},
    native::Cancellation,
};
use quip_types::*;
use std::sync::Arc;

type Reply = tokio::sync::oneshot::Sender<Result<ServerResult, ProtocolError>>;

impl Supervisor {
    /// Handles extension actions and returns any other control unchanged.
    pub(super) async fn extension_control(&mut self, control: Control) -> Option<Control> {
        let (session_id, request, reload) = match control.action {
            ClientAction::GetExtensionStatus => {
                let _ = control.reply.send(
                    self.extensions
                        .status()
                        .map(ServerResult::ExtensionStatuses)
                        .map_err(|error| protocol(ErrorCode::InvalidRequest, error.to_string())),
                );
                return None;
            }
            ClientAction::ListExtensionCommands { session_id, reload } => {
                (session_id, None, reload)
            }
            ClientAction::RunExtensionCommand(request) => {
                (request.session_id, Some(*request), false)
            }
            _ => return Some(control),
        };
        // The admission activity ends with this call. A spawned command counts
        // as supervisor work instead, which a forced stop can cancel.
        let Control {
            reply, ephemeral, ..
        } = control;
        if let Some(request) = &request
            && let Err(error) = validate(request)
        {
            let _ = reply.send(Err(error));
            return None;
        }
        let scope = match self
            .extension_scope(session_id, ephemeral, control.launch)
            .await
        {
            Ok(scope) => scope,
            Err(Unavailable::Quietly) => {
                let _ = reply.send(Ok(match request {
                    None => ServerResult::ExtensionCommands(ExtensionCommandList::default()),
                    Some(request) => ServerResult::ExtensionCommand(Box::new(failure(
                        request,
                        "extension is disabled or not configured",
                    ))),
                }));
                return None;
            }
            Err(Unavailable::Child) => {
                let _ = reply.send(match request {
                    None => Ok(ServerResult::ExtensionCommands(
                        ExtensionCommandList::default(),
                    )),
                    Some(_) => Err(protocol(
                        ErrorCode::InvalidRequest,
                        "extensions are available only in root chats",
                    )),
                });
                return None;
            }
            Err(Unavailable::Error(error)) => {
                let _ = reply.send(Err(error));
                return None;
            }
            Err(Unavailable::Diagnostic(error)) => {
                let _ = reply.send(match request {
                    None => Ok(ServerResult::ExtensionCommands(ExtensionCommandList {
                        commands: Vec::new(),
                        diagnostics: vec![format!(
                            "Extensions are unavailable in this chat: {}",
                            error.message
                        )],
                    })),
                    Some(_) => Err(error),
                });
                return None;
            }
        };
        if !self.extensions.command_capacity() {
            let _ = reply.send(Err(protocol(
                ErrorCode::Busy,
                "too many extension commands are running; retry shortly",
            )));
            return None;
        }
        let cancellation = Cancellation::new();
        self.extensions.spawn_command(
            cancellation.clone(),
            run(scope, request, reload, cancellation, reply),
        );
        None
    }

    /// Child chats have no extensions, so listing their commands is not an
    /// error. Any root chat's folder may hold project extensions, so a root
    /// chat gets a scope whether or not a global extension may launch. While
    /// a turn of the chat runs, its processes keep that turn's directory and
    /// environment, so the chat's current binding is read only when none
    /// does.
    async fn extension_scope(
        &mut self,
        session_id: SessionId,
        ephemeral: Option<Arc<EphemeralChat>>,
        launch: Arc<LaunchResources>,
    ) -> Result<ChatScope, Unavailable> {
        let journal = ephemeral
            .as_ref()
            .map_or(&self.journal, |chat| &chat.journal);
        let session = journal
            .get_session(session_id)
            .await
            .map_err(|error| Unavailable::Error(store_error(error)))?;
        if session.parent_id.is_some() {
            return Err(Unavailable::Child);
        }
        // A deleted chat rejects new work until it is restored, so it never
        // starts an extension process. One already open exits when idle.
        if session.archived {
            return Err(Unavailable::Error(protocol(
                ErrorCode::NotFound,
                if ephemeral.is_some() {
                    "This chat was deleted.".to_owned()
                } else {
                    format!(
                        "This chat was deleted. Restore it with quip session unarchive {}.",
                        session.id
                    )
                },
            )));
        }
        // A refresh or directory override made during the turn applies from
        // the first request after it, as it does for the turn's own tools.
        if let Some(scope) = self
            .extensions
            .running_turn_scope(session_id, ephemeral.as_deref())
        {
            return Ok(scope.with_launch(launch.extensions.clone()));
        }
        let global = self.extensions.any_launchable();
        let prepared = match self.prepare_scoped_execution(session, ephemeral, launch.clone()) {
            Ok(prepared) => prepared,
            // A binding that cannot run anything starts none of the folder's
            // extensions either, so without a global one there is nothing
            // to report.
            Err(_) if !global => return Err(Unavailable::Quietly),
            Err(error) => return Err(Unavailable::Diagnostic(error)),
        };
        let context = &prepared.tool_context;
        Ok(self
            .extensions
            .scope(
                session_id,
                &context.cwd,
                &context.environment,
                prepared.ephemeral.as_deref(),
            )
            .with_launch(launch.extensions.clone()))
    }
}

enum Unavailable {
    /// No global extension may launch, and the chat's binding cannot run
    /// any of its folder's.
    Quietly,
    /// Child chats never get extensions.
    Child,
    /// A listing reports this as a diagnostic; a command fails with it.
    Diagnostic(ProtocolError),
    Error(ProtocolError),
}

/// Runs one listing or command. If the client disconnects first, the command
/// is cancelled and still finishes its cleanup before the task ends.
async fn run(
    scope: ChatScope,
    request: Option<ExtensionCommandRequest>,
    reload: bool,
    cancellation: Cancellation,
    mut reply: Reply,
) {
    let work = async {
        match request {
            None => {
                ServerResult::ExtensionCommands(scope.list_commands(reload, &cancellation).await)
            }
            Some(request) => ServerResult::ExtensionCommand(Box::new(
                scope
                    .run_command(
                        &request.extension,
                        &request.command,
                        &request.arguments,
                        &cancellation,
                    )
                    .await,
            )),
        }
    };
    let mut work = std::pin::pin!(work);
    let finished = tokio::select! {
        biased;
        result = &mut work => Some(result),
        () = reply.closed() => None,
    };
    let result = match finished {
        Some(result) => result,
        None => {
            cancellation.cancel();
            work.await
        }
    };
    let _ = reply.send(Ok(result));
}

fn failure(request: ExtensionCommandRequest, message: &str) -> ExtensionCommandOutcome {
    ExtensionCommandOutcome {
        extension: request.extension,
        command: request.command,
        output: String::new(),
        is_error: false,
        panel: None,
        failure: Some(message.into()),
    }
}

fn validate(request: &ExtensionCommandRequest) -> Result<(), ProtocolError> {
    validate_extension_name(&request.extension)
        .and_then(|()| validate_command_name(&request.command))
        .map_err(|error| protocol(ErrorCode::InvalidRequest, error.to_string()))?;
    if request.arguments.len() > MAX_EXTENSION_COMMAND_ARGUMENT_BYTES {
        return Err(protocol(
            ErrorCode::InvalidRequest,
            "extension command arguments exceed 16 KiB",
        ));
    }
    Ok(())
}
