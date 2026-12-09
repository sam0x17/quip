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

From the repository root, build the CLI with `cargo build -p quip-cli --locked`.
The foreground daemon can
use an existing Qwen-compatible endpoint without installing or controlling its
backend. The following example uses an existing local endpoint; adjust its URL
and model name to match your backend. Create sibling state and config directories
under a temporary development root:

```sh
export QUIP_DEV_BIN="$PWD/target/debug/quip"
export QUIP_DEV_ROOT="$(mktemp -d /tmp/quip-dev.XXXXXX)"
export STRAPON_HOME="$QUIP_DEV_ROOT/state"
export STRAPON_CONFIG_HOME="$QUIP_DEV_ROOT/config"
"$QUIP_DEV_BIN" daemon run \
  --endpoint http://127.0.0.1:8000/v1/chat/completions \
  --tokenizer-endpoint http://127.0.0.1:8000/v1/tokenize
```

Keep the foreground daemon running while using clients. If authentication is
required, pass `--auth-env VARIABLE_NAME` or `--auth-file PATH`. Both flags
pass a reference to the credential. With no settings file or endpoint flag, the
foreground daemon starts in journal-only mode. The optional tokenizer URL must
match the backend's rendered chat template. Without it, context sizing uses a
conservative estimate. Tokenization can load model weights and shares inference
admission with generation and compaction.

The CLI defaults to model `local-qwen4`, a 1,048,576-token context, and a
32,768-token output ceiling. These are the existing Mac profile's settings.
Use `--model`, `--context-tokens`, and `--output-tokens` for another supported
endpoint profile; the defaults do not establish what fits on other hardware.

In a second terminal, set `QUIP_DEV_BIN`, `STRAPON_HOME`, and
`STRAPON_CONFIG_HOME` to the same values, then change into a project directory:

```sh
cd /absolute/project/path
"$QUIP_DEV_BIN"
"$QUIP_DEV_BIN" 'Inspect the failing tests'
"$QUIP_DEV_BIN" resume
"$QUIP_DEV_BIN" resume SESSION_ID
"$QUIP_DEV_BIN" continue
```

Each line is a separate way to open a chat. `resume` opens the cross-project
picker or attaches directly by ID. `continue` selects the most recently updated,
nonarchived root chat for the current directory. `--resume`, `--continue`, and
`--session SESSION_ID` provide equivalent top-level aliases. Attaching to an
existing chat does not generate a turn. Enter a prompt after attaching.

New installations store state in `~/.local/share/quip` and settings in
`~/.quip/settings.toml`. An existing Strapon preview keeps its original state
and config binding until the Quip directories have been initialized. Use
`--state-dir` and `--config-dir` to override the paths for an invocation.

### Saved settings and user services

Use the following in the same isolated directories as the foreground example.
Adjust the endpoint and context limits to the server and machine you are using.

```sh
"$QUIP_DEV_BIN" settings init --stdin <<'TOML'
schema_version = 1
revision = 0

[execution]
mode = "external_qwen"
endpoint = "http://127.0.0.1:8000/v1/chat/completions"
model = "local-qwen4"
context_tokens = 1048576
output_tokens = 32768
TOML

"$QUIP_DEV_BIN" daemon install
"$QUIP_DEV_BIN" daemon start
"$QUIP_DEV_BIN" daemon status
```

Stop the foreground daemon before starting the user service. The service uses
launchd in the macOS GUI login session or the systemd user manager on Linux.
Linux logout behavior depends on whether the user manager stays active. The
service starts the Quip daemon and connects to the configured endpoint.
Engine installation and ownership are separate milestones.

For an authenticated service, add `[execution.auth]` with `kind = "file"`
and an absolute `path` to a private credential file with mode 0600. Foreground
configuration can also use `kind = "environment"` and a variable `name`.

`settings show --json` displays the saved revision and the last applied record.
`settings edit` opens a private copy in the configured editor. Use
`settings update --stdin` for a complete TOML document or
`settings update --system-prompt-stdin` for just the custom prompt. CLI edits
reject concurrent changes to the underlying file. Saved settings apply when the
daemon next starts. The custom prompt is limited to 64 KiB and is applied to
existing chats when their next execution begins.

In chat, `/settings` edits the system prompt and global skill discovery.
Use the arrow keys to move and Space or Enter to toggle a checkbox. Fullscreen
mode also accepts clicks. Choose **Save and apply changes** to save the draft.
**Appearance** (also available as `/appearance`) sets the defaults for showing
thinking blocks and expanding tool output. Ctrl-T and Ctrl-O toggle those views
in the current client.

With
managed oMLX, it also selects the model, sets the RAM-limited instance count,
and sets the idle unload interval in seconds. Use `0` to keep models loaded
while the daemon runs. When you select a model whose weights are missing,
choose **Save and apply changes** to download and verify it. The panel shows
bytes, speed and ETA. Esc cancels the transfer and keeps the draft. Saving
again resumes a partial download when the source still matches.

Managed edits use the setup transaction. If active work prevents the service
from stopping, the draft stays open so you can retry. If the new service
fails to start, Quip restores the prior settings and service. Foreground
daemons apply saved changes on restart. External inference uses its own model
alias, instance count, and unload policy. Select a catalog entry for the
command to switch to managed oMLX.

`quip doctor` checks local setup and prints the saved settings revision,
the revision loaded by the daemon, service and socket status, and the
readiness of the configured model and tools. Its read-only checks include
the cached verification receipt for managed model files and the startup
configuration for an external endpoint. `quip doctor --json` emits the same
report for scripts. Failed checks exit with status 1. Notices such as a fresh
configuration or a stopped daemon exit with status 0 when all other checks pass.

`quip start`, `quip stop`, and `quip restart` use the same service controls as
their `quip daemon` counterparts. Stop and restart refuse while work is active.
Use `--force` to record a pause and wait for owned work to wind down. Restart
preserves those paused runs for explicit resume. `quip daemon rollback` restores
the previous registration after stop, or removes it after a first install.

`quip engine stop` stops the managed inference backend while the daemon stays
running. The stop inhibits automatic loading across daemon restarts.
`quip engine start` clears the inhibitor and starts the backend. Engine stop
and restart refuse while inference requests are active or queued, or while a
model is loading. Pass `--force` to interrupt Quip's inference for the operation.

`quip engine status` reports the inference backend, automatic loading status,
and available activity. External endpoints support inspection through this
command. `quip daemon status` reports the service registration and lifecycle.
`quip status` reports the daemon and its durable event cursor.

The Cargo install from the official Git repository follows `main`. Opening
a terminal chat starts a background check at most once an hour. If a new
commit is available, Quip builds that revision with Cargo and the locked
dependencies. It waits for active work to finish, starts the new daemon, then
switches the installed command. Open a new terminal chat to use the new CLI.
An open chat can reconnect to the daemon. To check immediately, run
`quip update --wait`. To disable checks on launch, clear **Automatic Quip
updates** in `/settings` or set `auto_update = false` in `~/.quip/settings.toml`.
Cargo installs pinned to a tag, commit, or another branch keep their selected
source.

On a development installation, `quip update --from-binary PATH --sha256 DIGEST
--wait` stages an approved build and applies it when the service is idle. It
switches the executable on PATH after the replacement daemon starts. If you
interrupt the wait, run `quip update --wait` to continue the queued update.
Quip finds the installed `quip` command on PATH, including Cargo installations.
Use `--install-path` to choose a different entry. Queued updates remember that path.

### Lightpanda browser tools

Set `lightpanda_executable` at the top level of `~/.quip/settings.toml` to the
absolute path of a verified Lightpanda 1.0.7 binary. Start the daemon with this
configuration. `lightpanda` defaults to `true`. Disable it in `/settings` or
save `lightpanda = false` to refuse new browser calls immediately. The next
inference request drops their tool definitions when the current tool group
finishes. A browser-only toggle needs no daemon restart.

One browser belongs to each chat. Detaching leaves the browser available to
ongoing work. At idle expiration, or when the daemon stops, Quip closes the
browser and removes its temporary profile. Set `lightpanda_idle_timeout_seconds`
to change the default of 60 seconds. A request already dispatched when you
disable Lightpanda can finish within its original deadline.

### Configured MCP servers

Set up a named server in the global settings file. Stdio uses an absolute
executable path and working directory and passes arguments directly.

```toml
[mcp.servers.notes]
transport = "stdio"
executable = "/absolute/path/to/notes-server"
cwd = "/absolute/path/to/notes"
args = ["--stdio"]
```

The server inherits the chat's captured environment. Set `inherit_environment`
to a list of variable names to pass a subset.

```toml
[mcp.servers.catalog]
transport = "streamable_http"
url = "https://catalog.example/mcp"
auth = { kind = "file", path = "/absolute/path/to/private-bearer-token" }
```

HTTP bearer credentials can come from a private file or a variable in the
chat's captured environment. Use HTTPS or a loopback address when sending
bearer credentials. Each enabled server gets its own connection per root chat.

`quip mcp list` lists the global definitions. Use `quip mcp enable notes` to
approve a server and `quip mcp status notes` to inspect its connections and last
error. `quip mcp disable notes` applies at the next dispatch check. A request
already admitted can finish within its deadline.

The global settings file controls which MCP servers an unrestricted root chat can use. Generic servers can run commands or modify files, so a restricted root chat or a child agent has no connection to them. Lightpanda has its own browser permission. Project manifest review and in-chat MCP controls are planned separately.

### Native extensions

A native extension is an executable that adds model tools, slash commands, and
panels. Name it in the global settings file and give the absolute executable
path. Arguments are passed directly, without a shell.

```toml
[extensions.hello]
command = "/absolute/path/to/quip-hello-extension"
args = []
timeout_seconds = 60
```

Definitions start disabled. `quip extension list` prints them, `quip extension
enable hello` turns one on, and `quip extension disable hello` turns it off.
These commands edit the settings file in place and keep its comments.
`quip extension status hello` asks the daemon how many chats have a running
process, what the last handshake reported, and the last error. Names use 1 to
32 lowercase letters, digits, or hyphens. `timeout_seconds` (1 to 600, default
60) limits each tool call or command.

Each root chat gets its own process for each enabled extension. Quip starts it
the first time the chat needs it: when a turn collects tool definitions, or
when the terminal lists or runs the chat's commands. The process runs in the
chat's working directory with the chat's captured environment and `PWD`, in its
own process group. It stops after 60 idle seconds without an active turn, when
its definition changes or is disabled, or when the daemon stops. A process that
exits is replaced on the next request. Each process handles one request at a
time. While a command runs, the chat's model requests still offer that
extension's tools from its last handshake, and other extensions are not
delayed; a call to the busy extension waits for the command to finish.

Extension tools appear to the model as `ext__<extension>__<tool>`. Like MCP
tools, they require full agent permissions and are not available to child
agents. Each call is journaled before dispatch. A call that times out, crashes
the process, or gets a malformed reply after dispatch is recorded as
`outcome_unknown`, and the turn blocks for reconciliation instead of retrying.
Disabling an extension refuses later calls, including calls to tools already
advertised to a running turn. Extension commands also need full agent
permissions, as `!` shell commands need shell access. With narrower permissions
the terminal reports `extensions require full agent permissions in settings`.

In the terminal, extension commands appear in the `/` menu after built-in
commands and prompt templates, tagged `[u]` like Pi's user-scope extension
commands. A command whose name matches a built-in is skipped with Pi's warning.
The first extension diagnostic appears in the status line, and ctrl+o lists
them all under `[Extension issues]`. When names collide, an extension command
runs instead of a prompt template, as in Pi. When two extensions declare the
same command, Quip keeps the one whose extension name sorts first and reports
the other; Pi offers both as `/name:1` and `/name:2`. Output appears in the
transcript as a notice and failures as error lines. A panel appears as a card
titled with the extension name. Commands and panels are shown only to you; they
do not enter the model's context.

`/reload` restarts the chat's extension processes, so a rebuilt executable takes
effect, and lists their commands again. It leaves processes alone while a turn
is running in the chat, and skips a process that is still running a command.
When no turn is active, Escape cancels a running command; closing the
terminal cancels it too. The extension receives `cancel` and has up to 2
seconds to answer before Quip stops its process. `quip daemon stop` refuses while a command runs, and
`quip daemon stop --force` cancels it.

Only definitions in the global settings file are read. Project-scoped
extensions are not discovered yet; they will need the project trust decision
described in the plan before they can start.

Write an extension with the `quip-tools` SDK feature and default features
disabled. The [hello example](../examples/hello-extension) has one tool, one
command, and one panel; the
[quip-tools README](../crates/quip-tools/README.md#native-extensions) describes
the protocol and its limits. An extension runs with your user permissions and
is not sandboxed.

### Prepare model files

On Apple Silicon with macOS 15 or newer and at least 96 GiB of unified memory,
`quip setup` prepares the pinned oMLX environment and starts the owned Quip
daemon. It installs Lightpanda when enabled. `quip setup --model qwen4-standard`
chooses that model for activation. A rerun uses the saved model and verifies
existing files. If the default model directory is absent, setup looks for the
same pinned model in qwen-pi and can reuse it from its original location.

To reduce unified memory use, run `quip settings edit` and set
`qwen4_ple_ssd_offload = true` under `[execution]` for managed oMLX. After the
daemon restarts, oMLX reads the Qwen4 PLE embedding rows from the existing model
files. This keeps the 8-bit weights and can slow generation. The memory guard
still checks each request.

Resident PLE is the default. A paired benchmark on a 128 GiB M5 Max used the
same 8-bit abliterated weights in two fresh oMLX processes per mode. The four
trials ran in resident, SSD, SSD, resident order with the OS file cache
retained. Requests used greedy decoding with reasoning off.

| Measurement | Resident PLE | SSD-backed PLE |
| --- | ---: | ---: |
| Model load | 10.98 s | 4.23 s |
| Cold chat time to first token | 14.26 s | 4.69 s |
| Loaded footprint after cold chat | 58.40 GiB | 36.94 GiB |
| Warm short time to first token | 0.245 s | 0.273 s |
| Warm short decode | 112.9 tokens/s | 99.9 tokens/s |
| Warm 17,106-token time to first token | 9.37 s | 10.36 s |
| Warm 17,106-token effective prompt throughput | 1,823 tokens/s | 1,649 tokens/s |
| Warm 17,106-token decode | 96.6 tokens/s | 91.9 tokens/s |
| Cached 17,106-token repeat, elapsed range | 1.41 to 2.38 s | 1.59 to 1.66 s |
| Peak physical footprint | 60.50 GiB | 39.07 GiB |

Times and rates are medians unless specified. The short prompt used 110
tokens with zero cached. The moderate prompt reused 34 tokens on its first
request and 17,101 on repeat. Each warm request generated 128 tokens. Both
profiles returned identical output for each workload and passed the fixture
checks.

On a 128 GiB M5 Max, the offloaded abliterated model completed a synthetic
1,014,927-token prompt in 789.7 seconds. Its footprint after a short turn
was 37.04 GiB and peaked at 81.69 GiB during the long request. The in-memory
profile hit its admission limit on one attempt. With more memory available it
started prefill, and the test watchdog stopped it when host reserve fell
below 12%.

On Apple Silicon, run `quip model download qwen4-standard` or
`quip model download qwen4-abliterated`. With no model argument, Quip picks the
abliterated variant. Each takes about 62 GB and goes into its own directory under
`~/.quip/models` by default. Set `directory` under `[model_storage]` in
`~/.quip/settings.toml` for a different default root. `--destination DIRECTORY`
saves an override for the selected model under `[model_storage.locations]`.

The terminal shows aggregate progress, transfer rate, and ETA. Ctrl-C keeps
verifiable partial downloads. Run the same model command again to resume in the
saved directory. Downloading stages the files for future activation.

### Import qwen-pi settings

`quip setup --import-qwen-pi --review-import` inventories legacy settings, chats,
and model directories. The review includes source digests and names of mapped
and unmapped preferences. It omits preference values and chat contents.

`quip setup --import-qwen-pi` prints the review and applies compatible
preferences with the normal setup transaction. Use `--source-runtime` and
`--source-config` to select another qwen-pi installation. A `--model` argument
overrides the source's model choice. Model destinations already saved in Quip
retain precedence. Setup can reuse legacy weights after verifying their digests.
If a source setting falls outside Quip's supported range, setup reports the
validation error before activation. The source installation stays available for
chat import.

### Hand over the qwen-pi service

On Apple Silicon, close Pi and other clients using the legacy oMLX server,
then run `quip setup --import-qwen-pi --cutover`. Setup verifies the launch
agent, checks that inference is idle, and disables the old agent before Quip
takes over port 8000. The old launch agent file, runtime, and weights stay in
place. Omit `--cutover` to install an independent Quip service while importing
settings or chats. Add `--review-import` to preview the import before setup.

Rerun `quip setup` after an interrupted activation. To restore the old service
after a successful handover, let Quip finish its active work and run
`quip migration rollback`. The command stops Quip, inhibits its service, and
restores the recorded qwen-pi launch state. Quip keeps its journal and settings,
including imported chats. Rerun `quip migration rollback` if restoration is
interrupted. Run `quip setup` to start Quip again on a separate port.

### Import qwen-pi chats

Run `quip migration inventory` to see which chats, settings files, and model
directories Quip found. The command reports source paths, digests, session
sizes, and compatibility findings. It reads the existing installation and can
run without a daemon or destination state directory. Use `--source-runtime`
and `--source-config` for a nondefault installation.

Add `--import-chat 'project/chat.jsonl=DIGEST'` to `quip setup --import-qwen-pi`
to import a reviewed chat. Repeat the flag to select multiple chats. Use the
path relative to `pi/sessions` in the source runtime and the SHA-256 from the
inventory. Add `--review-import` to check the selection before setup. For a
different digest of an already imported source, append the latest import
revision as `:REVISION` after the digest.

Setup activates Quip before importing the selected chats. It stops the daemon
while writing to the journal, then restarts it and reports session and branch
IDs. Rerun `quip setup` if this phase is interrupted. If the report lists a
failed chat, correct that selection before starting another batch. Open any
committed chats with `quip resume` after the daemon restarts.

For a standalone import, stop the destination daemon and select a path and
digest from the inventory.

```sh
quip daemon stop
quip migration import-session 'project/chat.jsonl' --sha256 DIGEST
quip migration bind-session SESSION_ID --expected-revision 0 --cwd /absolute/project/path
quip daemon start
quip resume SESSION_ID
```

The import prints the session ID, revision, branch ID, and compatibility
findings. Binding uses the environment of the shell that runs the command.
The environment remains in the destination's private snapshot store. Record
the current session metadata revision when rebinding an existing import. An
imported branch with compatibility findings is available for inspection.

Importing the same digest again returns the original receipt. To add a
different digest for an existing source identity, pass its latest import
revision as `--expected-revision`. New revisions add branches. Quip preserves
the current branch and its native edits. Use `quip migration branches
SOURCE_IDENTITY REVISION` while the daemon is stopped to find imported branch
IDs, then `quip session select-branch SESSION_ID BRANCH_ID` after starting it.
`quip migration export-pi SOURCE_IDENTITY REVISION` writes the original JSONL
bytes to standard output while the daemon is stopped.

The first import advances the destination journal to schema 2 and saves a
verified private schema 1 backup for an existing journal. Service rollback
restores the prior registration and keeps the journal, including committed
imports. Setup saves imported chats as idle history. Use a Quip executable
that supports the journal's current schema to open it after rollback.

To retry a read-only import after updating Quip, stop the daemon and run
`quip migration reconvert-session SESSION_ID`. Quip reads the saved JSONL
from its blob store, so the original file can be gone. A successful
reconversion writes a new import revision under the same session ID and
advances the journal to schema 9. Both revisions can export the original
bytes. If the chat has no environment yet, run `bind-session` as shown above
with the current session metadata revision before restarting the daemon.

### Chat history

Use `/tree` to browse both the active and inactive paths in a chat. Selecting a
user message opens its parent and restores the selected message to the draft.
Selecting an assistant message opens the history through that response. The
original branches remain available in the tree.

`/fork` opens a new chat with the history before a selected user message and
puts that message in the draft. `/clone` copies the complete active path into a
new chat. The copies reuse the original working directory and captured tool
environment. They have their own IDs and record the source under `copied_from`.

```sh
quip session tree CHAT_ID
quip session navigate CHAT_ID ENTRY_ID
quip session fork CHAT_ID USER_ENTRY_ID
quip session clone CHAT_ID
```

In the tree, use Ctrl-T for the no-tools view, Ctrl-U for user messages, and
Ctrl-L for labeled entries. Shift-L edits a label and Ctrl-X copies the selected
entry's text through the terminal clipboard.

### Persistent goals

Use `quip session list` to find the chat ID, then set an objective and any
acceptance criteria. Repeat `--criterion` to supply multiple criteria.

```sh
quip goal SESSION_ID create 'Fix the failing parser tests' --criterion 'cargo test -p parser passes'
quip goal SESSION_ID status
quip goal SESSION_ID pause
quip goal SESSION_ID resume
```

The daemon keeps working when the client detaches and resumes eligible goals
after restart. Use `quip goal SESSION_ID --help` for editing, queueing, and
cancelling. A running attempt must settle before replacing its goal.

Inside chat, enter `/goal <objective>` to start a goal or `/goal help` to list
the controls. Add acceptance criteria on separate lines beginning with `- `.
The footer shows the current goal status. `quip resume` can find a chat by its
goal objective.

The first successful goal creation advances the journal to schema 3 and saves
a verified backup of the previous schema. Use a schema 3 binary when rolling
back a daemon that has accepted a goal.

### Terminal controls

The terminal client displays the transcript, current model progress, run state,
and input editor. Live previews are temporary snapshots; saved messages replace
them when committed. Oversized saved text shows a bounded preview and its blob
reference. Full text remains stored for model replay and print output.

| Control | Behavior |
| --- | --- |
| Enter | Submit the draft or select a picker row |
| Shift-Enter or Ctrl-J | Insert a newline |
| Alt-Enter | Queue a follow-up during a turn |
| Ctrl-G | Edit the draft in your external editor |
| Ctrl-Z | Suspend the terminal client. Use `fg` to return to the same draft while the daemon continues working |
| Ctrl-X | Copy the last assistant reply on the active branch |
| Up / Down | Move through the draft or browse input history |
| Alt-Up | Restore queued messages to the editor |
| Tab | Complete a slash command |
| Ctrl-T / Ctrl-O | Toggle reasoning / tool display |
| Page Up / Page Down | Scroll the transcript |
| Esc | Interrupt an active turn or return from the picker to an attached chat |
| Ctrl-C | Clear the draft and show “Press Ctrl+C again to close” for 500 ms |
| Ctrl-C twice, Ctrl-D on an empty draft, or `/quit` | Detach the client while accepted work continues |

Ctrl-G uses `external_editor` from `~/.quip/settings.toml`, then `$VISUAL`,
`$EDITOR`, or `nano`. Include arguments when the editor needs to wait for the
file to close, as in `external_editor = "code --wait"`. Saving and exiting
returns the text to the draft for review before submission.

`/rename` opens a blank chat-name field. Enter saves the name and Esc cancels.
You can also supply the name inline with `/rename NAME`. Use `/copy` to copy
the last assistant reply on the active branch, including its full stored text.

`/hotkeys` and `/help` show the keyboard shortcuts in the transcript.
Available commands also include `/settings`, `/goal`, `/tree`,
`/fork`, `/clone`, `/new`,
`/resume [ID]`, `/pause`, `/run-resume`, `/session`, `/older`, `/latest`, and
`/quit`. `/run-resume` retries an unfinished turn after its blockers are resolved.
During an active turn, Enter submits a steering message after the current
response and tool group. Alt+Enter queues a follow-up for when the turn would
otherwise finish. Alt+Up moves pending input back to the editor, with steering
messages first, follow-ups next, and the original draft last. A persistent
chat keeps pending input across terminal closure and daemon restart.
An ephemeral chat keeps it in memory for the lifetime of the chat.
Use `/run-resume` to continue a paused or interrupted turn.

Use `/compact [INSTRUCTIONS]` in an idle chat to summarize older context
while keeping recent messages and the original transcript. Optional
instructions guide the summary. Press Esc during compaction to cancel.

Use `--tui-mode=regular` to keep the chat on the main terminal screen.
The resume picker opens on that screen
before entering the default fullscreen chat. `quip resume` opens the All view
when another project has a running or waiting chat. Use Tab to switch scopes.
Model switching and in-chat MCP server controls are in development.

### Print, piped input, and JSONL

Print mode waits for its requested turn and writes only its final assistant text
to stdout. Reasoning and tool commentary stay out of plain output. A stopped
turn can return its partial assistant text with a nonzero exit status.

```sh
"$QUIP_DEV_BIN" --print 'Explain this project'
"$QUIP_DEV_BIN" --print --session SESSION_ID 'Check the latest change'
"$QUIP_DEV_BIN" --json 'Explain this project'
printf 'A failing test log\n' | "$QUIP_DEV_BIN" 'Find the cause'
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
requesting cancellation.

Use `quip --ephemeral` for an interactive chat or `quip --ephemeral --print 'task'`
for one answer. The daemon keeps the transcript, attachments, environment, and tool
output in memory. Closing the terminal detaches it. While work runs, select the
entry marked ephemeral in `quip resume`. The entry disappears when the work
ends. An attached terminal can still read the answer and submit another turn.
Restarting the daemon discards these chats.

A persistent goal or a coordinated child needs a persistent chat. Native tools
in ephemeral chats retain their usual permissions. Files a tool writes in the
working directory survive the chat. Quip asks its managed oMLX backend to skip
storing these requests in its prefix cache. External inference endpoints and
MCP servers control their own storage.

After a daemon crash, use `quip run uncertain-effects` to list the run and
invocation IDs of tools with an unknown outcome. Check the external effect,
then run `quip run reconcile-effect RUN_ID TOOL_ID succeeded` or use `failed`.
Quip records the outcome without running the tool again.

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
continuation remains a later milestone.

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
an already loaded body. Configure discovery in the `[skills]` table using
`enabled`, `codex`, `claude`, `claude_plugins`, `additional_dirs`, and
`disabled_skills`. Changes apply at the next daemon start.

### Project instructions and prompt templates

Quip reads instructions when a turn starts or resumes. It puts the custom
system prompt after its built-in instructions, then adds files from the Pi
agent directory, the Quip config directory, and each ancestor of the chat's
working directory, ending with the working directory itself. The Pi agent
directory defaults to `~/.pi/agent`. The chat's captured `HOME` and
`PI_CODING_AGENT_DIR` determine that path.

Each directory contributes its first readable instruction file. Quip checks
`AGENTS.override.md`, `AGENTS.md`, `AGENTS.MD`, `CLAUDE.md`, and `CLAUDE.MD`
in that order.
In a linked worktree nested inside the main checkout, the worktree copy
supersedes the main checkout's file of the same name.

Save a template as `.quip/prompts/review.md` in the directory where you
launch the chat. This example defines a `/review` command.

```markdown
---
description: Review a file
argument-hint: '<file> [focus]'
---
Review $1 for ${2:-correctness}.
```

Enter `/review "src/main file.rs" performance` to send
`Review src/main file.rs for performance.` as the user message. Single or
double quotes group arguments containing spaces. `$@` or `$ARGUMENTS` inserts
all arguments, and `${@:2}` inserts the second argument onward. An argument
containing a literal `$1` keeps that spelling. Only the selected template
enters the conversation.

Quip looks for `*.md` directly under the working directory's `.quip/prompts`
and `.pi/prompts`, then under `prompts` in the Quip config and Pi agent
directories. The first matching name wins. Built-in commands keep their
names. For more templates, set `prompt_paths = ["~/more prompts", "review.md"]`
at the top level of `~/.quip/settings.toml`. These additional files and
directories are searched last. Relative paths start at the chat's working
directory.

Use `/reload` to refresh slash completion after adding or removing templates.
Ctrl+O shows the instruction and template paths in the startup header,
including diagnostics for unreadable, malformed, or duplicate resources.
Missing default directories are skipped. A submitted or queued template
keeps its expanded text if the file changes. Edits to project instructions
take effect on the next execution. Discovery reads text files and never runs
project code.

## Feature boundaries

Run these commands separately from a workspace build. Workspace feature
unification can enable the runtime server through the CLI and hide an unwanted
dependency in the client configuration.

```sh
cargo check -p quip-runtime --no-default-features --features client --all-targets --locked
cargo check -p quip-tools --no-default-features --features sdk --all-targets --locked
cargo build -p quip-hello-extension --locked
cargo build -p quip-tui --all-targets --locked
cargo tree -p quip-runtime --no-default-features --features client --edges normal --prefix none --format '{p} features=[{f}]' --locked
cargo tree -p quip-tools --no-default-features --features sdk --edges normal --prefix none --format '{p} features=[{f}]' --locked
cargo tree -p quip-tui --edges normal,build,dev --prefix none --format '{p} features=[{f}]' --locked
cargo tree -p quip-hello-extension --edges normal --prefix none --format '{p} features=[{f}]' --locked
```

Repeat the checks and isolated TUI build with `cargo +1.89.0` when changing
features or dependencies.
The runtime's normal client dependency tree must exclude `quip-store`,
`quip-agent`, and `quip-models`. The SDK must also exclude
`quip-runtime`, the MCP client, and native search/process libraries. CI verifies
these trees and checks that only the requested root feature is enabled. Keep the
dependency exclusions current as native tools and MCP gain dependencies; the SDK
must stay usable without either implementation. The example extension builds by
itself with only `quip-tools/sdk`, and its normal dependency tree must exclude
the runtime, Tokio, the MCP client, and native search/process libraries.

The TUI's normal, build, and development dependency trees must exclude
`quip-agent`, `quip-store`, `quip-models`, and `quip-tools`. Its
`quip-runtime` dependency must enable exactly the `client` feature. CI builds
the TUI separately and checks all three dependency kinds so test helpers cannot
silently pull execution back into the terminal client.

## CI and packaging

[Checks](../.github/workflows/checks.yml) runs on macOS 15 ARM64 and Ubuntu 24.04
x86_64 with Rust 1.100.0 and 1.89.0. It verifies the runner architecture, builds
and tests the workspace, checks the client and SDK configurations, builds the
example extension with only the SDK, and builds the TUI in isolation with its
normal/build/development dependency boundary enforced.
Formatting,
Clippy, and rustdoc use the development compiler. The small dependency and
package inspectors use the hosted runner's Python 3 standard library.

Every package, including the example under `examples/`, inherits `publish = false`. CI inspects resolved package metadata,
checks version requirements on local path dependencies, and lists each package's
files. It requires source targets, README, and the MIT license, and rejects files
outside the declared source/test and package-metadata paths. To inspect the same
inputs locally:

```sh
cargo metadata --locked --no-deps --format-version 1
cargo package --workspace --list --locked --allow-dirty
```

To build and install from the archives, run the package rehearsal with Python
3.11 or later in a clean checkout. The first command uses the checkout's pinned
compiler. The second runs the same build on the minimum supported compiler.

```sh
python3 scripts/rehearse-packages.py
RUSTUP_TOOLCHAIN=1.89.0 python3 scripts/rehearse-packages.py
```

Cargo reads the workspace lock and fetches any missing dependencies into its
usual cache. The script verifies their SHA-256 digests and copies them to a
temporary local registry. It then runs Cargo offline with a fresh build
directory and Cargo home. Cargo packages and builds each workspace member in
dependency order. The script checks each archive's lockfile against the staged
digests before adding the archive to the registry. Finally it installs
`quip-cli` from the registry, checks its version and verifies that `quip path`
reports the supplied state and config directories. The script removes the
temporary directory on exit.
Tests that read repository-level Pi fixtures run in the workspace CI.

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
