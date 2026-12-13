//! The codex-pipe transport's client for the user's Codex app-server daemon
//! (`codex-pipe-transport.md`, CP §4.1, §15.2, §16).
//!
//! - **Socket.** [`socket::verify`] accepts `$CODEX_HOME`'s control socket
//!   only as Codex's own clients do: a symlink to exactly the socket a daemon
//!   for this `CODEX_HOME` binds, `<realpath of /tmp>/codex-daemon-<euid>/`
//!   and the SHA-256 of the canonical link path, in a directory the current
//!   user owns with mode 0700, at a socket that user owns. The connect gets
//!   [`socket::CONNECT_TIMEOUT`].
//! - **Upgrade.** WebSocket over that socket, always on [`UPGRADE_PATH`]. The
//!   path is a constant, so the client can't reach the daemon's other
//!   endpoints, its shutdown endpoint among them.
//! - **Closed method set.** The only requests are the variants of a private
//!   enum, one per method in [`METHODS`], each with typed parameters. No
//!   function takes a method name, `account/read` always says
//!   `refreshToken: false`, and `thread/start` always asks for an ephemeral
//!   thread with no execution environment.
//! - **Frames.** JSON-RPC without the `jsonrpc` field, in text frames of at
//!   most [`MAX_FRAME_BYTES`] each way (less outbound when the daemon
//!   advertises less). A larger inbound frame closes the connection; a larger
//!   outbound one is refused before anything is sent.
//! - **Router.** Responses are matched by id. Notifications and the daemon's
//!   `item/tool/call` requests go to the thread they name; unknown
//!   notifications are dropped. Only a request on one of this connection's
//!   threads is ever answered: Codex sends some requests to every connection
//!   and takes the first answer. Other requests on Quip's threads are
//!   declined, and a tool call nobody can take gets its turn interrupted
//!   instead of an answer, which would make Codex sample again. Dropping a
//!   thread's [`ThreadEvents`] releases the thread.
//! - **Privacy.** `account/read` keeps the account's type and plan alone,
//!   `modelProvider/list` keeps ids, names and kinds, and parse errors carry
//!   positions, never the text that failed. Nothing here logs, and the
//!   `log` crate is capped at debug level wherever this crate is linked, so
//!   tokio-tungstenite's trace logs of whole frames compile to nothing.
//!
//! The crate is a leaf of the daemon: the runtime client and the TUI never
//! depend on it.

mod account;
mod connection;
mod error;
mod messages;
mod methods;
mod rpc;
pub mod socket;
pub mod tools;

pub use account::{
    AccountKind, AccountSummary, GatewayAuth, ProviderKind, ProviderList, ProviderSummary,
};
pub use connection::{
    CONNECTION_EVENTS, ConnectOptions, Connection, ConnectionEvents, ThreadEvents,
};
pub use error::{CloseReason, Error, Untrusted, daemon_text};
pub use messages::{
    CodexVersion, ConnectionEvent, ErrorInfo, ServerInfo, ThreadEvent, ThreadNotification,
    ThreadStarted, TokenUsage, ToolCall, TurnError, TurnStatus, UnsubscribeStatus,
};
pub use methods::{
    FixedValue, METHODS, OPTED_OUT_NOTIFICATIONS, PURITY_OVERRIDES, ServiceTier, ThreadConfig,
    ThreadStart, ToolCallAnswer, ToolOutput, addressable,
};
pub use rpc::{RequestId, ThreadId, TurnId};

/// The only path the client upgrades on.
pub const UPGRADE_PATH: &str = "/";

/// The largest WebSocket frame either side may send: the daemon's
/// `x-codex-websocket-max-unfragmented-message-bytes` in Codex 0.175.0.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// The client name `initialize` sends. Codex puts it in its process-wide
/// user agent (CP §14.4).
pub const CLIENT_NAME: &str = "quip";

/// The client title `initialize` sends.
pub const CLIENT_TITLE: &str = "Quip";
