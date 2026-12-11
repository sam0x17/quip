//! Typed 0.175.0 answers and inbound messages for the methods the pipe uses
//! (CP §4.2, §8.1). Fields the pipe has no use for are skipped while parsing.

use std::path::PathBuf;

use serde::Deserialize;
use serde_json::{Value, value::RawValue};

use crate::error::{CloseReason, Error};
use crate::rpc::{RequestId, ThreadId, TurnId};

/// `initialize`'s answer.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerInfo {
    /// The daemon's process-wide user agent, such as
    /// `codex_vscode/0.175.0 (Mac OS 15.1; arm64) xterm (quip; 0.1.0)`.
    pub user_agent: String,
    /// The `CODEX_HOME` the daemon serves.
    pub codex_home: PathBuf,
    pub platform_family: String,
    pub platform_os: String,
}

impl ServerInfo {
    /// The daemon's Codex version, from its user agent.
    pub fn codex_version(&self) -> Option<CodexVersion> {
        let (_, version) = self.agent_prefix()?.rsplit_once('/')?;
        CodexVersion::parse(version)
    }

    /// The originator the daemon's requests carry: the first originating
    /// client that initialized after it started, possibly Quip (CP §14.4).
    pub fn originator(&self) -> Option<&str> {
        let (originator, _) = self.agent_prefix()?.rsplit_once('/')?;
        Some(originator)
    }

    fn agent_prefix(&self) -> Option<&str> {
        let prefix = match self.user_agent.split_once(" (") {
            Some((prefix, _)) => prefix,
            None => self.user_agent.split_whitespace().next()?,
        };
        Some(prefix)
    }
}

/// A Codex release number, as `MAJOR.MINOR.PATCH` with an optional
/// pre-release tag.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct CodexVersion {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Option<String>,
}

impl CodexVersion {
    pub fn parse(text: &str) -> Option<Self> {
        let (core, pre) = match text.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (text, None),
        };
        let mut parts = core.split('.').map(|part| {
            (!part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
                .then(|| part.parse().ok())
                .flatten()
        });
        let version = Self {
            major: parts.next()??,
            minor: parts.next()??,
            patch: parts.next()??,
            pre: match pre {
                Some(pre)
                    if !pre.is_empty()
                        && pre
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'.') =>
                {
                    Some(pre.to_owned())
                }
                Some(_) => return None,
                None => None,
            },
        };
        parts.next().is_none().then_some(version)
    }
}

impl std::fmt::Display for CodexVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if let Some(pre) = &self.pre {
            write!(f, "-{pre}")?;
        }
        Ok(())
    }
}

/// What `thread/start` answered (CP §4.2's checks compare these with the
/// request).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadStarted {
    pub thread_id: ThreadId,
    pub ephemeral: bool,
    pub model: String,
    pub model_provider: String,
    pub service_tier: Option<String>,
    pub cwd: PathBuf,
    /// The instruction files Codex loaded: at most the global AGENTS.md.
    pub instruction_sources: Vec<PathBuf>,
    /// `never` as Quip asks; `None` for any structured policy.
    pub approval_policy: Option<String>,
    /// The sandbox policy's type, `readOnly` as Quip asks.
    pub sandbox: String,
    pub reasoning_effort: Option<String>,
}

impl ThreadStarted {
    pub(crate) fn parse(result: &RawValue) -> Result<Self, Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Response {
            thread: Thread,
            model: String,
            model_provider: String,
            #[serde(default)]
            service_tier: Option<String>,
            cwd: PathBuf,
            #[serde(default)]
            instruction_sources: Vec<PathBuf>,
            approval_policy: Value,
            sandbox: Sandbox,
            #[serde(default)]
            reasoning_effort: Option<String>,
        }
        #[derive(Deserialize)]
        struct Thread {
            id: ThreadId,
            #[serde(default)]
            ephemeral: bool,
        }
        #[derive(Deserialize)]
        struct Sandbox {
            #[serde(rename = "type")]
            kind: String,
        }
        let response: Response = serde_json::from_str(result.get())
            .map_err(|error| Error::malformed("thread/start", &error))?;
        Ok(Self {
            thread_id: response.thread.id,
            ephemeral: response.thread.ephemeral,
            model: response.model,
            model_provider: response.model_provider,
            service_tier: response.service_tier,
            cwd: response.cwd,
            instruction_sources: response.instruction_sources,
            approval_policy: response.approval_policy.as_str().map(str::to_owned),
            sandbox: response.sandbox.kind,
            reasoning_effort: response.reasoning_effort,
        })
    }

    /// The thread id alone, for the router.
    pub(crate) fn thread_id(result: &RawValue) -> Option<ThreadId> {
        #[derive(Deserialize)]
        struct Response {
            thread: Thread,
        }
        #[derive(Deserialize)]
        struct Thread {
            id: ThreadId,
        }
        serde_json::from_str::<Response>(result.get())
            .ok()
            .map(|response| response.thread.id)
    }
}

/// `turn/start`'s answer: the new turn's id.
pub(crate) fn turn_started(result: &RawValue) -> Result<TurnId, Error> {
    #[derive(Deserialize)]
    struct Response {
        turn: Turn,
    }
    #[derive(Deserialize)]
    struct Turn {
        id: TurnId,
    }
    serde_json::from_str::<Response>(result.get())
        .map(|response| response.turn.id)
        .map_err(|error| Error::malformed("turn/start", &error))
}

/// `thread/unsubscribe`'s answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnsubscribeStatus {
    Unsubscribed,
    NotSubscribed,
    /// The thread had already unloaded.
    NotLoaded,
}

pub(crate) fn unsubscribed(result: &RawValue) -> Result<UnsubscribeStatus, Error> {
    #[derive(Deserialize)]
    struct Response {
        status: String,
    }
    let response: Response = serde_json::from_str(result.get())
        .map_err(|error| Error::malformed("thread/unsubscribe", &error))?;
    match response.status.as_str() {
        "unsubscribed" => Ok(UnsubscribeStatus::Unsubscribed),
        "notSubscribed" => Ok(UnsubscribeStatus::NotSubscribed),
        "notLoaded" => Ok(UnsubscribeStatus::NotLoaded),
        _ => Err(Error::Malformed {
            method: "thread/unsubscribe",
            detail: "unknown status".into(),
        }),
    }
}

/// What arrives on a thread's route.
#[derive(Clone, Debug, PartialEq)]
pub enum ThreadEvent {
    Notification(ThreadNotification),
    /// An `item/tool/call` request, held until Quip answers it with
    /// [`Connection::answer_tool_call`](crate::Connection::answer_tool_call).
    ToolCall(ToolCall),
    /// The connection closed. Nothing more arrives on this route.
    Closed(CloseReason),
}

/// A thread's notifications (CP §8.1).
#[derive(Clone, Debug, PartialEq)]
pub enum ThreadNotification {
    TurnStarted {
        turn_id: TurnId,
    },
    TurnCompleted {
        turn_id: TurnId,
        status: TurnStatus,
        error: Option<TurnError>,
    },
    AgentMessageDelta {
        turn_id: TurnId,
        item_id: String,
        delta: String,
    },
    ReasoningSummaryDelta {
        turn_id: TurnId,
        item_id: String,
        delta: String,
        summary_index: i64,
    },
    ReasoningTextDelta {
        turn_id: TurnId,
        item_id: String,
        delta: String,
        content_index: i64,
    },
    /// `rawResponseItem/completed`: an output item exactly as the backend
    /// sent it, or a pre-flight echo when `turn_id` is `auto-compact-0`.
    RawItemCompleted {
        turn_id: TurnId,
        item: Value,
    },
    /// `rawResponse/completed`: one upstream response finished.
    RawResponseCompleted {
        turn_id: TurnId,
        response_id: String,
        usage: Option<TokenUsage>,
    },
    TokenUsage {
        turn_id: TurnId,
        last: TokenUsage,
        model_context_window: Option<i64>,
    },
    Error {
        turn_id: TurnId,
        error: TurnError,
        will_retry: bool,
    },
    McpServerStartup {
        name: String,
        status: String,
    },
    ModelRerouted {
        turn_id: TurnId,
        from_model: String,
        to_model: String,
    },
    /// `thread/closed`: the thread unloaded.
    ThreadClosed,
    /// `serverRequest/resolved`: Codex settled one of its requests on this
    /// thread without Quip's answer, such as a held tool call. An answer
    /// sent now is ignored.
    ServerRequestResolved {
        request_id: RequestId,
    },
    /// A known notification for this thread whose body didn't parse.
    Malformed {
        method: &'static str,
    },
}

/// A turn's end state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnStatus {
    Completed,
    Interrupted,
    Failed,
    InProgress,
    Unknown,
}

/// A turn's or an error notification's error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnError {
    /// Codex's message, made fit to show ([`crate::daemon_text`]) but
    /// not cut: it can carry the upstream body and the request URL.
    pub message: String,
    pub info: Option<ErrorInfo>,
}

/// `codexErrorInfo`: Codex's error class, such as `usageLimitExceeded` or
/// `httpConnectionFailed`, with the upstream HTTP status when it has one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ErrorInfo {
    pub kind: String,
    pub http_status_code: Option<u16>,
}

/// Token counts for one response, or for the thread so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    #[serde(default)]
    pub total_tokens: i64,
    #[serde(default)]
    pub input_tokens: i64,
    #[serde(default)]
    pub cached_input_tokens: i64,
    #[serde(default)]
    pub output_tokens: i64,
    #[serde(default)]
    pub reasoning_output_tokens: i64,
}

/// An `item/tool/call` request: the model called one of Quip's tools.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolCall {
    /// The request's id, for the answer.
    pub request_id: RequestId,
    pub turn_id: TurnId,
    pub call_id: String,
    pub namespace: Option<String>,
    /// The name as the model called it, before
    /// [`decode_name`](crate::tools::decode_name).
    pub tool: String,
    pub arguments: Value,
}

/// Connection-wide events (CP §13).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionEvent {
    /// `account/updated`: refine again. Only the labels are kept.
    AccountUpdated {
        auth_mode: Option<String>,
        plan_type: Option<String>,
    },
    /// `account/rateLimits/updated`: the plan's usage windows, in percent.
    RateLimits {
        primary_used_percent: Option<i64>,
        secondary_used_percent: Option<i64>,
    },
    /// A request on one of Quip's threads that the pipe doesn't serve. It
    /// was declined.
    Declined {
        method: String,
    },
    /// A request on one of Quip's threads that nobody can take: a tool call
    /// on a thread already released, or one whose parameters didn't parse.
    /// Any answer would make Codex sample again, so it was left unanswered
    /// and its turn interrupted instead; `interrupted` is false when the
    /// request named no turn.
    Abandoned {
        method: String,
        interrupted: bool,
    },
    /// A request that names no thread this connection started, such as a
    /// daemon-wide one. Codex takes the first answer from any connection and
    /// another client may own it, so it was left unanswered; Codex times it
    /// out.
    Unanswered {
        method: String,
    },
    Closed(CloseReason),
}

/// Where an inbound notification goes.
pub(crate) enum Routed {
    Thread(ThreadId, ThreadNotification),
    Connection(ConnectionEvent),
}

/// Parses a notification the pipe uses; `None` for the rest.
pub(crate) fn notification(method: &str, params: Option<&RawValue>) -> Option<Routed> {
    let params = params?.get();
    let (method, thread): (
        &'static str,
        fn(&str) -> serde_json::Result<ThreadNotification>,
    ) = match method {
        "account/updated" => return account_updated(params).map(Routed::Connection),
        "account/rateLimits/updated" => return rate_limits(params).map(Routed::Connection),
        "turn/started" => ("turn/started", turn_started_note),
        "turn/completed" => ("turn/completed", turn_completed),
        "item/agentMessage/delta" => ("item/agentMessage/delta", agent_delta),
        "item/reasoning/summaryTextDelta" => ("item/reasoning/summaryTextDelta", summary_delta),
        "item/reasoning/textDelta" => ("item/reasoning/textDelta", reasoning_delta),
        "rawResponseItem/completed" => ("rawResponseItem/completed", raw_item),
        "rawResponse/completed" => ("rawResponse/completed", raw_response),
        "thread/tokenUsage/updated" => ("thread/tokenUsage/updated", token_usage),
        "error" => ("error", error_note),
        "mcpServer/startupStatus/updated" => ("mcpServer/startupStatus/updated", mcp_startup),
        "model/rerouted" => ("model/rerouted", rerouted),
        "thread/closed" => ("thread/closed", |_| Ok(ThreadNotification::ThreadClosed)),
        "serverRequest/resolved" => ("serverRequest/resolved", request_resolved),
        _ => return None,
    };
    #[derive(Deserialize)]
    struct Scope {
        #[serde(rename = "threadId")]
        thread_id: Option<ThreadId>,
    }
    let thread_id = serde_json::from_str::<Scope>(params).ok()?.thread_id?;
    let note = thread(params).unwrap_or(ThreadNotification::Malformed { method });
    Some(Routed::Thread(thread_id, note))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Delta {
    turn_id: TurnId,
    item_id: String,
    delta: String,
    #[serde(default)]
    summary_index: i64,
    #[serde(default)]
    content_index: i64,
}

fn agent_delta(params: &str) -> serde_json::Result<ThreadNotification> {
    let delta: Delta = serde_json::from_str(params)?;
    Ok(ThreadNotification::AgentMessageDelta {
        turn_id: delta.turn_id,
        item_id: delta.item_id,
        delta: delta.delta,
    })
}

fn summary_delta(params: &str) -> serde_json::Result<ThreadNotification> {
    let delta: Delta = serde_json::from_str(params)?;
    Ok(ThreadNotification::ReasoningSummaryDelta {
        turn_id: delta.turn_id,
        item_id: delta.item_id,
        delta: delta.delta,
        summary_index: delta.summary_index,
    })
}

fn reasoning_delta(params: &str) -> serde_json::Result<ThreadNotification> {
    let delta: Delta = serde_json::from_str(params)?;
    Ok(ThreadNotification::ReasoningTextDelta {
        turn_id: delta.turn_id,
        item_id: delta.item_id,
        delta: delta.delta,
        content_index: delta.content_index,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TurnNote {
    turn: TurnBody,
}

#[derive(Deserialize)]
struct TurnBody {
    id: TurnId,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    error: Option<WireTurnError>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireTurnError {
    #[serde(default)]
    message: String,
    #[serde(default)]
    codex_error_info: Option<Value>,
}

impl From<WireTurnError> for TurnError {
    fn from(error: WireTurnError) -> Self {
        Self {
            message: crate::error::daemon_text(&error.message),
            info: error.codex_error_info.as_ref().and_then(error_info),
        }
    }
}

/// `"rateLimitExceeded"`, or `{"httpConnectionFailed":{"httpStatusCode":502}}`.
fn error_info(value: &Value) -> Option<ErrorInfo> {
    match value {
        Value::String(kind) => Some(ErrorInfo {
            kind: kind.clone(),
            http_status_code: None,
        }),
        Value::Object(map) if map.len() == 1 => {
            let (kind, body) = map.iter().next()?;
            Some(ErrorInfo {
                kind: kind.clone(),
                http_status_code: body
                    .get("httpStatusCode")
                    .and_then(Value::as_u64)
                    .and_then(|code| u16::try_from(code).ok()),
            })
        }
        _ => None,
    }
}

fn turn_started_note(params: &str) -> serde_json::Result<ThreadNotification> {
    let note: TurnNote = serde_json::from_str(params)?;
    Ok(ThreadNotification::TurnStarted {
        turn_id: note.turn.id,
    })
}

fn turn_completed(params: &str) -> serde_json::Result<ThreadNotification> {
    let note: TurnNote = serde_json::from_str(params)?;
    Ok(ThreadNotification::TurnCompleted {
        turn_id: note.turn.id,
        status: match note.turn.status.as_deref() {
            Some("completed") => TurnStatus::Completed,
            Some("interrupted") => TurnStatus::Interrupted,
            Some("failed") => TurnStatus::Failed,
            Some("inProgress") => TurnStatus::InProgress,
            _ => TurnStatus::Unknown,
        },
        error: note.turn.error.map(TurnError::from),
    })
}

fn raw_item(params: &str) -> serde_json::Result<ThreadNotification> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Note {
        turn_id: TurnId,
        item: Value,
    }
    let note: Note = serde_json::from_str(params)?;
    Ok(ThreadNotification::RawItemCompleted {
        turn_id: note.turn_id,
        item: note.item,
    })
}

fn raw_response(params: &str) -> serde_json::Result<ThreadNotification> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Note {
        turn_id: TurnId,
        response_id: String,
        #[serde(default)]
        usage: Option<TokenUsage>,
    }
    let note: Note = serde_json::from_str(params)?;
    Ok(ThreadNotification::RawResponseCompleted {
        turn_id: note.turn_id,
        response_id: note.response_id,
        usage: note.usage,
    })
}

fn token_usage(params: &str) -> serde_json::Result<ThreadNotification> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Note {
        turn_id: TurnId,
        token_usage: Usage,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Usage {
        last: TokenUsage,
        #[serde(default)]
        model_context_window: Option<i64>,
    }
    let note: Note = serde_json::from_str(params)?;
    Ok(ThreadNotification::TokenUsage {
        turn_id: note.turn_id,
        last: note.token_usage.last,
        model_context_window: note.token_usage.model_context_window,
    })
}

fn error_note(params: &str) -> serde_json::Result<ThreadNotification> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Note {
        turn_id: TurnId,
        error: WireTurnError,
        #[serde(default)]
        will_retry: bool,
    }
    let note: Note = serde_json::from_str(params)?;
    Ok(ThreadNotification::Error {
        turn_id: note.turn_id,
        error: note.error.into(),
        will_retry: note.will_retry,
    })
}

fn mcp_startup(params: &str) -> serde_json::Result<ThreadNotification> {
    #[derive(Deserialize)]
    struct Note {
        name: String,
        status: String,
    }
    let note: Note = serde_json::from_str(params)?;
    Ok(ThreadNotification::McpServerStartup {
        name: note.name,
        status: note.status,
    })
}

fn rerouted(params: &str) -> serde_json::Result<ThreadNotification> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Note {
        turn_id: TurnId,
        from_model: String,
        to_model: String,
    }
    let note: Note = serde_json::from_str(params)?;
    Ok(ThreadNotification::ModelRerouted {
        turn_id: note.turn_id,
        from_model: note.from_model,
        to_model: note.to_model,
    })
}

fn request_resolved(params: &str) -> serde_json::Result<ThreadNotification> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Note {
        request_id: RequestId,
    }
    let note: Note = serde_json::from_str(params)?;
    Ok(ThreadNotification::ServerRequestResolved {
        request_id: note.request_id,
    })
}

fn account_updated(params: &str) -> Option<ConnectionEvent> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Note {
        #[serde(default)]
        auth_mode: Option<String>,
        #[serde(default)]
        plan_type: Option<String>,
    }
    let note: Note = serde_json::from_str(params).ok()?;
    let label = |text: Option<String>| {
        text.filter(|text| {
            text.len() <= 48
                && text
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        })
    };
    Some(ConnectionEvent::AccountUpdated {
        auth_mode: label(note.auth_mode),
        plan_type: label(note.plan_type),
    })
}

fn rate_limits(params: &str) -> Option<ConnectionEvent> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Note {
        rate_limits: Snapshot,
    }
    #[derive(Deserialize)]
    struct Snapshot {
        #[serde(default)]
        primary: Option<Window>,
        #[serde(default)]
        secondary: Option<Window>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Window {
        used_percent: i64,
    }
    let note: Note = serde_json::from_str(params).ok()?;
    Some(ConnectionEvent::RateLimits {
        primary_used_percent: note.rate_limits.primary.map(|window| window.used_percent),
        secondary_used_percent: note.rate_limits.secondary.map(|window| window.used_percent),
    })
}

/// The thread and turn a request from the daemon names, when its parameters
/// carry them as strings. Anything else in them is skipped.
pub(crate) fn request_scope(params: Option<&RawValue>) -> (Option<ThreadId>, Option<TurnId>) {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Scope {
        #[serde(default)]
        thread_id: Option<Value>,
        #[serde(default)]
        turn_id: Option<Value>,
    }
    let Some(scope) = params.and_then(|params| serde_json::from_str::<Scope>(params.get()).ok())
    else {
        return (None, None);
    };
    let text = |value: Option<Value>| match value {
        Some(Value::String(text)) => Some(text),
        _ => None,
    };
    (
        text(scope.thread_id).map(ThreadId::new),
        text(scope.turn_id).map(TurnId::new),
    )
}

/// Parses an `item/tool/call` request's parameters.
pub(crate) fn tool_call(id: RequestId, params: &RawValue) -> Option<(ThreadId, ToolCall)> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Params {
        thread_id: ThreadId,
        turn_id: TurnId,
        call_id: String,
        #[serde(default)]
        namespace: Option<String>,
        tool: String,
        #[serde(default)]
        arguments: Value,
    }
    let params: Params = serde_json::from_str(params.get()).ok()?;
    Some((
        params.thread_id,
        ToolCall {
            request_id: id,
            turn_id: params.turn_id,
            call_id: params.call_id,
            namespace: params.namespace,
            tool: params.tool,
            arguments: params.arguments,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(text: &str) -> Box<RawValue> {
        RawValue::from_string(text.to_owned()).unwrap()
    }

    fn info(user_agent: &str) -> ServerInfo {
        ServerInfo {
            user_agent: user_agent.into(),
            codex_home: PathBuf::from("/h"),
            platform_family: "unix".into(),
            platform_os: "macos".into(),
        }
    }

    #[test]
    fn the_user_agent_names_the_version_and_the_originator() {
        let agent = info("codex_vscode/0.175.0 (Mac OS 27.2.1; arm64) xterm-ghostty (quip; 0.0.1)");
        assert_eq!(
            agent.codex_version(),
            Some(CodexVersion {
                major: 0,
                minor: 175,
                patch: 0,
                pre: None
            })
        );
        assert_eq!(agent.originator(), Some("codex_vscode"));
        let spaced = info("Codex Desktop/0.176.0-alpha.2 (Linux 6.1; x86_64) unknown");
        assert_eq!(spaced.originator(), Some("Codex Desktop"));
        assert_eq!(
            spaced.codex_version().unwrap().to_string(),
            "0.176.0-alpha.2"
        );
        assert_eq!(info("garbage").codex_version(), None);
        assert_eq!(info("x/1.2 (y)").codex_version(), None);
        assert!(CodexVersion::parse("0.175.0") < CodexVersion::parse("0.175.1"));
        assert!(CodexVersion::parse("0.175.0.1").is_none());
    }

    #[test]
    fn thread_start_answers_parse_as_0_175_0_sends_them() {
        let started = ThreadStarted::parse(&raw(
            r#"{"thread":{"id":"01a2","ephemeral":true,"preview":"","turns":[]},
                "model":"m","modelProvider":"gw","serviceTier":null,"disabledPluginIds":[],
                "cwd":"/n","runtimeWorkspaceRoots":[],"instructionSources":["/h/AGENTS.md"],
                "approvalPolicy":"never","approvalsReviewer":"user",
                "sandbox":{"type":"readOnly","networkAccess":false},
                "activePermissionProfile":null,"reasoningEffort":"low",
                "multiAgentMode":"explicitRequestOnly"}"#,
        ))
        .unwrap();
        assert_eq!(started.thread_id, ThreadId::new("01a2"));
        assert!(started.ephemeral);
        assert_eq!(started.approval_policy.as_deref(), Some("never"));
        assert_eq!(started.sandbox, "readOnly");
        assert_eq!(started.instruction_sources, [PathBuf::from("/h/AGENTS.md")]);
        assert_eq!(started.reasoning_effort.as_deref(), Some("low"));
        let error = ThreadStarted::parse(&raw(r#"{"thread":{"id":"secret text"}}"#)).unwrap_err();
        assert!(!error.to_string().contains("secret"), "{error}");
    }

    #[test]
    fn notifications_route_by_thread() {
        let note = notification(
            "item/agentMessage/delta",
            Some(&raw(
                r#"{"threadId":"a","turnId":"u","itemId":"i","delta":"hi"}"#,
            )),
        );
        let Some(Routed::Thread(thread, ThreadNotification::AgentMessageDelta { delta, .. })) =
            note
        else {
            panic!("a delta");
        };
        assert_eq!((thread.as_str(), delta.as_str()), ("a", "hi"));

        let Some(Routed::Thread(
            _,
            ThreadNotification::Error {
                error, will_retry, ..
            },
        )) = notification(
            "error",
            Some(&raw(r#"{"threadId":"a","turnId":"u","willRetry":true,
                        "error":{"message":"Reconnecting 1/5","codexErrorInfo":{"responseStreamDisconnected":{"httpStatusCode":502}},"additionalDetails":null}}"#)),
        )
        else {
            panic!("an error");
        };
        assert!(will_retry);
        assert_eq!(
            error.info,
            Some(ErrorInfo {
                kind: "responseStreamDisconnected".into(),
                http_status_code: Some(502)
            })
        );

        let Some(Routed::Thread(_, ThreadNotification::Malformed { method })) =
            notification("turn/completed", Some(&raw(r#"{"threadId":"a","turn":7}"#)))
        else {
            panic!("a malformed note");
        };
        assert_eq!(method, "turn/completed");

        assert!(notification("thread/started", Some(&raw(r#"{"thread":{}}"#))).is_none());
        assert!(notification("turn/started", Some(&raw(r#"{"turn":{"id":"u"}}"#))).is_none());
        let Some(Routed::Connection(ConnectionEvent::AccountUpdated {
            auth_mode,
            plan_type,
        })) = notification(
            "account/updated",
            Some(&raw(
                r#"{"authMode":"chatgpt","planType":"plus","reason":null}"#,
            )),
        )
        else {
            panic!("an account update");
        };
        assert_eq!(
            (auth_mode.as_deref(), plan_type.as_deref()),
            (Some("chatgpt"), Some("plus"))
        );
    }

    #[test]
    fn requests_name_their_thread_and_turn_when_they_carry_them() {
        let scope = |text: &str| request_scope(Some(&raw(text)));
        assert_eq!(
            scope(r#"{"threadId":"a","turnId":"u","callId":"c","arguments":{"x":[1]}}"#),
            (Some(ThreadId::new("a")), Some(TurnId::new("u")))
        );
        assert_eq!(
            scope(r#"{"reason":"unauthorized","previousAccountId":null}"#),
            (None, None)
        );
        assert_eq!(
            scope(r#"{"threadId":"a","turnId":7}"#),
            (Some(ThreadId::new("a")), None)
        );
        assert_eq!(scope(r#"{"threadId":null}"#), (None, None));
        assert_eq!(scope("[1]"), (None, None));
        assert_eq!(request_scope(None), (None, None));
    }

    #[test]
    fn resolved_requests_route_to_their_thread() {
        let Some(Routed::Thread(thread, ThreadNotification::ServerRequestResolved { request_id })) =
            notification(
                "serverRequest/resolved",
                Some(&raw(r#"{"threadId":"a","requestId":12}"#)),
            )
        else {
            panic!("a resolved request");
        };
        assert_eq!(thread.as_str(), "a");
        assert_eq!(request_id, RequestId::Integer(12));
    }

    #[test]
    fn the_opted_out_list_holds_nothing_the_pipe_reads() {
        for method in crate::methods::OPTED_OUT_NOTIFICATIONS {
            assert!(
                notification(method, Some(&raw(r#"{"threadId":"a","turnId":"u"}"#))).is_none(),
                "{method}"
            );
        }
    }
}
