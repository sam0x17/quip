//! Per-user daemon and bounded local IPC transport.

#[cfg(not(unix))]
compile_error!("quip-runtime currently supports macOS and Linux");

#[cfg(feature = "bench")]
#[doc(hidden)]
pub mod bench;
pub mod binding;
mod environment;
#[cfg(any(feature = "client", test))]
mod framing;
mod lifecycle;
mod paths;

#[cfg(feature = "server")]
mod browser;
mod build_identity;
#[cfg(feature = "server")]
pub mod capacity;
#[cfg(feature = "server")]
mod chat_memory;
#[cfg(feature = "client")]
pub mod chat_setup;
#[cfg(feature = "client")]
pub mod checkout;
#[cfg(feature = "client")]
mod client;
#[cfg(feature = "server")]
mod context_page;
#[cfg(feature = "client")]
pub mod daemon_state;
#[cfg(feature = "server")]
pub mod engine;
#[cfg(feature = "server")]
mod environment_purge;
#[cfg(feature = "server")]
mod ephemeral;
#[cfg(feature = "server")]
mod execution;
#[cfg(feature = "server")]
mod extensions;
#[cfg(feature = "client")]
mod gent_paths;
#[cfg(feature = "server")]
mod interchange;
#[cfg(feature = "client")]
pub use gent_paths::{VerifiedGentLaunch, trusted_gent_launch};
#[cfg(feature = "client")]
pub mod interchange_client;
#[cfg(feature = "client")]
mod interchange_export;
#[cfg(feature = "client")]
mod interchange_import;
#[cfg(feature = "server")]
mod interchange_render;
#[cfg(feature = "server")]
mod journal;
#[cfg(feature = "server")]
mod live;
#[cfg(feature = "server")]
mod mcp;
#[cfg(feature = "server")]
pub mod migration;
#[cfg(feature = "client")]
pub mod model_select;
#[cfg(feature = "server")]
pub mod models;
#[cfg(feature = "client")]
pub mod perf_trace;
#[cfg(feature = "server")]
mod preparation;
#[cfg(feature = "client")]
pub mod prompt;
#[cfg(feature = "server")]
mod prompt_inspection;
#[cfg(feature = "server")]
mod resources;
#[cfg(feature = "client")]
pub mod rpc;
#[cfg(feature = "server")]
mod server;
/// Claude as this process's environment and working directory resolve it,
/// for `quip provider`, `quip doctor` and the CLI's model flags (EP §6.8,
/// §8.2).
#[cfg(feature = "server")]
pub mod providers {
    pub use crate::execution::external::checks::*;
    pub use crate::execution::external::codex_report::*;
    pub use crate::execution::external::gateway::{
        ROUTE_TTL as CLAUDE_GATEWAY_ROUTE_TTL, ROUTES_FILE as CLAUDE_GATEWAY_ROUTES_FILE,
        RememberedRoute as ClaudeGatewayRoute, RouteKey as ClaudeGatewayRouteKey,
        claude_gateway_lines, claude_gateway_route, date_of,
    };
    pub use crate::execution::external::report::*;
    pub use crate::execution::external::rows::*;
    pub use quip_external_config::claude::transport::{
        LoginKind as ClaudeLoginKind, SessionEnabled as ClaudeSessionEnabled, SessionHint,
        SessionPlan, SessionProfile, SettingSources, TransportChoice as ClaudeTransportChoice,
    };
    pub use quip_external_config::codex::catalog::CatalogSource;
    pub use quip_external_config::command::stop_all as stop_credential_commands;
    pub use quip_external_config::{EnvView, Notice, ProcessSpawner, Spawner};
    pub use quip_models::wire::anthropic::Reachability;
    pub use quip_models::wire::claude_session::STATE_DIR as CLAUDE_SESSION_STATE_DIR;
}
#[cfg(feature = "server")]
pub mod service;
#[cfg(feature = "server")]
mod session_cards;
#[cfg(feature = "client")]
pub mod session_reference;
#[cfg(feature = "server")]
pub mod settings;
#[cfg(feature = "server")]
mod state;
#[cfg(all(test, feature = "server"))]
mod test_support;
#[cfg(feature = "server")]
mod transfer;
#[cfg(feature = "client")]
mod transfer_client;
#[cfg(feature = "server")]
pub mod trust;
#[cfg(feature = "client")]
pub mod turn;
#[cfg(feature = "server")]
pub mod update_queue;
#[cfg(feature = "server")]
pub mod utilities;

#[cfg(feature = "server")]
pub use browser::LightpandaConfig;
pub use build_identity::{BuildIdentity, build_identity};
#[cfg(feature = "client")]
#[doc(hidden)]
pub use client::proxy_ipc as proxy_rpc;
#[cfg(feature = "client")]
pub use client::{
    Client, NEWER_DAEMON_HINT, TOOL_PROCESS_TRUST_REFUSAL, TOOL_PROCESS_VARIABLE, proxy_ipc,
    reconciliation, refused_as_older, refused_unread,
};
pub use environment::{EnvironmentStore, NameDiff, SessionCreation};
#[cfg(feature = "server")]
pub use environment_purge::{SnapshotSurvey, list_offline, purge_offline, survey_offline};
#[cfg(feature = "server")]
pub use execution::{ExecutionConfig, JobConfig, MediaInstaller};
#[cfg(feature = "client")]
pub use lifecycle::{abort_shutdown, commit_shutdown, lifecycle_status, prepare_shutdown};
pub use lifecycle::{goals_paused_notice, read_shutdown_receipt};
pub use paths::RuntimePaths;
#[cfg(feature = "server")]
pub use quip_agent::executor::RetryPolicy;
pub use quip_types::AgentSettings;
#[cfg(feature = "server")]
pub use server::{ReadyCallback, ServeOptions, serve, serve_with_executor, serve_with_options};
#[cfg(feature = "server")]
pub use settings::{
    APPLIED_RECORD_VERSION, AppliedSettings, AppliedState, ApplyClass, AuthReference,
    CapacitySettings, CredentialMode, ExecutionSettings, ExternalProtocol, ExternalQwenSettings,
    LiveSettings, MAX_SETTINGS_BYTES, MAX_SYSTEM_PROMPT_BYTES, ManagedOmlxSettings, RetrySettings,
    SETTINGS_SCHEMA_VERSION, Settings, SettingsBaseline, SettingsChange, SettingsError,
    SettingsResult, SettingsSnapshot, SettingsStamp, SettingsStore, SkillPreferences,
    applied_state,
};
#[cfg(feature = "server")]
pub use state::{RebindChange, RebindOptions, RebindReport, StateGuard};
#[cfg(feature = "server")]
pub use transfer::render_session_file;
#[cfg(feature = "client")]
pub use transfer_client::{
    ExportedSession, commit_import, default_export_name, export_session, import_directory,
    import_session, missing_import_directory, normalize_path, stage_import,
};

#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("invalid local protocol data: {0}")]
    Json(#[from] serde_json::Error),
    #[error("local protocol frame exceeds the size limit")]
    FrameTooLarge,
    #[error("local peer belongs to another user")]
    ForeignPeer,
    #[error("{0}")]
    State(String),
    /// The state directory is bound to other paths; the message names the
    /// offline rebind command.
    #[error("{0}")]
    BindingMismatch(Box<binding::BindingMismatch>),
    #[error(transparent)]
    Remote(#[from] quip_types::ProtocolError),
    #[error("daemon worker stopped")]
    WorkerStopped,
    /// A persistent chat a client selected has no directory to run in: its
    /// stored working directory is gone and no directory override that
    /// exists stands in for it. Each client words this for its user.
    #[error("stored session working directory does not exist: {cwd}")]
    MissingStoredDirectory {
        session_id: quip_types::SessionId,
        cwd: String,
    },
}

pub type Result<T> = std::result::Result<T, RuntimeError>;

pub fn now_ms() -> quip_types::TimestampMs {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u128::from(u64::MAX)) as u64
}
