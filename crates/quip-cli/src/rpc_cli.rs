//! Session RPC owns stdin and stdout. Only diagnostics go to stderr.

use crate::{
    ChatTarget, diagnostics,
    exit::{self, CliExit, ExitCode},
    launch_wait::LaunchWait,
    open_named, prepare_chat_setup, print, process_cwd, session_flags,
};
use quip_runtime::settings::{Settings, SettingsError, SettingsStore};
use quip_runtime::{
    RuntimePaths, TOOL_PROCESS_TRUST_REFUSAL, TOOL_PROCESS_VARIABLE,
    chat_setup::ChatSetup,
    rpc::{
        RpcExit, RpcOptions, RpcSelection, RpcSetting, RpcSettings, RpcSignal, RpcStartError,
        serve_rpc,
    },
};
use quip_types::rpc::{RpcError, RpcErrorCode};
use std::{error::Error, fmt, path::PathBuf, sync::Arc};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::mpsc,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// A signal ends a session without a diagnostic.
#[derive(Debug)]
pub(crate) struct End(pub ExitCode);

impl fmt::Display for End {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RPC ended with exit code {}", self.0.code())
    }
}

impl Error for End {}

pub(crate) fn check_prompt<'a>(args: impl Iterator<Item = &'a String>) -> Result<()> {
    let mut prompt = false;
    for arg in args {
        if arg.starts_with('@') {
            return Err(diagnostics::Failure::new(
                "Error: @file arguments are not supported in RPC mode",
            )
            .into());
        }
        prompt = true;
    }
    if prompt {
        return Err(diagnostics::Failure::new(
            "Error: prompt arguments are not supported in RPC mode; send a prompt command",
        )
        .into());
    }
    Ok(())
}

pub(crate) async fn run(
    paths: RuntimePaths,
    mut target: ChatTarget,
    setup: &ChatSetup,
    session_id: Option<&str>,
    verbose: bool,
) -> Result<()> {
    if setup.approve.is_some() && std::env::var_os(TOOL_PROCESS_VARIABLE).is_some() {
        return Err(CliExit::new(ExitCode::Blocked, TOOL_PROCESS_TRUST_REFUSAL).into());
    }
    let cwd = process_cwd()?;
    let mut daemon = LaunchWait::print(false, verbose);
    let fork = matches!(target, ChatTarget::Fork(_));
    let wait = Some(session_flags::TERMINAL_WAIT);
    let named = match &target {
        ChatTarget::Session(value) | ChatTarget::Fork(value) => Some(
            session_flags::find(&paths, value, &cwd, fork, wait)
                .await
                .map_err(selection_error)?,
        ),
        ChatTarget::Resume(None) => {
            return Err(
                "the session picker needs a terminal; use --session ID for RPC mode".into(),
            );
        }
        _ => None,
    };
    let (mut setup, warnings) = match prepare_chat_setup(&paths, setup, &mut daemon).await {
        Ok(prepared) => prepared,
        Err(error) => {
            let resumed = match (&target, &named) {
                (ChatTarget::Resume(Some(id)), _) => Some(*id),
                (ChatTarget::Session(_), Some(named)) => named.chat().map(|chat| chat.id),
                _ => None,
            };
            if let Some(id) = resumed {
                print::check_stored_directory(&paths, id).await?;
            }
            return Err(error);
        }
    };
    drop(warnings);
    setup.initial_id = session_flags::reserve(&paths, session_id, &mut target, wait, &mut daemon)
        .await
        .map_err(selection_error)?;
    let selection = match target {
        ChatTarget::New | ChatTarget::Ephemeral => RpcSelection::New {
            ephemeral: target == ChatTarget::Ephemeral,
        },
        ChatTarget::Resume(Some(id)) => RpcSelection::Existing(id),
        ChatTarget::Session(_) | ChatTarget::Fork(_) => RpcSelection::Existing(
            open_named(&paths, named, fork, setup.initial_id, wait, &mut daemon)
                .await
                .map_err(selection_error)?,
        ),
        ChatTarget::Continue => RpcSelection::Continue,
        ChatTarget::Resume(None) => unreachable!("picker refused before setup"),
    };
    let options = RpcOptions {
        settings: Some(Arc::new(SavedSettings(paths.config.clone()))),
        selection,
        setup,
        cwd,
        tuning: Default::default(),
    };
    let mut interrupts = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    let (send, receive) = mpsc::channel(4);
    let forward = async move {
        loop {
            let next = tokio::select! {
                _ = interrupts.recv() => RpcSignal::Interrupt,
                _ = terminate.recv() => RpcSignal::Terminate { exit_code: 143 },
                _ = hangup.recv() => RpcSignal::Terminate { exit_code: 129 },
            };
            if send.send(next).await.is_err() {
                break;
            }
        }
    };
    let session = serve_rpc(
        &paths,
        options,
        tokio::io::stdin(),
        tokio::io::stdout(),
        receive,
    );
    tokio::pin!(session);
    let outcome = tokio::select! {
        result = &mut session => result,
        () = forward => session.await,
    };
    match outcome.map_err(start_error)? {
        RpcExit::InputClosed | RpcExit::OutputClosed => Ok(()),
        RpcExit::Interrupted => Err(End(ExitCode::CtrlC).into()),
        RpcExit::Terminated { exit_code: 129 } => Err(End(ExitCode::HungUp).into()),
        RpcExit::Terminated { .. } => Err(End(ExitCode::Terminated).into()),
        RpcExit::DaemonIncompatible => Err(End(ExitCode::Blocked).into()),
    }
}

fn selection_error(error: Box<dyn Error>) -> Box<dyn Error> {
    if error
        .downcast_ref::<diagnostics::Failure>()
        .is_some_and(|failure| failure.missing_session())
    {
        return Box::new(CliExit::new(ExitCode::NotFound, error.to_string()));
    }
    error
}

fn start_error(error: RpcStartError) -> CliExit {
    let code = match error {
        RpcStartError::DaemonUnavailable(_) => {
            return CliExit::new(ExitCode::Unreachable, exit::NO_DAEMON);
        }
        RpcStartError::NotFound(_) => ExitCode::NotFound,
        RpcStartError::Incompatible(_) | RpcStartError::Unsupported(_) => ExitCode::Blocked,
        RpcStartError::Busy(_) | RpcStartError::Failed(_) => ExitCode::Error,
    };
    CliExit::new(code, error.to_string())
}

/// Only the four supported preferences can change. The store preserves
/// unrelated concurrent edits and rejects a conflicting save.
#[derive(Debug)]
struct SavedSettings(PathBuf);

impl RpcSettings for SavedSettings {
    fn save(&self, edit: RpcSetting) -> std::result::Result<(), RpcError> {
        let store = SettingsStore::open(&self.0).map_err(settings_error)?;
        let baseline = match store.load() {
            Ok(snapshot) => Some(snapshot.settings),
            Err(SettingsError::Missing) => None,
            Err(error) => return Err(settings_error(error)),
        };
        let mut edited = baseline.clone().unwrap_or_else(Settings::default);
        match edit {
            RpcSetting::AutoCompaction(value) => edited.context.auto_compaction = value,
            RpcSetting::AutoRetry(value) => edited.retry.enabled = value,
            RpcSetting::Steering(mode) => edited.steering_mode = mode,
            RpcSetting::FollowUp(mode) => edited.follow_up_mode = mode,
        }
        match baseline {
            Some(original) if original == edited => return Ok(()),
            Some(original) => store.update_live(&original, &edited),
            None => store.initialize(edited),
        }
        .map_err(settings_error)?;
        Ok(())
    }
}

fn settings_error(error: SettingsError) -> RpcError {
    match error {
        SettingsError::OfflineUpdate => RpcError::new(RpcErrorCode::Conflict, error.to_string()),
        SettingsError::AlreadyExists | SettingsError::Conflict => RpcError::new(
            RpcErrorCode::Conflict,
            "Settings changed during this request",
        ),
        _ => RpcError::new(
            RpcErrorCode::Internal,
            "Could not save settings. Check the settings file and its permissions.",
        ),
    }
}
