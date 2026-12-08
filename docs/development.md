# Development

The workspace is an implementation in progress. These checks cover the Rust
workspace and synthetic fixtures; passing them does not establish Pi feature
parity, managed installation, or inference qualification. The
[implementation plan](implementation-plan.md) defines those gates.

Use Rust 1.100.0 for development, as pinned in `rust-toolchain.toml`. The minimum
supported Rust version (MSRV) is 1.89.0, and every crate uses edition 2024. Install
Rust through rustup, plus the platform's C compiler and linker. The store builds
its bundled SQLite dependency. No model, GPU, Node.js, or Python inference
environment is needed for the foundation checks.

```sh
rustup toolchain install 1.100.0 --profile minimal --component rustfmt --component clippy
rustup toolchain install 1.89.0 --profile minimal
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo check --workspace --all-targets --all-features --locked
cargo test --workspace --all-targets --all-features --locked
cargo test --workspace --doc --all-features --locked
RUSTDOCFLAGS='-D warnings' cargo doc --workspace --no-deps --all-features --locked
cargo +1.89.0 check --workspace --all-targets --all-features --locked
cargo +1.89.0 test --workspace --all-targets --all-features --locked
cargo +1.89.0 test --workspace --doc --all-features --locked
```

Keep `Cargo.lock` checked in. Dependency updates must pass on both compilers;
raising the MSRV requires an explicit change to the workspace metadata, CI,
and this document.

## Development chats

From the repository root, build the CLI with `cargo build -p strapon --locked`.
The foreground daemon can
use an existing Qwen-compatible endpoint without installing or controlling its
backend. The following example uses an existing local endpoint; adjust its URL
and model name to match your backend. Create sibling state and config directories
under a temporary development root:

```sh
export STRAPON_DEV_BIN="$PWD/target/debug/strapon"
export STRAPON_DEV_ROOT="$(mktemp -d /tmp/strapon-dev.XXXXXX)"
export STRAPON_HOME="$STRAPON_DEV_ROOT/state"
export STRAPON_CONFIG_HOME="$STRAPON_DEV_ROOT/config"
"$STRAPON_DEV_BIN" daemon run \
  --endpoint http://127.0.0.1:8000/v1/chat/completions \
  --tokenizer-endpoint http://127.0.0.1:8000/v1/tokenize
```

Keep this foreground daemon running while using clients. There is no managed
autostart or `setup` command yet. If authentication is required, add
`--auth-env VARIABLE_NAME`; the value is read
from that environment variable and never passed in command arguments. Omitting
`--endpoint` keeps the daemon in journal-only mode. The tokenizer URL is optional
and must match the backend's rendered chat template; without it, context sizing
uses the labeled conservative estimate. Tokenization can load model weights and
shares inference admission with generation and compaction.

The CLI defaults to model `local-qwen4`, a 1,048,576-token context, and a
32,768-token output ceiling. These are the existing Mac profile's settings.
Use `--model`, `--context-tokens`, and `--output-tokens` for another supported
endpoint profile; the defaults do not establish what fits on other hardware.

In a second terminal, set `STRAPON_DEV_BIN`, `STRAPON_HOME`, and
`STRAPON_CONFIG_HOME` to the same values, then change into a project directory:

```sh
cd /absolute/project/path
"$STRAPON_DEV_BIN"
"$STRAPON_DEV_BIN" 'Inspect the failing tests'
"$STRAPON_DEV_BIN" resume
"$STRAPON_DEV_BIN" resume SESSION_ID
"$STRAPON_DEV_BIN" continue
```

Each line is a separate way to open a chat. `resume` opens the cross-project
picker or attaches directly by ID. `continue` selects the most recently updated,
nonarchived root chat for the current directory. `--resume`, `--continue`, and
`--session SESSION_ID` provide equivalent top-level aliases. Attaching to an
existing chat does not generate a turn. Enter a prompt after attaching.

Without directory overrides, state lives in `~/.local/share/strapon` and the
configuration directory is `~/.strapon`. `--state-dir` and `--config-dir`
override those paths for an invocation. The global settings file and settings
editor remain to be implemented.

### Terminal controls

The terminal client displays the transcript, current model progress, run state,
and input editor. Live previews are temporary snapshots; saved messages replace
them when committed. Oversized saved text shows a bounded preview and its blob
reference. Full text remains stored for model replay and print output.

| Control | Behavior |
| --- | --- |
| Enter | Submit the draft or select a picker row |
| Alt-Enter or Ctrl-J | Insert a newline |
| Alt-Up / Alt-Down | Navigate input history |
| Tab | Complete a slash command |
| Ctrl-T / Ctrl-O | Toggle reasoning / tool display |
| Page Up / Page Down | Scroll the transcript |
| Esc or Ctrl-C | Request a pause of the active turn; Esc returns from the picker to an attached chat |
| Ctrl-Q or `/quit` | Detach the client while accepted work continues |

Available commands are `/help`, `/rename NAME`, `/new`, `/resume [ID]`, `/pause`,
`/run-resume`, `/session`, `/older`, `/latest`, and `/quit`. `/run-resume` retries
an unfinished turn after its blockers are resolved. A new prompt cannot replace
an unfinished turn. Goal loops, steering queues, `/settings`, model switching,
MCP/browser tools, and the remaining Pi interface features are still pending.

### Print, piped input, and JSONL

Print mode waits for its requested turn and writes only its final assistant text
to stdout. Reasoning and tool commentary stay out of plain output. A stopped
turn can return its partial assistant text with a nonzero exit status.

```sh
"$STRAPON_DEV_BIN" --print 'Explain this project'
"$STRAPON_DEV_BIN" --print --session SESSION_ID 'Check the latest change'
"$STRAPON_DEV_BIN" --json 'Explain this project'
printf 'A failing test log\n' | "$STRAPON_DEV_BIN" 'Find the cause'
```

Redirected stdin or stdout selects print mode automatically. Piped input must be
UTF-8 and precedes the explicit prompt without an inserted separator, matching
Pi. Combined input is limited to 4 MiB; larger inline messages are uploaded as
text blobs before the turn is submitted. Input above the limit is rejected. Plain
output retrieves the full final text from stored blobs when needed.

`--json` emits versioned JSONL records for session start, durable journal events,
preview snapshots, and run end. Preview cursors and journal cursors are separate;
each preview replaces the previous display snapshot for its lease. Partial tool
arguments in a preview are display data only.
Diagnostics go to stderr. `rpc` proxies the versioned request/response protocol
as JSONL without adding human-readable text to stdout.

| Print exit code | Meaning |
| --- | --- |
| 0 | Requested turn completed |
| 1 | Client, protocol, or other operational error |
| 2 / 3 / 4 / 5 | Run paused / blocked / interrupted / cancelled |
| 130 | This client received Ctrl-C |

Ctrl-C records a pause request for the accepted execution epoch and waits for
cleanup. A second Ctrl-C detaches while cleanup remains owned by the daemon.
If acceptance or cancellation cannot be confirmed, the diagnostic includes the
run ID for inspection. A closed output pipe or client disconnect detaches without
requesting cancellation. Print sessions are persistent; ephemeral sessions are
not implemented yet.

### Session and run inspection

`session new --cwd /absolute/project/path` creates a session and captures the
client environment. `session prompt SESSION_ID 'task text'` submits work, prints
a durable receipt, and disconnects immediately. `run show RUN_ID`, `run list`,
and `session history SESSION_ID` inspect progress. `session append` adds history
without starting inference.

`run cancel RUN_ID` journals a pause request, then signals execution. Its receipt
does not claim that cleanup has already finished. `run resume RUN_ID` acquires a
new execution epoch after the previous actor retires; uncertain tool effects must
be reconciled first. These commands accept an explicit `--epoch` when a caller
needs to reject state changes since an earlier observation. After a daemon
restart, inspect unfinished runs and resume them explicitly. Automatic goal
continuation and managed services remain later milestones.

### Skills and captured environments

New sessions save their launching client's environment in private storage.
Tools and skill discovery use that snapshot when the session resumes. Skill
discovery reads `HOME`, with optional absolute `CODEX_HOME` and
`CLAUDE_CONFIG_DIR` overrides, to find global Codex skills, global Claude skills,
and enabled user-installed Claude plugin skills. Without a captured `HOME`,
there are no implicit global skill directories.

The model initially receives a bounded metadata index of skill names,
descriptions, and paths. That index uses some context; full bodies are read only
when the model calls `load_skill` for a relevant skill. Loaded instructions are
stored with source provenance and enter the active context without duplicating
an already loaded body. Discovery does not execute plugin code. Skill settings
are currently configurable through the Rust runtime API; the user-facing global
settings interface remains pending.

## Feature boundaries

Run these commands separately from a workspace build. Workspace feature
unification can enable the runtime server through the CLI and hide an unwanted
dependency in the client configuration.

```sh
cargo check -p strapon-runtime --no-default-features --features client --all-targets --locked
cargo check -p strapon-tools --no-default-features --features sdk --all-targets --locked
cargo build -p strapon-tui --all-targets --locked
cargo tree -p strapon-runtime --no-default-features --features client --edges normal --prefix none --format '{p} features=[{f}]' --locked
cargo tree -p strapon-tools --no-default-features --features sdk --edges normal --prefix none --format '{p} features=[{f}]' --locked
cargo tree -p strapon-tui --edges normal,build,dev --prefix none --format '{p} features=[{f}]' --locked
```

Repeat the checks and isolated TUI build with `cargo +1.89.0` when changing
features or dependencies.
The runtime's normal client dependency tree must exclude `strapon-store`,
`strapon-agent`, and `strapon-models`. The SDK must also exclude
`strapon-runtime`, the MCP client, and native search/process libraries. CI verifies
these trees and checks that only the requested root feature is enabled. Keep the
dependency exclusions current as native tools and MCP gain dependencies; the SDK
must stay usable without either implementation.

The TUI's normal, build, and development dependency trees must exclude
`strapon-agent`, `strapon-store`, `strapon-models`, and `strapon-tools`. Its
`strapon-runtime` dependency must enable exactly the `client` feature. CI builds
the TUI separately and checks all three dependency kinds so test helpers cannot
silently pull execution back into the terminal client.

## CI and packaging

[Checks](../.github/workflows/checks.yml) runs on macOS 15 ARM64 and Ubuntu 24.04
x86_64 with Rust 1.100.0 and 1.89.0. It verifies the runner architecture, builds
and tests the workspace, checks the client and SDK configurations, and builds the
TUI in isolation with its normal/build/development dependency boundary enforced.
Formatting,
Clippy, and rustdoc use the development compiler. The small dependency and
package inspectors use the hosted runner's Python 3 standard library.

Every crate inherits `publish = false`. CI inspects resolved package metadata,
checks version requirements on local path dependencies, and lists each package's
files. It requires source targets, README, and the MIT license, and rejects files
outside the declared source/test and package-metadata paths. To inspect the same
inputs locally:

```sh
cargo metadata --locked --no-deps --format-version 1
cargo package --workspace --list --locked --allow-dirty
```

`--allow-dirty` permits content inspection during development; it does not
publish or build an archive. These checks do not prove that the crates build
independently after packaging. A later gate will stage their versioned
dependencies in a temporary local registry and build the packaged artifacts in
dependency order. Do not run `cargo publish` or enable publication without the
user's authorization.

Crate packages currently include their own `src/` and `tests/` directories.
Repository-level fixtures are not included. Tests that depend on those fixtures
will need fixture staging or a separate nonpublished test runner for the package
rehearsal.

## Fixtures and live qualification

Use synthetic sessions and fake providers for automated tests. Keep temporary
runtime state outside the working tree or under ignored `.local/`; never point a
test at a live installation's state directory. The
[Pi baseline](baseline-parity.md) records the fixture source and expected
projection behavior. Its committed fixtures can be consumed without installing
Pi; recapturing them requires the pinned Pi and Node versions recorded there.

Model downloads, backend installation, live browser checks, long-context tests,
memory measurements, and NVIDIA qualification run separately from this workflow.
Passing CPU-only CI makes no claim about the Mac's 1M-token profile or Linux
inference support. Record hardware, versions, commands, and measured results for
those gates as the plan requires. Keep credentials, private chats, connection
details, model weights, and runtime databases out of Git and crate contents.
