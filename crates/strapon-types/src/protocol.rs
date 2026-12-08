use crate::*;
use serde::{Deserialize, Serialize};

/// Includes the terminating newline. Large tool output belongs in blob storage.
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_QUERY_ITEMS: u32 = 1000;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClientRequest {
    pub version: u32,
    pub request_id: CommandId,
    pub action: ClientAction,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ClientAction {
    Status,
    Execute(Box<CommandRequest>),
    /// Runtime accepts exactly BeginTurn and schedules only a newly applied run.
    StartTurn(Box<CommandRequest>),
    /// Runtime accepts exactly ResumeRun and schedules its fresh executor epoch.
    ResumeTurn(Box<CommandRequest>),
    /// Runtime accepts exactly RequestRunPause, then signals cancellation.
    CancelTurn(Box<CommandRequest>),
    ListSessions {
        limit: u32,
    },
    GetSession {
        session_id: SessionId,
    },
    GetBranch {
        branch_id: BranchId,
    },
    GetRun {
        run_id: RunId,
    },
    ListRuns {
        session_id: Option<SessionId>,
        after: Option<RunId>,
        limit: u32,
    },
    GetTool {
        tool_id: ToolInvocationId,
    },
    ListRunTools {
        run_id: RunId,
        after: Option<ToolInvocationId>,
        limit: u32,
    },
    ReadBranch {
        branch_id: BranchId,
        before: Option<NodeId>,
        limit: u32,
    },
    ReadEvents {
        after: EventSequence,
        limit: u32,
    },
    ReadMail {
        session_id: SessionId,
        after: MailSequence,
        limit: u32,
    },
    GetMailbox {
        session_id: SessionId,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServerResponse {
    pub version: u32,
    pub request_id: CommandId,
    pub result: Result<ServerResult, ProtocolError>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum ServerResult {
    Status {
        journal_version: u32,
        last_event: EventSequence,
        daemon_pid: u32,
    },
    Command(Box<CommandOutcome>),
    Sessions(Vec<Session>),
    Session(Session),
    Branch(Branch),
    Run(Run),
    Runs(Vec<Run>),
    Tool(ToolInvocation),
    Tools(Vec<ToolInvocation>),
    Nodes(Vec<ConversationNode>),
    Events(Vec<JournalEvent>),
    Mail(Vec<MailItem>),
    Mailbox(MailboxCursor),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{code:?}: {message}")]
pub struct ProtocolError {
    pub code: ErrorCode,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    VersionMismatch,
    InvalidRequest,
    NotFound,
    Conflict,
    Busy,
    Internal,
}
