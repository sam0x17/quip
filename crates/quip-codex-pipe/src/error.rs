//! The client's errors. None of them carries text from a message body: a
//! parse failure keeps its position, and the daemon's own error messages
//! ([`daemon_text`]) lose the source lines they quote and anything shaped
//! like a credential, then are stripped of control characters and cut short.

use quip_external_config::scrub;
use std::io;

/// The daemon's own text, such as an error message, made fit to show: lines
/// that quote source (`5 | key = "value"`, as a TOML parse error quotes the
/// offending line of the user's Codex configuration, which can be a token's)
/// are dropped, credential shapes are replaced (EP §10.3: bearer tokens,
/// `sk-` keys, JWTs, and `key`, `token`, `api-key` and `sig` query values,
/// such as in the request URL Codex puts in an unexpected-status error), and
/// control characters become spaces. The text isn't cut.
pub fn daemon_text(message: &str) -> String {
    let kept: Vec<&str> = message
        .lines()
        .filter(|line| !quotes_source(line))
        .collect();
    scrub::scrub(&kept.join("\n"), &[])
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Whether `line` is a source excerpt's: a gutter of an optional line
/// number and `|`.
fn quotes_source(line: &str) -> bool {
    let line = line.trim_start();
    let line = line.trim_start_matches(|c: char| c.is_ascii_digit());
    line.trim_start().starts_with('|')
}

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

    /// The daemon has no such thread loaded: 0.175's `thread not found:
    /// <id>`, or `invalid thread id: …` for an id no thread can have, both
    /// -32600 (`app-server/src/request_processors/turn_processor.rs`,
    /// `load_thread`).
    pub fn is_unknown_thread(&self) -> bool {
        self.is_invalid_request(&["thread not found", "invalid thread id"])
    }

    /// `turn/interrupt` found the turn not running: 0.175's `no active turn
    /// to interrupt`, -32600 (`turn_interrupt_inner`). A turn that ended,
    /// or never started, gives it.
    pub fn is_no_active_turn(&self) -> bool {
        self.is_invalid_request(&["no active turn to interrupt"])
    }

    /// A -32600 refusal whose message starts with one of `prefixes`.
    fn is_invalid_request(&self, prefixes: &[&str]) -> bool {
        matches!(self, Self::Rpc { code: -32600, message, .. }
            if prefixes.iter().any(|prefix| message.starts_with(prefix)))
    }

    /// The daemon's JSON-RPC error: its message made fit to show
    /// ([`daemon_text`]) before it is cut to 300 characters, so no cut
    /// leaves part of a credential.
    pub(crate) fn rpc(method: &'static str, code: i64, message: &str) -> Self {
        const LIMIT: usize = 300;
        let message = daemon_text(message);
        let mut text: String = message.chars().take(LIMIT).collect();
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

#[cfg(test)]
mod tests {
    use super::*;

    const BEARER: &str = "FAKE-SENTINEL-TOKEN-0123456789";
    const KEY: &str = "sk-FAKESENTINEL0123456789abcdef";
    const JWT: &str = "eyJhbGciOiJub25lIn0.eyJzdWIiOiJmYWtlIn0.ZmFrZS1zaWc";
    const QUERY: &str = "FAKE-QUERY-SENTINEL-0123";
    const OPAQUE: &str = "opaque-fake-gateway-token-0123";

    fn assert_clean(text: &str) {
        for sentinel in [
            BEARER,
            KEY,
            JWT,
            QUERY,
            OPAQUE,
            "FAKESENTINEL",
            "SENTINEL-TOKEN",
        ] {
            assert!(!text.contains(sentinel), "{sentinel} in {text}");
        }
    }

    #[test]
    fn daemon_errors_lose_credential_shapes_and_quoted_source() {
        // Codex's unexpected-status error carries the upstream body and the
        // request URL with its query.
        let status = format!(
            "unexpected status 401 Unauthorized: {{\"error\":\"Bearer {BEARER} is invalid\",\
             \"key\":\"{KEY}\",\"jwt\":\"{JWT}\"}}, url: https://gw.example/v1/responses?api-key={QUERY}&x=1"
        );
        // A configuration error quotes the offending line of config.toml.
        let config = format!(
            "failed to load configuration: TOML parse error at line 5, column 30\n  |\n5 | \
             experimental_bearer_token = \"{OPAQUE}\n  |                              ^\n\
             invalid basic string\n"
        );
        for message in [status.as_str(), config.as_str()] {
            let error = Error::rpc("thread/start", -32600, message);
            let text = error.to_string();
            assert_clean(&text);
            assert!(!text.contains('\n'), "{text}");
            assert_clean(&daemon_text(message));
        }
        let text = Error::rpc("thread/start", -32600, &config).to_string();
        assert!(
            text.contains("failed to load configuration: TOML parse error at line 5, column 30"),
            "{text}"
        );
        assert!(text.contains("invalid basic string"), "{text}");
        let text = Error::rpc("turn/start", -32600, &status).to_string();
        assert!(text.contains("unexpected status 401"), "{text}");
        assert!(text.contains("<redacted>"), "{text}");
    }

    /// The scrub runs before the cut: a key that straddles the 300th
    /// character leaves no part of itself behind.
    #[test]
    fn no_cut_leaves_part_of_a_credential() {
        let message = format!("{} {KEY} tail", "x".repeat(290));
        let text = Error::rpc("thread/start", -32600, &message).to_string();
        assert!(!text.contains("sk-FAKE"), "{text}");
        assert!(text.ends_with('…'), "{text}");
    }

    /// Only Codex's own words for a thread or turn that isn't there mean
    /// there is nothing to release; an overloaded daemon, another active
    /// turn, a draining daemon or an internal error don't.
    #[test]
    fn nothing_to_release_is_known_by_codex_words() {
        let refusal = |code, message: &str| Error::rpc("turn/interrupt", code, message);
        let unknown = refusal(
            -32600,
            "thread not found: 019a0000-0000-7000-8000-000000000000",
        );
        assert!(unknown.is_unknown_thread() && !unknown.is_no_active_turn());
        assert!(refusal(-32600, "invalid thread id: bad").is_unknown_thread());
        let idle = refusal(-32600, "no active turn to interrupt");
        assert!(idle.is_no_active_turn() && !idle.is_unknown_thread());
        for other in [
            refusal(Error::OVERLOADED, "Server overloaded; retry later."),
            refusal(-32600, "expected active turn id turn-1 but found turn-2"),
            refusal(-32600, "thread runtime is no longer accepting interrupts"),
            refusal(-32600, "Server is draining; retry after reconnecting"),
            refusal(-32603, "thread not found: internal"),
            Error::Closed(CloseReason::Closed),
            Error::Timeout("turn/interrupt request"),
        ] {
            assert!(
                !other.is_unknown_thread() && !other.is_no_active_turn(),
                "{other}"
            );
        }
    }

    #[test]
    fn ordinary_text_is_kept() {
        for message in [
            "model gpt-test is not available | try another",
            "thread not found",
            "a | b",
        ] {
            assert_eq!(daemon_text(message), message);
        }
        assert_eq!(daemon_text("first\nsecond\tthird"), "first second third");
    }
}
