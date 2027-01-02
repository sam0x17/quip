pub mod browser;
mod common;
pub mod extension;
mod files;
mod gate;
mod git;
pub mod launch_check;
#[cfg(feature = "mcp")]
pub mod mcp;
pub mod process;
mod search;
mod shell;
mod shell_guard;
use quip_types::spawning;
mod spool;
mod tool_process;

pub(crate) use common::*;
pub use files::{real_path, write_target};
pub(crate) use gate::encode_exec_gate;
pub use gate::{MAX_EXEC_GATE_BYTES, exec_shell_gate, exec_shell_gate_with_path};
pub use git::{GitIntegrateArgs, GitWorktree, GitWorktreeArgs, GitWorktreeResult};
pub use shell::{BackgroundJob, JOB_TAIL_BYTES, JobEnd, SpooledJob, private_command};
pub use shell_guard::run_shell_guard;
pub use spool::{JOB_SPOOL_COMMAND, Spool, SpooledOutput, run_job_spool};
pub use tool_process::{is_tool_process, track_tool_job};

use crate::{ToolError, ToolResult};
use quip_types::{BlobRef, ProcessIdentity, ToolDefinition};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::{
    ffi::OsString,
    future::Future,
    io::Read,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};
pub use tokio_util::sync::CancellationToken as Cancellation;

/// Edges that may split a value in a captured stream or its inline preview.
#[derive(Clone, Copy, Default)]
pub struct CaptureEdges {
    pub cut_start: bool,
    pub cut_end: bool,
}

impl CaptureEdges {
    // A range can omit either edge even if the entire range fits in the
    // attachment. A stopped shell can drain its pipes after a partial write.
    fn captured(details: &Value, limited: bool) -> Self {
        Self {
            cut_start: details["byte_offset"].as_u64().is_some_and(|n| n > 0)
                || details["offset"].as_u64().is_some_and(|n| n > 1),
            cut_end: limited
                || details["has_more"] == true
                || details["output_complete"] == false
                || details["timed_out"] == true
                || details["setup_timed_out"] == true
                || details["cancelled"] == true
                || details["background_interrupted"] == true,
        }
    }

    /// Only shells keep a tail. Other native captures keep the head.
    pub fn preview(details: &Value) -> Self {
        let mut edges = Self::captured(details, details["output_limit"] == true);
        if details["display_truncated"] == true {
            if details["exit_code"].is_number() {
                edges.cut_start = true;
            } else {
                edges.cut_end = true;
            }
        }
        edges
    }
}

/// Storage is supplied by the runtime; native tools never own a session journal.
pub trait ArtifactSink: Send + Sync {
    /// Raw tool output must stay in memory through capture and publication.
    fn is_ephemeral(&self) -> bool {
        false
    }

    /// Choose raw staging before the command starts. A persistent sink
    /// can still require in-memory staging when its policy may change.
    fn keep_capture_in_memory(&self) -> bool {
        self.is_ephemeral()
    }

    fn store(
        &self,
        media_type: &str,
        reader: &mut dyn Read,
        max_bytes: u64,
    ) -> Result<BlobRef, ToolError>;

    /// Store the captured bytes, independently of any shorter preview.
    /// A filtering sink needs to distinguish a cut edge from confirmed EOF.
    fn store_capture(
        &self,
        reader: &mut dyn Read,
        max_bytes: u64,
        _edges: CaptureEdges,
    ) -> Result<BlobRef, ToolError> {
        self.store("application/octet-stream", reader, max_bytes)
    }

    /// Verify the reference's length/digest before returning its bytes.
    fn open(&self, reference: &BlobRef) -> Result<Box<dyn Read + Send>, ToolError>;
}

pub type ObserverFuture<'a> = Pin<Box<dyn Future<Output = Result<(), ToolError>> + Send + 'a>>;

/// Called after spawn, while the execution still owns and can stop its process.
/// The caller must durably record StartTool before invoking NativeTools::execute.
pub trait ProcessObserver: Send + Sync {
    fn spawned(&self, process: ProcessIdentity) -> ObserverFuture<'_>;

    /// Recheck authorization after writing a private command's public frame,
    /// immediately before each attempt to send its grant byte. A blocked
    /// pipe can require another check of the same already reserved grant.
    /// Ordinary commands never call this hook.
    fn before_private_grant(&self) -> ObserverFuture<'_> {
        Box::pin(async { Ok(()) })
    }

    /// A live display can observe captured stdout and stderr before the final result.
    fn output(&self, _bytes: &[u8]) {}

    /// The command could not detach. It can still be adopted if a slot opens.
    fn retained_in_foreground(&self) {}
}

pub type JobFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Facts safe to put next to a request's clock. Commands, labels and
/// output can contain secrets or instructions and stay out of this hint.
#[derive(Clone, Copy, Debug)]
pub struct ActiveJob {
    pub id: quip_types::JobId,
    /// Time since launch, including time spent in the foreground.
    /// Hosts that only report IDs omit elapsed time and both flags.
    pub elapsed: Option<Duration>,
    pub monitor: bool,
    pub no_timeout: bool,
}

/// Keeps a long `bash` command running in the background after its call
/// settles, so the call's turn can go on. The runtime decides when a call
/// should detach and owns the job afterwards.
pub trait JobHost: Send + Sync {
    /// Whether the model may request immediate adoption. Other hosts keep
    /// their own timing and readiness rules unless they opt in.
    fn allows_background_request(&self) -> bool {
        false
    }

    /// This host can deliver a monitor's output while the job runs.
    fn allows_monitor(&self) -> bool {
        false
    }

    /// Filter a provisional preview before the shell quotes it as JSON.
    /// The command can still be writing, including part of a credential.
    fn filter_preview(&self, _text: &mut String, _cut_start: bool) {}

    /// Best-effort snapshot of the jobs still tracked in this chat.
    /// A missing snapshot must never delay a model request.
    fn active_job_ids(&self) -> Option<Vec<quip_types::JobId>> {
        None
    }

    /// The same nonblocking snapshot, with more detail when available.
    fn active_jobs(&self) -> Option<Vec<ActiveJob>> {
        Some(
            self.active_job_ids()?
                .into_iter()
                .map(|id| ActiveJob {
                    id,
                    elapsed: None,
                    monitor: false,
                    no_timeout: false,
                })
                .collect(),
        )
    }

    /// A one-line preview of a recorded command, filtered before truncation.
    fn command_preview(&self, _command: &str) -> String {
        String::new()
    }

    /// How long a call runs before it may detach automatically.
    fn detach_after(&self) -> Duration;

    /// Resolves once the call should detach.
    fn wanted(&self) -> JobFuture<'_, ()>;

    /// A host that distinguishes user input from other wakeups can act
    /// on that input before the usual grace period for short commands.
    fn wanted_after(&self, after: tokio::time::Instant) -> JobFuture<'_, ()> {
        Box::pin(async move {
            tokio::time::sleep_until(after).await;
            self.wanted().await;
        })
    }

    /// Takes the running command and returns the job's ID, or gives the
    /// command back when it may not detach. Monitor commands wait for
    /// launch until this returns. Set up the reader without waiting for
    /// its first byte. A refused monitor never runs. Only a definite capacity
    /// refusal marked with [BackgroundJob::wait_for_slot] may be retried.
    fn adopt(&self, job: BackgroundJob) -> JobFuture<'_, Result<String, BackgroundJob>>;
}

#[derive(Clone, Debug)]
pub struct ToolLimits {
    pub max_inline_bytes: usize,
    pub max_inline_lines: usize,
    pub max_artifact_bytes: u64,
    pub max_file_bytes: u64,
    pub max_search_entries: usize,
    pub max_search_bytes: u64,
    pub max_search_path_bytes: usize,
    pub max_line_bytes: usize,
    /// Budget for bounded tools and shell startup. Shell execution has its own optional timeout.
    pub max_execution_time: Duration,
}

impl Default for ToolLimits {
    fn default() -> Self {
        Self {
            max_inline_bytes: 50 * 1024,
            max_inline_lines: 2000,
            max_artifact_bytes: 64 * 1024 * 1024,
            max_file_bytes: 64 * 1024 * 1024,
            max_search_entries: 100_000,
            max_search_bytes: 512 * 1024 * 1024,
            max_search_path_bytes: 16 * 1024 * 1024,
            max_line_bytes: 1024 * 1024,
            max_execution_time: Duration::from_secs(120),
        }
    }
}

impl ToolLimits {
    pub fn validate(&self) -> Result<(), ToolError> {
        if !(128..=128 * 1024).contains(&self.max_inline_bytes)
            || !(1..=10_000).contains(&self.max_inline_lines)
            || self.max_artifact_bytes < self.max_inline_bytes as u64
            || self.max_file_bytes == 0
            || self.max_search_entries == 0
            || self.max_search_bytes == 0
            || self.max_search_path_bytes == 0
            || self.max_line_bytes == 0
            || self.max_execution_time.is_zero()
        {
            return Err(ToolError::Invalid("invalid tool resource limits".into()));
        }
        Ok(())
    }
}

/// Environment values may contain credentials, so this type deliberately has no Debug.
#[derive(Clone)]
pub struct ToolContext {
    pub cwd: PathBuf,
    pub shell: PathBuf,
    /// The installed quip executable or a helper implementing `__exec-gate`.
    pub exec_helper: PathBuf,
    pub environment: Vec<(OsString, OsString)>,
    pub limits: ToolLimits,
    pub artifacts: Arc<dyn ArtifactSink>,
    pub process_observer: Arc<dyn ProcessObserver>,
    /// Where a long `bash` call may detach to; `None` keeps every call in
    /// the foreground.
    pub jobs: Option<Arc<dyn JobHost>>,
}

/// The variable naming the chat that a tool or a user shell command runs for,
/// as `CODEX_THREAD_ID` does in Codex. The chat id is not a secret.
pub const SESSION_ID_VARIABLE: &str = "QUIP_SESSION_ID";

/// The variables that point a `quip` client at a daemon's state and
/// configuration directories, as `--state-dir` and `--config-dir` do.
pub const STATE_DIR_VARIABLE: &str = "QUIP_HOME";
pub const CONFIG_DIR_VARIABLE: &str = "QUIP_CONFIG_HOME";

/// The variable that tells a stdio MCP server process it serves exactly one
/// chat, the one `QUIP_SESSION_ID` names. Quip sets it to
/// [`MCP_CHAT_SCOPE`] for a server configured with one connection per chat
/// and removes it from every other server's environment, whatever the
/// captured environment or the server's settings hold.
pub const MCP_SCOPE_VARIABLE: &str = "QUIP_MCP_SCOPE";
/// The only value Quip gives [`MCP_SCOPE_VARIABLE`].
pub const MCP_CHAT_SCOPE: &str = "chat";

impl ToolContext {
    /// Names the chat in the environment of every process this context
    /// starts, replacing any value captured from the client (a client run
    /// inside another chat's shell carries that chat's id).
    pub fn set_session_id(&mut self, id: &str) {
        self.set_variable(SESSION_ID_VARIABLE, id);
    }

    /// Points a `quip` that a process of this context runs at the daemon
    /// that owns the chat, whose directories are `state` and `config`. The
    /// captured client environment may name another daemon, or none when
    /// the daemon was started with flags, and `QUIP_SESSION_ID` means
    /// nothing to another daemon.
    pub fn set_quip_dirs(&mut self, state: &Path, config: &Path) {
        self.set_variable(STATE_DIR_VARIABLE, state);
        self.set_variable(CONFIG_DIR_VARIABLE, config);
    }

    /// Sets one variable, replacing any captured value.
    fn set_variable(&mut self, name: &str, value: impl Into<OsString>) {
        self.environment.retain(|(key, _)| key.as_os_str() != name);
        self.environment.push((name.into(), value.into()));
    }

    pub fn validate(&self) -> Result<(), ToolError> {
        self.limits.validate()?;
        if !self.cwd.is_absolute() || !self.cwd.is_dir() {
            return Err(ToolError::Invalid(
                "working directory must be an existing absolute directory".into(),
            ));
        }
        Ok(())
    }
}

/// Reuse one instance across sessions to serialize native file replacements.
#[derive(Default)]
pub struct NativeTools {
    guard_model_shells: bool,
    file_mutations: Mutex<()>,
    git_mutations: tokio::sync::Mutex<()>,
}

impl NativeTools {
    pub fn new() -> Self {
        Self::default()
    }

    /// Use an exec helper that also implements `__shell-guard`. A
    /// foreground model command stops with the daemon until a job host
    /// explicitly accepts it for reattachment.
    pub fn with_shell_guard(mut self) -> Self {
        self.guard_model_shells = true;
        self
    }

    pub fn definitions(&self) -> Vec<ToolDefinition> {
        definitions()
    }

    /// A user-entered command retains a process-group owner across daemon death.
    pub async fn user_shell(
        &self,
        command: String,
        context: &ToolContext,
        cancellation: Cancellation,
    ) -> Result<ToolResult, ToolError> {
        context.validate()?;
        shell::bash(
            crate::BashArgs {
                command,
                timeout: None,
                background: false,
                monitor: None,
                every_seconds: None,
                report_each: false,
            },
            context,
            cancellation,
            shell::Shell::User,
        )
        .await
    }

    /// No implicit retries or journal writes occur here. A caller cancelling this
    /// future must preserve its already-recorded invocation until reconciled.
    pub async fn execute(
        &self,
        name: &str,
        arguments: Value,
        context: &ToolContext,
        cancellation: Cancellation,
    ) -> Result<ToolResult, ToolError> {
        context.validate().map_err(|error| match name {
            "bash" => shell::preflight_error(error),
            "write" => files::write_preflight_error(error),
            _ => error,
        })?;
        // bash checks cancellation at admission and records a refusal if
        // the model's command could not yet have run.
        if name != "bash" {
            check_cancelled(&cancellation)?;
        }
        match name {
            "read" => files::read(parse(arguments)?, context, &cancellation),
            "write" | "edit" => {
                let _guard = self.file_mutations.lock().map_err(|_| {
                    ToolError::Uncertain("native file mutation lock was poisoned".into())
                })?;
                check_cancelled(&cancellation)?;
                if name == "write" {
                    files::write(
                        parse(arguments).map_err(files::write_preflight_error)?,
                        context,
                        &cancellation,
                    )
                } else {
                    files::edit(
                        parse(quip_types::normalize_edit_arguments(arguments))
                            .map_err(files::preflight_error)?,
                        context,
                        &cancellation,
                    )
                }
            }
            "bash" => {
                if arguments
                    .get("monitor")
                    .is_some_and(|label| !label.is_null())
                    && arguments.get("background") == Some(&Value::Bool(false))
                {
                    return Err(shell::preflight_error(ToolError::Invalid(
                        "A monitor runs in the background. Omit background=false".into(),
                    )));
                }
                shell::bash(
                    parse(arguments).map_err(shell::preflight_error)?,
                    context,
                    cancellation,
                    shell::Shell::Agent {
                        guarded: self.guard_model_shells,
                    },
                )
                .await
            }
            "grep" => search::grep(parse(arguments)?, context, &cancellation),
            "find" => search::find(parse(arguments)?, context, &cancellation),
            "ls" => search::ls(parse(arguments)?, context, &cancellation),
            _ => Err(ToolError::Invalid(format!("unknown native tool: {name}"))),
        }
    }
}

fn parse<T: DeserializeOwned>(value: Value) -> Result<T, ToolError> {
    serde_json::from_value(value)
        .map_err(|_| ToolError::Invalid("arguments do not match the tool schema".into()))
}

fn definitions() -> Vec<ToolDefinition> {
    use serde_json::json;
    let blob = json!({"type":"object","properties":{"sha256":{"type":"string"},"byte_length":{"type":"integer","minimum":0},"media_type":{"type":"string"}},"required":["sha256","byte_length","media_type"],"additionalProperties":false});
    let definitions = [
        (
            "read",
            "Read a file or blob. Export charts as PNG. Show PNG, JPEG, GIF or WebP inline with path alone. If image reading is disabled, Quip still saves the preview in chat. Use offset/limit for lines (1-based) or byte_offset/byte_limit for bytes.",
            json!({"path":{"type":"string"},"blob":blob,"offset":{"type":"integer","minimum":1},"limit":{"type":"integer","minimum":1},"byte_offset":{"type":"integer","minimum":0},"byte_limit":{"type":"integer","minimum":1}}),
            vec![],
        ),
        (
            "write",
            "Write UTF-8 text to a file, creating parent directories as needed. Existing content is replaced atomically.",
            json!({"path":{"type":"string"},"content":{"type":"string"}}),
            vec!["path", "content"],
        ),
        (
            "edit",
            "Each oldText must match the original file exactly once, including whitespace. Batch disjoint edits. Combine dependent changes into one replacement. If any match fails, nothing is applied. Read the indicated lines before retrying.",
            json!({"path":{"type":"string"},"edits":{"type":"array","minItems":1,"items":{"type":"object","properties":{"oldText":{"type":"string","minLength":1},"newText":{"type":"string"}},"required":["oldText","newText"],"additionalProperties":false}}}),
            vec!["path", "edits"],
        ),
        (
            "bash",
            "Chat cwd, $SHELL or sh. Run scoped rg (text) or rg --files (paths) in foreground with timeout=10 seconds. If slow or empty, narrow or change the query. Use scoped grep/find only if rg is missing. Quote zsh globs and = prefixes (rg --files -g '*.yml' src, echo '===LOG==='). Reserve background=true for independent long jobs. Final checks foreground. No nohup/disown/&. Group ends on exit. Requested watch in saved chat: monitor=label. Stream or repeat read-only via every_seconds from now (1–1800s, default timeout 300s, 120 events). One line/check, prefix problems '! '. End turn. Report changes, problems and final summary. report_each=true only on request. Wait via wake_timer or agent_wait kind=child or kind=timer, never sleep/poll.",
            json!({"command":{"type":"string"},"timeout":{"type":"number","exclusiveMinimum":0},"background":{"type":"boolean"},"monitor":{"type":"string","minLength":1,"maxLength":120},"every_seconds":{"type":"integer","minimum":1,"maximum":1800},"report_each":{"type":"boolean"}}),
            vec!["command"],
        ),
        (
            "grep",
            "Bounded foreground regex or literal search with paths and line numbers. Honors ignore files, includes hidden files and skips Git metadata.",
            json!({"pattern":{"type":"string"},"path":{"type":"string"},"glob":{"type":"string"},"ignoreCase":{"type":"boolean"},"literal":{"type":"boolean"},"context":{"type":"integer","minimum":0},"limit":{"type":"integer","minimum":1}}),
            vec!["pattern"],
        ),
        (
            "find",
            "Find files by glob relative to a directory, respecting ignore files. A pattern without a slash matches basenames at any depth.",
            json!({"pattern":{"type":"string"},"path":{"type":"string"},"limit":{"type":"integer","minimum":1}}),
            vec!["pattern"],
        ),
        (
            "ls",
            "List directory entries including dotfiles, sorted by name. Directories have a trailing slash.",
            json!({"path":{"type":"string"},"limit":{"type":"integer","minimum":1}}),
            vec![],
        ),
    ];
    definitions.into_iter().map(|(name, description, properties, required)| {
        let mut parameters = json!({"type":"object","properties":properties,"required":required,"additionalProperties":false});
        if name == "read" {
            parameters["oneOf"] = json!([{"required":["path"],"not":{"required":["blob"]}},{"required":["blob"],"not":{"required":["path"]}}]);
        }
        ToolDefinition { name: name.into(), description: description.into(), parameters }
    }).collect()
}
