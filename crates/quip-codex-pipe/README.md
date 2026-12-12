# quip-codex-pipe

> Part of [Quip](https://github.com/sam0x17/quip), a local coding agent. To install Quip, run
> `cargo install --locked quip-cli`. This crate serves Quip's own crates, and
> its API may change in any 0.x release.

The client the codex-pipe transport uses to reach the user's own Codex
app-server daemon. Quip never starts, stops or reconfigures the daemon; it
attaches to the one already running for a `CODEX_HOME`.

- **Socket.** The daemon binds its socket in `/tmp/codex-daemon-<uid>` (mode
  0700), under the SHA-256 of the canonical path
  `$CODEX_HOME/app-server-control/app-server-control.sock`, and publishes a
  symlink to it at that path. Quip accepts the symlink only when it names
  exactly that socket, as Codex's own clients do, so a link copied from
  another `CODEX_HOME` or pointing anywhere else is refused before anything
  connects. The directory must be a real directory the current user owns
  with mode 0700, and the socket must belong to that user too. A missing or
  stale symlink, or a connect that is refused or takes over 500 ms, means the
  daemon isn't running.
- **Upgrade.** WebSocket over that socket, on the path `/` only. The path is a
  constant, so the client can't reach the daemon's other endpoints.
- **Closed method set.** The client can send `initialize`, `initialized`,
  `account/read`, `modelProvider/list`, `thread/start`, `thread/inject_items`,
  `turn/start`, `turn/interrupt` and `thread/unsubscribe`, answers to
  `item/tool/call`, and refusals of the daemon's other requests on Quip's own
  threads. Each request is a variant of a private enum with typed parameters;
  no function takes a method name. `account/read` always sends
  `refreshToken: false`. `thread/start` always asks for an ephemeral thread
  with approval policy `never`, a read-only sandbox, no execution
  environments, raw events and the per-thread overrides that switch off
  Codex's own content (`PURITY_OVERRIDES`); its config can't name any other
  key. A source test checks that no other method name appears in the crate.
- **Frames.** JSON-RPC without the `jsonrpc` field, in text frames of at most
  16 MiB each way, or less outbound when the daemon advertises less. A larger
  inbound frame closes the connection; a larger outbound one is refused before
  anything is sent.
- **Router.** Answers are matched by id. Notifications and `item/tool/call`
  requests go to the thread they name, from the moment `thread/start`
  answers. Only a request that names one of the connection's threads is ever
  answered: Codex sends some requests, its token refresh among them, to
  every connection and takes the first answer, so the client leaves the rest
  for the client that owns them. A tool call nobody can take, on a released
  thread or with parameters that don't parse, gets its turn interrupted
  rather than an answer, which would make Codex sample again. Dropping a
  thread's events releases the thread: its open turn is interrupted and the
  thread unsubscribed. The same happens to a thread whose start nobody waits
  for or whose start answer doesn't parse, and a turn whose start nobody
  waits for is interrupted.
  Connection-wide notifications (`account/updated`,
  `account/rateLimits/updated`) go to the connection's events, at most 256
  waiting. `initialize` opts out of the lifecycle broadcasts about every
  thread in the daemon, which carry the user's own threads' previews and
  names.
- **Tools.** Quip's tools go out as one `quip` namespace, under Codex's
  dynamic-tool naming rules. Codex reserves the `mcp__` prefix that Quip's MCP
  and browser tools carry, so those names travel as `mcp-…` and the model's
  calls map back.
- **Privacy.** `account/read` keeps the account's type and plan alone; the
  email and every other field are skipped while parsing. `modelProvider/list`
  keeps ids, names, base URLs (hidden from `Debug`) and kinds. A parse error
  carries its position, never the text that failed. The daemon's own text
  in errors and turn errors (`daemon_text`) loses the source lines it quotes,
  such as the `config.toml` line a TOML parse error shows, and anything
  shaped like a credential (EP §10.3), and error messages are then cut to
  300 characters. The crate does no logging, and caps
  the `log` crate at debug level in every binary that links it, so
  tokio-tungstenite's trace logs of whole frames compile to nothing.

The crate depends on Tokio and a pinned `tokio-tungstenite`, and of Quip's
crates only on `quip-external-config`, without its `credentials` feature,
for the scrub. Only the daemon uses it: CI checks that it stays out of the runtime
client's and the TUI's dependency trees.
