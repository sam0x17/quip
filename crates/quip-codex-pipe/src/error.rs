//! The client's errors. None of them carries text from a message body: a
//! parse failure keeps its position, and the daemon's own error messages are
//! cut short and stripped of control characters.

use std::io;

/// Why the control socket isn't trusted (CP §16).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Untrusted {
    #[error("the control socket path is not a symlink")]
    NotSymlink,
    #[error(
        "the control socket symlink doesn't name the socket Codex's daemon binds for this CODEX_HOME"
    )]
    WrongTarget,
    #[error("the control socket path can't be read")]
    Unreadable,
    #[error("the daemon directory is not a directory")]
    DirNotDirectory,
    #[error("the daemon directory belongs to another user")]
    DirOwner,
    #[error("the daemon directory's mode is not 0700")]
    DirMode,
    #[error("the symlink's target is not a socket")]
    NotSocket,
    #[error("the socket belongs to another user")]
    SocketOwner,
}

/// Why a connection closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CloseReason {
    #[error("the daemon closed the connection")]
    Closed,
    #[error("the daemon sent a frame over the size limit")]
    FrameTooLarge,
    #[error("the connection failed ({0:?})")]
    Io(io::ErrorKind),
    #[error("the daemon broke the WebSocket protocol")]
    Protocol,
    #[error("the client closed the connection")]
    Dropped,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// `codex.pipe_daemon_not_running`: no control socket, a stale one, or a
    /// connect that was refused or took longer than 500 ms.
    #[error(
        "Codex's app-server daemon isn't running for this CODEX_HOME. Start it with `codex app-server daemon start`, then try again."
    )]
    DaemonNotRunning,
    /// `codex.pipe_socket_untrusted`.
    #[error("Quip won't use Codex's daemon socket: {0}")]
    SocketUntrusted(Untrusted),
    /// The WebSocket upgrade failed.
    #[error("Codex's daemon refused the WebSocket upgrade")]
    Handshake,
    /// The upgrade or `initialize` took longer than the handshake timeout.
    #[error("Codex's daemon didn't answer the {0} in time")]
    Timeout(&'static str),
    /// `codex.pipe_home_mismatch`: `initialize` named another `CODEX_HOME`.
    #[error("Codex's daemon on this socket serves a different CODEX_HOME")]
    HomeMismatch,
    /// An outbound frame over the limit; nothing was sent.
    #[error("a {bytes}-byte message is over the {limit}-byte frame limit of Codex's daemon")]
    FrameTooLarge { bytes: usize, limit: usize },
    #[error("the connection to Codex's daemon closed: {0}")]
    Closed(CloseReason),
    /// The daemon answered with a JSON-RPC error.
    #[error("Codex's daemon refused {method} ({code}): {message}")]
    Rpc {
        method: &'static str,
        code: i64,
        message: String,
    },
    /// An answer that doesn't parse as 0.175.0's.
    #[error("Codex's answer to {method} didn't parse ({detail})")]
    Malformed {
        method: &'static str,
        detail: String,
    },
    /// A value the client won't put in a request.
    #[error("{0}")]
    Invalid(String),
}

impl Error {
    /// JSON-RPC's "server overloaded" code, which Codex sends when its
    /// ingress queue is full (CP §11.1).
    pub const OVERLOADED: i64 = -32001;

    /// EP's reason code for errors that have one.
    pub fn code(&self) -> Option<&'static str> {
        match self {
            Self::DaemonNotRunning => Some("codex.pipe_daemon_not_running"),
            Self::SocketUntrusted(_) => Some("codex.pipe_socket_untrusted"),
            Self::HomeMismatch => Some("codex.pipe_home_mismatch"),
            _ => None,
        }
    }

    /// The daemon refused a request because its ingress queue was full.
    pub fn is_overloaded(&self) -> bool {
        matches!(self, Self::Rpc { code, .. } if *code == Self::OVERLOADED)
    }

    pub(crate) fn rpc(method: &'static str, code: i64, message: &str) -> Self {
        const LIMIT: usize = 300;
        let mut text: String = message
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(LIMIT)
            .collect();
        if message.chars().count() > LIMIT {
            text.push('…');
        }
        Self::Rpc {
            method,
            code,
            message: text,
        }
    }

    /// A parse failure, by position only: serde's own message can quote the
    /// value it choked on.
    pub(crate) fn malformed(method: &'static str, error: &serde_json::Error) -> Self {
        let class = match error.classify() {
            serde_json::error::Category::Io => "i/o",
            serde_json::error::Category::Syntax => "syntax",
            serde_json::error::Category::Data => "unexpected shape",
            serde_json::error::Category::Eof => "truncated",
        };
        Self::Malformed {
            method,
            detail: format!("{class} at {}:{}", error.line(), error.column()),
        }
    }
}
