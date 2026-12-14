//! Records of `quip-rpc`, a session-level JSONL protocol modeled on the upstream 1.8
//! `--mode rpc`.
//!
//! A host writes one command object per LF-terminated line on the RPC
//! process's stdin. The process writes `response` records, upstream session
//! events and the Quip records defined here on stdout, one per line. Keys are
//! camelCase as upstream; only the native journal event inside a
//! `journal_event` record keeps its snake_case form.
//!
//! Clients ignore record types and fields they do not know, and read an error
//! code, resync reason, notice level or connection state they do not know as
//! `Unknown`, so additions keep [`RPC_VERSION`]. Removing a record or changing
//! what one means raises it.
//! This version is separate from the daemon's local
//! [`PROTOCOL_VERSION`](crate::PROTOCOL_VERSION). Upstream event shapes are
//! not defined here; this module holds the envelope, the error codes, the
//! limits and the records that only Quip writes.

use crate::{
    BlobRef, BranchId, CommandId, ErrorCode, EventSequence, GoalId, GoalStatusKind, JournalEvent,
    ProtocolError, RunId, RunState, Session, SessionId,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::time::Duration;

/// The `protocol` that `rpc_ready` names and `hello` asks for.
pub const RPC_PROTOCOL: &str = "quip-rpc";
/// The protocol version this build writes.
pub const RPC_VERSION: u32 = 1;
/// The oldest protocol version this build still speaks.
pub const RPC_MIN_VERSION: u32 = 1;

const MIB: usize = 1024 * 1024;

/// Longest command `id`, in UTF-8 bytes.
pub const MAX_RPC_ID_BYTES: usize = 256;
/// Longest input line without its LF, counted as encoded. It holds the
/// largest prompt the daemon accepts however its JSON is escaped: sixteen
/// images totaling 32 MiB
/// ([`MAX_PROMPT_IMAGE_BYTES`](crate::MAX_PROMPT_IMAGE_BYTES)) as base64, and
/// 4 MiB of text ([`MAX_STORED_TEXT_BYTES`](crate::MAX_STORED_TEXT_BYTES))
/// whose bytes may each take six as `\u00XX` escapes, with over 5 MiB left
/// for the image objects and the other fields.
pub const MAX_RPC_INPUT_RECORD_BYTES: usize = 72 * MIB;
/// Input that parsed requests may hold at once. Reading stdin pauses while
/// this budget is spent.
pub const RPC_IN_FLIGHT_INPUT_BYTES: usize = 128 * MIB;
/// Requests in flight at once. Further commands fail with `busy`, except the
/// control commands `hello`, `ping`, `cancel`, `subscribe`, `abort`,
/// `abort_bash` and `abort_retry`, which do not count.
pub const MAX_RPC_IN_FLIGHT: usize = 32;
/// Longest output record without its LF. A larger result fails with
/// `too_large`; a larger event has its content replaced by an omission marker.
pub const MAX_RPC_OUTPUT_RECORD_BYTES: usize = 64 * MIB;
/// Serialized responses waiting for stdout. One larger response may enter an
/// empty queue.
pub const RPC_RESPONSE_QUEUE_BYTES: usize = 128 * MIB;
/// Commands with large results that may run at once: `get_messages`,
/// `get_entries`, `get_tree`, `get_last_assistant_text`, `read_blob` and the
/// exports.
pub const RPC_LARGE_RESULT_PERMITS: usize = 2;
/// Event records waiting for stdout. Journal events are read only into free
/// room, so a slow reader catches up from the journal instead.
pub const RPC_EVENT_QUEUE_RECORDS: usize = 1024;
/// Serialized event records waiting for stdout. One larger record may enter
/// an empty queue.
pub const RPC_EVENT_QUEUE_BYTES: usize = 16 * MIB;
/// Most journal events one long-poll reads.
pub const RPC_EVENT_PAGE_LIMIT: u32 = 256;
/// How long one event long-poll waits, inside the daemon's 30 s write and
/// 60 s idle limits.
pub const RPC_EVENT_WAIT_MS: u32 = 15_000;
/// General daemon connections, opened when needed, beside the control and
/// event connections.
pub const RPC_GENERAL_CONNECTIONS: usize = 2;
/// Idle time after which a general connection closes, before the daemon's
/// 60 s idle limit would close it.
pub const RPC_GENERAL_IDLE_CLOSE: Duration = Duration::from_secs(45);
/// Idle time after which the control connection sends `Status`, so the
/// daemon keeps it, and an ephemeral chat it holds, open.
pub const RPC_ANCHOR_KEEPALIVE: Duration = Duration::from_secs(30);
/// Time a new daemon connection has to answer its first `Status`. A daemon at
/// its connection cap leaves the request unanswered.
pub const RPC_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// Time a response waits for the events it caused. After it, the response is
/// written with `eventsPending`.
pub const RPC_BARRIER_TIMEOUT: Duration = Duration::from_secs(10);
/// Serialized size of `agent_end.messages`. Messages beyond it are left out
/// and counted in `messagesOmitted`.
pub const RPC_AGENT_END_MESSAGES_BYTES: usize = 8 * MIB;

/// The limits `rpc_ready` advertises.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcLimits {
    pub max_input_record_bytes: u64,
    pub max_in_flight: u32,
    pub max_output_record_bytes: u64,
    /// Serialized responses that may wait for stdout.
    pub output_budget_bytes: u64,
}

impl RpcLimits {
    pub const DEFAULT: Self = Self {
        max_input_record_bytes: MAX_RPC_INPUT_RECORD_BYTES as u64,
        max_in_flight: MAX_RPC_IN_FLIGHT as u32,
        max_output_record_bytes: MAX_RPC_OUTPUT_RECORD_BYTES as u64,
        output_budget_bytes: RPC_RESPONSE_QUEUE_BYTES as u64,
    };
}

impl Default for RpcLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Optional protocol features. `rpc_ready` lists them by name, and `hello`
/// accepts those a client asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RpcCapability {
    /// `cancel {targetId}` stops a request in flight.
    Cancel,
    /// `subscribe` changes the event stream or replays it from a cursor.
    Subscribe,
    /// `get_events` pages the bound chat's journal events.
    GetEvents,
    /// `subscribe {journal: true}` adds `journal_event` records.
    JournalEvents,
    /// `subscribe {images: "inline"}` puts image bytes in events.
    InlineImages,
    /// The client answers `extension_ui_request` dialogs with
    /// `extension_ui_response`.
    ExtensionUi,
}

impl RpcCapability {
    pub const ALL: [Self; 6] = [
        Self::Cancel,
        Self::Subscribe,
        Self::GetEvents,
        Self::JournalEvents,
        Self::InlineImages,
        Self::ExtensionUi,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Cancel => "cancel",
            Self::Subscribe => "subscribe",
            Self::GetEvents => "get_events",
            Self::JournalEvents => "journal_events",
            Self::InlineImages => "inline_images",
            Self::ExtensionUi => "extension_ui",
        }
    }

    /// `None` for a name this build does not know, which a client may send.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|capability| capability.name() == name)
    }
}

/// The fields every command shares. A command's own fields sit beside them
/// in the same object; unknown fields are ignored.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcCommandHeader {
    /// Repeated in the command's single response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(rename = "type")]
    pub command: String,
}

impl RpcCommandHeader {
    /// Reads the envelope of one parsed input line. A missing or null `id`
    /// is no ID. An `id` that is not a string or is longer than
    /// [`MAX_RPC_ID_BYTES`] fails without an ID, naming the command when
    /// `type` is a string. A record without a string `type` fails with the
    /// `id` repeated.
    ///
    /// Upstream 1.8 checks neither the type nor the length of `id`: it repeats
    /// whatever it reads and runs the command. Quip keys requests in flight,
    /// `cancel` and the response by a string `id`, as upstream documents it, and
    /// does not run a command it could not answer by that ID.
    pub fn read(record: &Value) -> Result<Self, RpcHeaderError> {
        let Some(record) = record.as_object() else {
            return Err(RpcHeaderError::new(None, None, RpcError::type_required()));
        };
        let command = match record.get("type") {
            Some(Value::String(command)) => Some(command.clone()),
            _ => None,
        };
        let id = match record.get("id") {
            None | Some(Value::Null) => None,
            Some(Value::String(id)) if id.len() <= MAX_RPC_ID_BYTES => Some(id.clone()),
            Some(Value::String(_)) => {
                return Err(RpcHeaderError::new(
                    None,
                    command,
                    RpcError::invalid_request(format!(
                        "Command id is longer than {MAX_RPC_ID_BYTES} bytes"
                    )),
                ));
            }
            Some(_) => {
                return Err(RpcHeaderError::new(
                    None,
                    command,
                    RpcError::invalid_request("Command id must be a string"),
                ));
            }
        };
        match command {
            Some(command) => Ok(Self { id, command }),
            None => Err(RpcHeaderError::new(id, None, RpcError::type_required())),
        }
    }
}

/// An input line whose envelope cannot be read, with the ID and command its
/// failure response repeats.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{error}")]
pub struct RpcHeaderError {
    pub id: Option<String>,
    /// The line's `type`, when it is a string.
    pub command: Option<String>,
    pub error: RpcError,
}

impl RpcHeaderError {
    pub fn new(id: Option<String>, command: Option<String>, error: RpcError) -> Self {
        Self { id, command, error }
    }

    pub fn into_response(self) -> RpcResponse {
        RpcResponse::failure(self.id, self.command, self.error)
    }
}

/// The fields of a `hello` command.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloCommand {
    pub protocol: String,
    pub versions: Vec<u32>,
    /// Capability names. Names this build does not know are not accepted.
    #[serde(default)]
    pub capabilities: Vec<String>,
}

impl HelloCommand {
    /// The newest listed version this build speaks. `None`, answered with
    /// `version_mismatch`, when the client names another protocol or shares
    /// no version.
    pub fn negotiated_version(&self) -> Option<u32> {
        if self.protocol != RPC_PROTOCOL {
            return None;
        }
        self.versions
            .iter()
            .copied()
            .filter(|version| (RPC_MIN_VERSION..=RPC_VERSION).contains(version))
            .max()
    }
}

/// The `data` of a successful `hello` response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloData {
    pub version: u32,
    /// The accepted capability names.
    pub capabilities: Vec<String>,
}

/// The `type` of a response record, which is always `"response"`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResponseType {
    #[default]
    #[serde(rename = "response")]
    Response,
}

/// The single answer to a command. Upstream keys come first, in upstream order;
/// `code`, `retryable`, `applied`, `commandId`, `events` and `eventsPending`
/// are Quip's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(rename = "type")]
    pub kind: ResponseType,
    /// The command's `type`, `parse` for a line that is not JSON, and absent
    /// when the line names no command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    pub success: bool,
    /// Absent when the command returns nothing. A JSON `null` stays
    /// `Some(Value::Null)`, as `cycle_model` returns it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub data: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<RpcErrorCode>,
    /// Whether sending the same command again later may succeed. Present on
    /// every Quip failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
    /// A failed command took effect before it stopped, as an `abort`
    /// cancelled after it asked the turn to pause: the pause stays requested.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub applied: bool,
    /// The durable command the daemon received, when one was submitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_id: Option<CommandId>,
    /// The journal events the command wrote. When they belong to the bound
    /// chat, the response is written after their event records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events: Option<RpcEventRange>,
    /// The response waited [`RPC_BARRIER_TIMEOUT`] for its events and was
    /// written before all of them.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub events_pending: bool,
}

impl RpcResponse {
    pub fn success(id: Option<String>, command: impl Into<String>, data: Option<Value>) -> Self {
        Self {
            id,
            kind: ResponseType::Response,
            command: Some(command.into()),
            success: true,
            data,
            error: None,
            code: None,
            retryable: None,
            applied: false,
            command_id: None,
            events: None,
            events_pending: false,
        }
    }

    pub fn failure(id: Option<String>, command: Option<String>, error: RpcError) -> Self {
        Self {
            id,
            kind: ResponseType::Response,
            command,
            success: false,
            data: None,
            error: Some(error.message),
            code: Some(error.code),
            retryable: Some(error.code.retryable()),
            applied: error.applied,
            command_id: None,
            events: None,
            events_pending: false,
        }
    }

    /// The answer to a line that is not a command: command `parse`, no `id`,
    /// and `Failed to parse command: <detail>`.
    pub fn parse_failure(code: RpcErrorCode, detail: impl std::fmt::Display) -> Self {
        Self::failure(
            None,
            Some("parse".into()),
            RpcError::new(code, format!("Failed to parse command: {detail}")),
        )
    }

    /// Adds the durable command and the events it wrote. An empty range has
    /// `first_event == last_event + 1`, as in the daemon's outcomes.
    pub fn with_receipt(
        mut self,
        command_id: CommandId,
        first_event: EventSequence,
        last_event: EventSequence,
    ) -> Self {
        self.command_id = Some(command_id);
        self.events = Some(RpcEventRange {
            first: first_event,
            last: last_event,
        });
        self
    }
}

fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

/// Journal sequences a command wrote, inclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcEventRange {
    pub first: EventSequence,
    pub last: EventSequence,
}

impl RpcEventRange {
    pub fn is_empty(self) -> bool {
        self.last < self.first
    }
}

/// A failed command's `code` and `error`.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct RpcError {
    pub code: RpcErrorCode,
    pub message: String,
    /// The command took effect before it failed: the response says
    /// `applied`.
    pub applied: bool,
}

impl RpcError {
    pub fn new(code: RpcErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            applied: false,
        }
    }

    /// The same failure of a command that took effect before it stopped.
    pub fn applied(mut self) -> Self {
        self.applied = true;
        self
    }

    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(RpcErrorCode::InvalidRequest, message)
    }

    /// The upstream text for a `type` with no handler.
    pub fn unknown_command(command: &str) -> Self {
        Self::new(
            RpcErrorCode::UnknownCommand,
            format!("Unknown command: {command}"),
        )
    }

    fn type_required() -> Self {
        Self::invalid_request("Command type is required")
    }
}

/// The daemon's message is kept; its code maps to the RPC code.
impl From<ProtocolError> for RpcError {
    fn from(error: ProtocolError) -> Self {
        Self::new(error.code.into(), error.message)
    }
}

/// Why a command failed, beside the upstream `error` text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RpcErrorCode {
    /// The line is not JSON.
    ParseError,
    /// The line or the result is larger than its limit.
    TooLarge,
    InvalidRequest,
    UnknownCommand,
    /// Another request in flight has this `id`.
    DuplicateId,
    /// Too many requests are in flight, or the daemon is busy.
    Busy,
    NotFound,
    /// The chat changed since the command read it, or its state refuses the
    /// command.
    Conflict,
    /// The command needs a running turn.
    NotRunning,
    /// Quip has no equivalent of this upstream command or option.
    Unsupported,
    /// `cancel` or `abort` stopped the command.
    Cancelled,
    /// `hello` named no protocol version this build speaks.
    VersionMismatch,
    DaemonUnavailable,
    DaemonTimeout,
    /// The daemon runs another version; `quip restart` replaces it.
    DaemonIncompatible,
    /// The bound ephemeral chat is gone until `new_session` or
    /// `switch_session`.
    SessionUnavailable,
    Internal,
    /// A code from a newer build. The response's `retryable` still says
    /// whether to send the command again. Never written.
    #[serde(other, skip_serializing)]
    Unknown,
}

impl RpcErrorCode {
    /// Whether the same command may succeed if it is sent again later.
    pub const fn retryable(self) -> bool {
        matches!(
            self,
            Self::Busy | Self::DaemonUnavailable | Self::DaemonTimeout
        )
    }
}

impl From<ErrorCode> for RpcErrorCode {
    fn from(code: ErrorCode) -> Self {
        match code {
            ErrorCode::VersionMismatch => Self::DaemonIncompatible,
            ErrorCode::InvalidRequest => Self::InvalidRequest,
            ErrorCode::NotFound => Self::NotFound,
            ErrorCode::Conflict => Self::Conflict,
            ErrorCode::Busy => Self::Busy,
            ErrorCode::Internal => Self::Internal,
        }
    }
}

/// The chat a process is bound to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcSession {
    pub id: SessionId,
    pub ephemeral: bool,
    pub cwd: String,
    /// Empty for an unnamed chat.
    pub name: String,
}

impl RpcSession {
    pub fn new(session: &Session, ephemeral: bool) -> Self {
        Self {
            id: session.id,
            ephemeral,
            cwd: session.cwd.clone(),
            name: session.name.clone(),
        }
    }
}

/// The first record on stdout, written once the daemon has answered and a
/// chat is bound. Nothing is written before it, and a failed start writes
/// nothing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcReady {
    pub protocol: String,
    pub version: u32,
    pub min_version: u32,
    pub quip_version: String,
    pub session: RpcSession,
    /// The chat's journal head where the event stream starts. A later
    /// `subscribe {after}` from here misses nothing.
    pub event_cursor: EventSequence,
    pub limits: RpcLimits,
    /// Capability names.
    pub capabilities: Vec<String>,
}

impl RpcReady {
    /// A record for this build's protocol version and limits.
    pub fn new(
        quip_version: impl Into<String>,
        session: RpcSession,
        event_cursor: EventSequence,
        capabilities: &[RpcCapability],
    ) -> Self {
        Self {
            protocol: RPC_PROTOCOL.into(),
            version: RPC_VERSION,
            min_version: RPC_MIN_VERSION,
            quip_version: quip_version.into(),
            session,
            event_cursor,
            limits: RpcLimits::DEFAULT,
            capabilities: capabilities
                .iter()
                .map(|capability| capability.name().into())
                .collect(),
        }
    }
}

/// A stored blob as records name it. `read_blob` reads its bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcBlobRef {
    pub sha256: String,
    pub bytes: u64,
    pub mime_type: String,
}

impl From<BlobRef> for RpcBlobRef {
    fn from(blob: BlobRef) -> Self {
        Self {
            sha256: blob.sha256,
            bytes: blob.byte_length,
            mime_type: blob.media_type,
        }
    }
}

impl From<RpcBlobRef> for BlobRef {
    fn from(blob: RpcBlobRef) -> Self {
        Self {
            sha256: blob.sha256,
            byte_length: blob.bytes,
            media_type: blob.mime_type,
        }
    }
}

/// Records only Quip writes. Upstream clients pass records they cannot match to a
/// request to their event listeners, which ignore unknown types. Records
/// derived from the journal carry the `seq` of their journal event.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum RpcEvent {
    RpcReady(Box<RpcReady>),
    /// `new_session`, `switch_session`, `fork` or `clone` bound another chat.
    /// A `resync {reason: "session_changed"}` comes first.
    SessionBound {
        session: RpcSession,
    },
    Resync(Resync),
    /// The daemon connection was lost, or came back; events resume from the
    /// journal cursor. While it is lost, a record is written again when
    /// what the daemon's user service does changes.
    ConnectionState {
        state: ConnectionState,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        daemon_pid: Option<u32>,
        /// While lost: what the user service that runs the daemon is doing,
        /// as its records say. `None` when no service runs it, and on a
        /// restore.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        daemon: Option<DaemonActivity>,
        /// The source revision an update installs, cut to 8 digits, while
        /// `daemon` is `updating` and the revision is known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revision: Option<String>,
    },
    /// What the live run waits for before its model request goes out, once
    /// it has waited a moment, and `wait: null` when the wait ends.
    RunWait {
        run_id: RunId,
        wait: Option<crate::TurnWait>,
    },
    /// A notice for the user, such as a one-time notice of a provider
    /// transport that the live run's previews carry, written once per run
    /// attempt at level `warning`.
    Notice {
        level: NoticeLevel,
        text: String,
    },
    /// A run state with no upstream event, such as waiting without a scheduled
    /// retry.
    RunState {
        seq: EventSequence,
        run_id: RunId,
        state: RunState,
    },
    /// Another client deleted the bound chat. Reads still work; changes fail
    /// with `conflict`.
    SessionArchived {
        seq: EventSequence,
    },
    SessionUnarchived {
        seq: EventSequence,
    },
    /// The chat's model changed. `model` has the upstream model shape.
    ModelChanged {
        seq: EventSequence,
        model: Value,
    },
    /// Another client selected a different branch of the bound chat.
    BranchChanged {
        seq: EventSequence,
        branch_id: BranchId,
    },
    GoalChanged {
        seq: EventSequence,
        goal: GoalId,
        status: GoalStatusKind,
    },
    /// A durable event under `subscribe {journal: true}`, in its native
    /// snake_case form.
    JournalEvent {
        seq: EventSequence,
        event: Box<JournalEvent>,
    },
}

/// Events the client saw may differ from the chat's state. A client that
/// needs exact state reads it again with `get_state` and `get_messages` or
/// `get_entries`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resync {
    #[serde(flatten)]
    pub reason: ResyncReason,
    /// The journal cursor events continue from.
    pub cursor: EventSequence,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "reason",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum ResyncReason {
    /// A streamed block lost `lostBytes` between two previews. Deltas resume
    /// from the start of the newer preview's text; the block's `*_end`
    /// event carries all of it.
    StreamGap {
        run_id: RunId,
        content_index: u32,
        lost_bytes: u64,
    },
    /// The event with this `seq` was larger than
    /// [`MAX_RPC_OUTPUT_RECORD_BYTES`] and was written without its content.
    RecordOmitted { seq: EventSequence },
    /// A `session_bound` record follows.
    SessionChanged,
    /// The active branch moved while a message was streaming.
    BranchChanged,
    /// `subscribe {after}` rewound the stream. Upstream events resume at the next
    /// run that starts after the cursor.
    Replay,
    /// The daemon connection came back while a message was streaming.
    /// Journal events resume from the cursor without loss.
    Reconnected,
    /// The bound ephemeral chat is gone, because the daemon restarted or the
    /// chat could not be bound again. Chat commands fail with
    /// `session_unavailable` until `new_session` or `switch_session`.
    SessionLost,
    /// A reason from a newer build. Never written.
    #[serde(other, skip_serializing)]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionState {
    Lost,
    Restored,
    /// A state from a newer build. Never written.
    #[serde(other, skip_serializing)]
    Unknown,
}

/// What the user service that runs the daemon is doing while no daemon
/// answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonActivity {
    /// `quip update` is replacing the daemon's build.
    Updating,
    /// The service is stopping and starting the daemon.
    Restarting,
    /// The service is enabled, and its manager is starting the daemon.
    Starting,
    /// The service is stopped. A drained update may need explicit activation.
    Stopped,
    /// An activity from a newer build. Never written.
    #[serde(other, skip_serializing)]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
    /// A level from a newer build. Never written.
    #[serde(other, skip_serializing)]
    Unknown,
}
