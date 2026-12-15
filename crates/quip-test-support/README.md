# quip-test-support

Fake servers, failure injection and shared fixtures for Quip's own tests.

This package is never published and is never a normal dependency of a product
crate. A crate that uses it declares a path-only development dependency, which
Cargo strips when it packages that crate:

```toml
[dev-dependencies]
quip-test-support = { path = "../quip-test-support" }
```

CI rejects any other kind of dependency on this package, and the package
rehearsal leaves it out. The base features depend on no Quip crate other than
`quip-types`, so the terminal client can use them without reaching the store,
agent, model or tool crates.

Base modules:

- `bounded`: a ten-second bound for fixture waits and an `eventually` poll.
- `dirs`: private `/tmp` state, config and working directories that refuse to
  resolve inside the developer's home or a live Quip installation.
- `fixture_bin`: the path of a binary from any workspace package, built once
  per test process into `<target>/quip-test-fixtures` with
  `cargo build --offline --locked`. `QUIP_TEST_BIN_<NAME>` (upper case, `-` as
  `_`) names a prebuilt copy instead.
- `http`: a scripted HTTP/1.1 server on a loopback port. Requests match
  exchanges by method and path; replies choose content-length or chunked
  framing and can hold, delay, truncate (FIN) or reset (RST) the connection.
  Unexpected, oversized or unrequested exchanges fail `finish`. A fake of a
  stateful protocol computes each reply with `respond_with` instead; a
  problem the responder reports, or a panic in it, also fails `finish`.
  `Reply::with_schedule` writes each body piece at a deadline after the
  headers, so a fake can stream at a set rate. Every reply records when its
  request started and finished arriving, when its headers and each piece were
  written and when it completed (`FakeHttp::timings`, `wait_for_replies`,
  and `wait_for_timings` for a condition under the caller's own bound),
  carrying the label `Reply::with_tag` gave it. `problems` lists the fixture
  failures recorded so far.
  `refused_endpoint` names a loopback port that it bound and released, so
  connections are refused until something binds it. Nothing holds the port in
  between: another process can take it, and `FakeHttp::start_on` then fails.
- `sse`: OpenAI chat-completions event builders and complete replies: answers,
  tool calls, reasoning, usage, context overflow, memory admission, a
  transient 503, malformed JSON, UTF-8 split across chunks, a duplicate end
  marker, and a partial tool call followed by a wire fault.
- `process`: `ChildGuard`, which kills a child and the process group it leads
  and reaps it on drop, and never signals a PID it has already reaped.
  `helper!` declares an ignored test whose body runs only in a copy of the
  test binary that `reexec!` starts for it (with `--exact`, `--ignored`,
  `--nocapture` and one test thread), for tests that kill or crash a process.
  libtest succeeds when no test matches, so check an effect of the helper,
  not just its exit status. `PidHolder` runs `sh -c 'echo $$ > FILE; exec
  sleep 600'` so a test can record a live PID. `sigkill`, `sigkill_group` and
  `assert_gone` signal and check processes, and refuse to signal the test
  process, its group or `init`.
- `mcp`: fake MCP servers. `StdioScript` generates a stdio server as a
  POSIX shell script; stdio fakes stay shell scripts because libtest writes to
  standard output before a re-executed helper's body runs, which would
  corrupt the protocol. Each tool answers its calls with scripted
  `CallBehavior`s in turn: text or a raw result, an exit, a hang that keeps
  reading, a stall that stops reading, a truncated line, a line that is not
  JSON, an oversized result, a `tools/list_changed` notification first, or
  withdrawal from later listings. The server can append each call to a
  ledger, tagged with an environment variable to tell clients apart, record
  its PID and its `env -0` environment at startup, log the notifications it
  receives, and refuse to start unless its arguments and variables arrive as
  given. `FakeMcpHttp` serves Streamable HTTP through `respond_with`, either
  protocol 2026-07-28 through `server/discover` or, with `legacy_sessions`,
  2025-11-25 through `initialize` and `Mcp-Session-Id`. It pages tool lists,
  answers calls with JSON, an event stream or a bare status, expires a
  session on cue, and can require an exact `Bearer` header. It records the
  methods, call parameters and `Authorization` headers it received, and a
  request that breaks the protocol's headers fails `finish`.
- `extension`: `ExtensionScript`, a native extension generated the same
  way. It speaks the newline-delimited JSON extension protocol as literal
  frames, which the self-tests decode with `quip_tools::extension`, so
  protocol drift fails a test rather than a build. Each tool answers its
  invocations with scripted `InvokeBehavior`s: output, an exit, a hang, a
  stall, a truncated line, a line that is not JSON, an oversized result, or
  a result for another request ID. Commands reply with output and an
  optional panel, declared or not. It can select another protocol revision,
  leave out cancellation, or stop reading after `describe`, and has the
  ledger, PID, environment and start-condition knobs of `StdioScript`. Its
  ledger records tool names, `/command` for commands and `(shutdown)`.
- `script`: `pids` and `environment` read the PID files and environment
  dumps that the generated fakes write.
- `fault`: the `quip_types::fault` plan types, and `wait_reached`, which
  waits for the `<point>.<pid>.reached` marker of a paused or hung process
  and returns its PID. It returns each process once per point, so after a
  test kills a paused daemon and restarts it with the same markers directory,
  the next wait finds the new daemon, not the old marker. This package does
  not enable `quip-types/fault-injection`; a crate whose tests inject faults
  enables it in its own development dependencies, and without it installing
  or passing a plan panics.
- `provider`: `FakeProvider`, a fake model endpoint on
  `/v1/chat/completions` with an optional oMLX-style `/v1/tokenize` route. It
  exposes the request bodies, which are the model context, and counts requests
  that contain a string.
- `oracle`: checks of what an interrupted write may leave behind. A document
  must equal one of the allowed versions byte for byte, only a hidden
  `.<name>.<id>.tmp` may sit beside it, and `DirSnapshot` records the bytes,
  permission bits and inode of every entry in a tree, so a test can prove that
  a refused operation changed nothing. Capture a tree only when nothing is
  writing to it: a file that changes while it is read is recorded as read.
- `ledger`: `EffectLedger`, a file that a tool, hook or fake appends one line
  to per external effect, so a test can prove an effect ran exactly once.
- `canary`: unique `QUIP_CANARY_<UUID v7>` secrets and `SecretScan`, which
  searches directory trees, files and captured bytes for every encoding of
  them (raw, JSON, percent and form encoding, hex, standard and URL-safe
  base64 at each of the three alignments a larger encoded document can give
  it, and the `NAME=value\0` environment entry) and reports each
  occurrence's source and byte offset. Symbolic links, FIFOs and devices are
  not read, and a missing source fails the scan rather than passing it. The
  scan finds only contiguous bytes, and SQLite can split a long value across
  overflow pages and log frames, so `assert_absent` refuses SQLite databases,
  write-ahead logs and rollback journals. Exclude them and check their rows.

The `tools` feature adds `pid::ScriptedInspector`, which supplies a process
identity to the daemon and records which PIDs it inspected after a restart.

The `quip-pty-exec PROGRAM [ARGS...]` binary starts a new session, makes its
standard input (a pseudo-terminal) the controlling terminal and replaces
itself with `PROGRAM`. Without it, a terminal program under test would query
the test runner's own `/dev/tty`. Other packages reach it with
`fixture_bin("quip-test-support", "quip-pty-exec")`, or embed the same
trampoline with `pty_exec::run`, as `quip-perf __pty-exec` does.

The `pty` feature adds `pty`, a harness for terminal programs that depends on
`vt100`:

- `Terminal::spawn(Spawn)` opens a pseudo-terminal (120x40 by default) with
  rustix's safe calls and starts a program through a trampoline with an empty
  environment plus the variables the test names. The harness keeps its own
  descriptor of the secondary side until the program exits, which a reaper
  thread waits for and records.
- A reader thread stamps each chunk of output with its arrival time and does
  nothing else; a parser thread feeds it to a `vt100` screen, answers cursor
  position, device attribute, kitty keyboard and OSC 10/11/4 color queries
  as a dark or light terminal would (`Replies`), and counts synchronized
  output frame ends (`CSI ? 2026 l`).
- `Predicate`s name conditions on the screen. `expect` starts watching
  before the input that should satisfy one is written, and `wait` returns
  the arrival time of the first chunk after which it held, so a latency is
  `wait - write` with neither thread's scheduling in it. `quiet` waits for a
  pause in the output, and a `Timeout` carries the screen. A wait ends as
  soon as the program has exited and its output has ended (or 2 s after
  either alone), and its `Timeout` carries the exit status.
- `finish` waits for the program, kills its process group if it does not
  exit, and reports when it exited and whether it restored line editing and
  echo.
- `pty::keys` holds key encodings: control bytes, `CSI u` sequences with
  modifiers and bracketed paste.

Part of the [Quip workspace](https://github.com/sam0x17/quip). See the
[development guide](https://github.com/sam0x17/quip/blob/main/docs/development.md)
for how the fixtures are used. Publication is disabled.
