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

Tokenizer routes accept only text. When images are in context, Quip counts the
request with its image parts removed and adds an estimate for each image. Each
image is charged the Qwen4 vision tokens for the width and height in its stored
header, plus two delimiter tokens. Without a tokenizer, the same image estimate
is added to the text estimate. An external endpoint, saved or given with
`--endpoint`, may not downscale like the oMLX server. It is charged the largest
of the oMLX, unscaled processor, and llama.cpp counts: 11,752 tokens for a
4000 x 3000 photo instead of oMLX's 3,074. An unreadable header costs the
profile's largest image (16,386 tokens for an unmanaged endpoint). Unlike Pi,
which resizes images to at most 2000 x 2000 pixels before sending them, Quip
sends stored images unchanged and leaves resizing to the server.

Compaction charges each image to the message that carries it. Summarizing older
turns therefore frees their images, and only images in retained messages count
against the room left for a summary. A summary cannot carry an image, so when
the last message in context is user input with images, automatic compaction
keeps it. It shrinks the summary budget to make room, but not below the
summary's initial output limit (4,096 tokens on the Mac and 32K profiles). If
the message still does not fit, the run blocks with an explanation instead of
answering a summary of it. A request over a request size limit, such as 16
images or 32 MiB of images, summarizes everything before its newest message or
tool group, then retries once.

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
On Linux, systemd stops the user manager and the Quip daemon at logout unless
user lingering is on. `quip setup` and `quip doctor` check it with
`loginctl show-user`. When it is off, they print `loginctl enable-linger`;
Quip never enables it. The service starts the Quip daemon and connects to the
configured endpoint.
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
thinking blocks and expanding tool output, and how compact the transcript is.
Thinking is hidden by default, as in Claude Code; Pi shows it. Ctrl-T and
Ctrl-O toggle those views in the current client. Ctrl-T also saves its choice
as the thinking default, as Pi saves `hideThinkingBlock`: only that field
changes, the latest choice is saved last, and a failed save is silent. Without
a settings file, Ctrl-T creates none, since a new file would hold every
default; its choice holds for the current client. Ctrl-O is not saved, as in
Pi.

The **Transcript** row chooses a preset: `compact`, the default, turns every
collapse switch on and hides thinking, and `Pi 1.8` turns every switch off and
shows thinking, which draws the transcript exactly as Pi 1.8 does. Enter moves
between them; the row reads `custom` when the values match neither. Five
checkboxes set the switches one by one, each saved in `[appearance.collapse]`:

```toml
[appearance]
hide_thinking = true

[appearance.collapse]
reads = true    # read, grep, find, ls, web_search, web_fetch, load_skill, agent_list, agent_result
shell = true    # bash and shell, including commands that exit with a non-zero status
changes = true  # edit and write
other = true    # MCP, extension and any other tool
mail = true     # agent mail, one row per message instead of Pi's card
```

A switch that is on draws its kind's successful calls as one-line rows (see
[Terminal controls](#terminal-controls)); one that is off draws them in Pi's
box. Settings apply in the terminal as soon as the panel saves them. The table
is written only when a switch differs from its default.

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

The doctor's `context` check reports the context ceiling requested by the
saved backend settings, the effective ceiling, and why they differ. The
effective ceiling is the smallest of the model limit, the backend's launch
limit, and a capacity measurement for this host. Without a measurement, the
configured limit applies. Measurements are receipts in the private state
directory under `capacity/`, one per backend and model. Each records the
largest stable context, its date, and the profile it applies to: a digest
of the platform, memory, processor and GPU models, the backend release, the
model weights, the instance count and PLE offload. The daemon ignores a
receipt for a different host or profile, or one below the 16,384-token
minimum, and the doctor reports a notice. The daemon reads settings and
receipts when it starts. When the running daemon uses a different ceiling,
the doctor reports a notice with both values. Quip does not run capacity
measurements yet; until a probe writes a receipt, the configured limit is
unmeasured.

`quip start`, `quip stop`, and `quip restart` use the same service controls as
their `quip daemon` counterparts. Stop and restart refuse while work is active.
Use `--force` to record a pause and wait for owned work to wind down. Restart
preserves those paused runs for explicit resume. `quip daemon rollback` restores
the previous registration after stop, or removes it after a first install.
The settings file keeps schema 1 while new tables are added to it, and a build
refuses a file with a table it does not know. Before rolling back to a build
without native extensions, remove every `[extensions.NAME]` table, even a
disabled one, or that build's daemon will not start. Builds from this one on
name the unknown table in the error. Likewise, before rolling back to a build
without compact transcript rows, remove `[appearance.collapse]`; that build
also shows thinking by default again.

`quip engine stop` stops the managed inference backend while the daemon stays
running. The stop inhibits automatic loading across daemon restarts.
`quip engine start` clears the inhibitor and starts the backend. Engine stop
and restart refuse while inference requests are active or queued, or while a
model is loading. Pass `--force` to interrupt Quip's inference for the operation.

`quip engine status` reports the inference backend, automatic loading status,
and available activity. For managed llama.cpp, `loaded_models` counts a model
with weights in memory and `sleeping_models` counts a resident model process
without weights. Both are zero when the model process has exited, as it does
after an idle unload. External endpoints support inspection through this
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

Builds from before native extensions refuse a settings file with an
`[extensions]` table; remove it before rolling back to one.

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
When no turn is active, Escape cancels a running command. Opening another
chat, deleting the chat, or closing the terminal cancels it too, and `/delete`
refuses while one runs. The extension receives `cancel` and has up to 2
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

Importing the same digest again returns its latest recorded conversion. To add a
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

### Export and import chats

```sh
quip session export CHAT_ID                       # quip-session-CHAT_ID.html here
quip session export CHAT_ID chat.jsonl            # every branch, re-importable
quip session export CHAT_ID backup --format jsonl
quip session import chat.jsonl --cwd /absolute/project/path
quip --export path/to/session.jsonl [page.html]   # no daemon needed
```

Inside a chat, `/export [path]` and `/import <path>` do the same. As in Pi, a
destination ending in `.jsonl` writes JSONL and any other name writes HTML.
Without a path, `/export` writes `quip-session-CHAT_ID.html` in the terminal's
working directory. Quote a path that contains spaces. `/export`, `/import` and
`quip --export` expand `~`, `~/...` and a `file://` URL as Pi does. A JSONL
export creates missing directories; an HTML export does not. The CLI's
`--format` overrides the extension. Ephemeral chats are not saved, so they
cannot be exported, and `/import` is unavailable in them. Exported files are
written atomically with mode 0600.

`/import` follows Pi 1.8.0's prompts. It first asks "Replace current session
with PATH?"; No, Escape or Ctrl+C prints `Import cancelled`. Failures are
Pi's red `Error:` lines in the transcript, and the command leaves the editor:
a missing file reports `Error: Failed to import session: File not found: PATH`
with the resolved path. If the file records a directory that does not exist on this machine,
Quip asks "Session cwd does not exist: DIR" and offers Pi's "Fork into CWD (new
session ID, original kept)" or Cancel. Pi also offers "Continue", which keeps
the original session ID. Quip has no equivalent, because every import creates
a new chat. The daemon holds the verified file while the prompt is open, for
up to an hour, and discards it on Cancel. `quip session import` does not
prompt.

The HTML page is one file with no scripts or remote resources. Like Pi's
export, it has a sidebar tree of every entry, drawn with Pi's connectors and
indentation, with the active path marked, labels, and Pi's Default, No-tools,
User, Labeled and All filters. Selecting an entry jumps to it. The transcript
shows the active branch first, then every other branch as runs that each name
the entry they continue from, so nothing in the chat is left out. Text is
rendered as Markdown with headings, lists, tables, code blocks, links and
images shown as their alt text. Raw HTML in Markdown is escaped, and links
keep only the schemes Pi allows: http, https, mailto, tel, ftp and relative
links. The first system prompt on a branch appears with its available tools
and their parameters; later system entries show the sections and tools they
change. Tool calls are collapsible and show their results. A result pairs with
the latest earlier call that has the same ID and no result yet. A checkbox
hides thinking, and images up to 8 MiB are embedded as data URIs. The header
gives the chat's dates, directory, models, message and token counts, and how
many entries are on the active branch. Quip escapes all recorded text, and the
page's content security policy allows only inline styles and data images.
Text attachments larger than 4 MiB show only their preview. `quip --export`
reads a Quip JSONL export or a Pi v3 session file and writes
`quip-session-FILE.html` by default. The page names the session ID recorded in
the file, and the update time when the file records one. The command prints
`Exported to: PATH` with the path as given, or `Error: MESSAGE` and exits with
status 1, like Pi.

The JSONL export is version 1 of Quip's native envelope. One record per line:

- `quip_session`: format version, producer, export time, the source chat's ID,
  name, directory, timestamps and active branch, and the count of each record
  type.
- `branch`: every branch with its head.
- `node`: every entry in its original order, with its branch, parent, time and
  payload. Labels, context edits and compaction checkpoints are entries too.
- `pi_revision`, `pi_entry`, `pi_branch`: reviewed Pi import provenance for an
  imported chat, including its read-only state and the original Pi JSONL bytes.
- `blob` followed by `blob_chunk` records: each referenced attachment, in
  base64 chunks, checked against its SHA-256.
- `end`: the SHA-256 of every preceding byte.

The export leaves out runs, tool invocations, the full output of `!` commands,
goals, agents, mail cursors, queued input, model preferences and the captured
environment. It never includes environment variable values, credentials or auth
files. Messages and tool results are exported as recorded, so a secret that
was typed into the chat or printed by a tool is in the file.

Importing never runs anything. Each import creates a new chat with new chat,
branch and entry IDs. Quip derives each new ID from the new chat ID and the
original ID, so parents, labels, context edits, compaction boundaries, branch
summaries and Pi mappings stay consistent. The chat uses the `--cwd`
directory, or else the recorded directory if it exists on this machine, or
else the current directory. It binds a new environment snapshot captured from
the importing client. The chat opens as idle history. It runs only after you
send a new message, and branches that were read-only before export stay
read-only.

The daemon first inspects the whole file without writing anything. It checks
the structure, order, counts, every reference between records, attachment
digests and the trailing checksum. A file that fails inspection never reaches
the journal. The import then repeats every check while it writes, inside one
transaction, and refuses bytes that differ from the inspected file. A damaged,
truncated or edited file therefore creates no chat. Quip records the SHA-256
of each imported file. Importing the same bytes again returns the first chat
without rebinding it. Change the file and you get a separate chat. If that
first chat was deleted, the import returns it still deleted: `quip session
import` reports `"archived": true`, and `/import` shows the restore command.
A deleted chat can still be exported.

The checksum detects accidental damage, such as a truncated download or a
corrupted copy. It is not a signature: anyone who edits a file can recompute
it. Quip validates the content as untrusted input, but it cannot tell whether
the recorded history is what really happened. Quip drops the system prompt
records of an imported Quip or Pi file and the system state saved with its
compactions, keeping only a marker in the tree, so an imported chat runs under
this machine's system prompt and tools. `quip migration` keeps them, because
it reads your own Pi sessions. The rest of its history, including tool results, becomes
model context once you continue the chat. Import only files you would trust
as your own history.

`/import` and `quip session import` also accept a Pi v3 session file up to
64 MiB. Quip converts it with the reviewed Pi importer, keeps the original
bytes, and records the source as `pi-file:SHA256`. As with Quip exports, the
same bytes return the same chat and a changed file creates another. Use
[`quip migration`](#import-qwen-pi-chats) to follow one Pi session across
revisions as branches of one chat. Such a chat exports with every revision
and imports again as one chat. Other Pi session versions are rejected.
Quip does not convert native chats to Pi's format, and Pi cannot read Quip's
envelope.

A native export can be up to 512 MiB, 1,000,000 entries, 1,000,000 branches
and 100,000 attachments. Each line can be up to 1 MiB plus 64 KiB of envelope.
Readers and writers handle one record at a time. They keep attachment digests
and the IDs of entries and branches in memory, about 40 bytes per entry, so
references can be checked. The HTML renderer keeps about 21 bytes per entry
for the tree. A Pi file is read whole, which is why its limit is smaller. Files move
between client and daemon in 1 MiB chunks. The daemon stages them in a private
`transfers` directory under its state directory. It deletes each staged file
when the transfer ends and removes leftovers when it starts. The first native
import of a file that passes inspection advances the journal to schema 10,
which adds the import ledger. The schema change commits on its own, after the
usual pre-migration backup of the journal, so an import that fails later does
not repeat the backup. Exporting does not change the schema.

Two unfinished drafts preceded this design. One staged transfers through the
daemon, and the other defined a streaming archive codec. Quip uses a single
envelope with a trailing digest, staged on the daemon and checked by the store
in one transaction. A Pi chat stays in Pi's own format inside that envelope.

Current limits:

- A native import runs on the journal worker, so other chats wait while a large
  file is checked and written.
- Attachments from a rejected import can remain in the content-addressed blob
  store without a reference.
- Clients and daemons from before chat deletion, transfers and extensions use
  local protocol 2; this build uses protocol 3. An older daemon answers most
  requests from this client with a protocol mismatch and closes the connection
  on the new ones, which the client reports with a hint. Run `quip restart`
  after updating.
- A Pi file is committed before its environment is bound. If binding fails,
  the chat stays unbound; run `quip migration bind-session` while the daemon is
  stopped.
- The HTML page has no syntax highlighting and no search, which need
  scripts. Its tree filters hide entries but keep the full tree's indentation,
  and its sidebar opens with a toggle on narrow screens.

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
them when committed. Each generation starts from an empty preview, so only a
generating preview holds text the transcript lacks. In every other phase,
whether a tool runs, the executor waits for the model, counts tokens or
compacts after a call, or the run has completed, paused or blocked, the saved
message holds the preview's text, thinking and calls, and the preview draws
none of them; it draws only its latest call, and only when the transcript
window lacks that call. Calls are matched by their durable ID, which the
preview carries once the generation ends. Oversized saved text shows a
bounded preview and its blob reference. Full text remains stored for model
replay and print output.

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
| Ctrl-T / Ctrl-O | Toggle reasoning / tool display. Ctrl-O opens every row into Pi's expanded boxes, a group under its row, while reads and fetched pages stay at Pi's collapsed header as long as the `reads` switch is on, and clears what clicks opened. Ctrl-T's choice is saved as the default |
| Page Up / Page Down | Scroll the transcript. Fullscreen pages keep four rows of overlap. While the completion menu is open, they move its selection instead |
| Ctrl-Home / Ctrl-End | Fullscreen only: scroll to the top or bottom of the transcript |
| Ctrl-Up / Ctrl-Down | Fullscreen only: move the previous or next prompt to the top. Ctrl-Shift-Up and Ctrl-Shift-Down do the same except on WSL |
| Ctrl-Shift-F | Fullscreen only: search the transcript. On WSL, use Ctrl-F |
| Click | Fullscreen only: show one more level of one item. A row of several calls opens into Pi's collapsed boxes under it, and a click on the row closes them again. A row of one call becomes its collapsed box, then its expanded box, then its row again; an edit's row and its diff box toggle. A settled tool box, thinking block, or skill, compaction or branch-summary card toggles as Pi's click does. A click is a left press and release on one cell without a drag; a box or card is clickable inside its padding. Ctrl-O resets the rows, boxes and cards, and Ctrl-T the thinking blocks |
| Alt-O | Inspect items, the keyboard's click, in either mode. The newest item on screen takes the selection background; Up and Down move to the previous or next item, and Enter or Space shows one more level of it, as a click does. Esc or Alt-O leaves without interrupting a turn, and any other key or a paste leaves and is then handled as usual. In regular mode it reaches only the items the next frame can redraw. On macOS, the key is Option-O |
| Esc | Interrupt an active turn or return from the picker to an attached chat |
| Ctrl-C | Clear the draft and show “Press Ctrl+C again to close” for 500 ms |
| Ctrl-C twice, Ctrl-D on an empty draft, or `/quit` | Detach the client while accepted work continues |

Ctrl-G uses `external_editor` from `~/.quip/settings.toml`, then `$VISUAL`,
`$EDITOR`, or `nano`. Include arguments when the editor needs to wait for the
file to close, as in `external_editor = "code --wait"`. Saving and exiting
returns the text to the draft for review before submission.

Transcript search follows Pi 1.8. Its panel opens at the top right of the
fullscreen chat and shows the selected match number and the match count. Enter
or Ctrl-G selects the next match and Shift-Enter or Ctrl-Shift-G the previous
one. Both wrap around, and you can also click the arrows at the bottom of the
panel. Matching is literal and ignores case. Whitespace in the query matches
any run of spaces or a line wrap, so a phrase can span rows. A match that is
off screen scrolls to one third of the way down. Selecting a match also stops
the view from following new output, even when the match is already on screen.
The draft stays unchanged. Esc or Ctrl-Shift-F closes the search and keeps the
current scroll position. As in Pi, the search field ignores Ctrl-C, so close
the search before pressing Ctrl-C to clear the draft or Ctrl-C twice to detach. Search also closes when the client suspends or opens
the external editor.

While you are scrolled up in fullscreen, or after search selects a match, new
output and committed messages do not move the view. The scrollbar and a
**Jump to latest message** button on the last transcript row stay visible
until the view follows output again. Click the button, press Ctrl-End, or
scroll down to the end to return to the newest output. Prompt jumps stop at
each user prompt and at each reply without tool calls, including one that is
still streaming.

By default the transcript draws each successful tool call on one row, as
Claude Code does, instead of in Pi's box. Consecutive reads, searches,
listings, web calls, shell commands and other calls share an activity row,
across assistant messages, that counts them by verb in the order they were
first made, with the counts in bold: `Read 3 files, searched 2 patterns, ran 2
commands`. Repeated reads of one path count once. A row of one call names what
it acts on: `Read src/lib.rs:10-40`, `Searched /fn main/ in src (12
matches)`, `Ran cargo test (240 lines, 3.1s)`; times under a second are left
out. An edit or write has a row of its own, `Edited src/calc.py (+6 -4)` or
`Created tests/test_edge.py (32 lines)`, and consecutive edits of one file
share one, `(+9 -5, 2 edits)`. A shell command that exits with a non-zero
status folds too, marked `· exit 1`, or `· 2 failed` on a shared row, in the
error color, with one `⎿` line per failed command giving its last line of
output. A command that printed nothing, or more than 16 KiB, whose history
keeps only the head of the output, gets its exit there instead. The `⎿` line
outlasts the mark when the terminal is too narrow for it. Rows have no blank rows between them and one blank row around them.
Hidden thinking before visible text still shows `Thinking...`; thinking in a
message that has only folded calls draws nothing. A run of rows ends at text,
visible thinking, a box, a change row, an agent or mail row, or a notice.

The counts come from the calls' display facts (see [Tool display
facts](#tool-display-facts)); without them, from an older daemon or an
invocation recorded before them, a row names its target and leaves the counts
out. A row never wraps. When it is too wide, the target is cut with `…` first,
then the time and the line count are dropped, then the verb phrase is cut, and
the diff counts and failure marks go last. These stay in Pi's boxes whatever
the switches say: failed calls other than a shell command's exit, including
refusals and cancellations, and a command whose exit is not known. A failed
call's box, as Pi draws a failure with its tool's own renderer, shows the cap
of that tool while collapsed: a command's last five lines, grep's first
fifteen, find's and ls's first twenty, read's first ten, an edit's or a
write's whole error, and the first ten of a tool without a renderer. A call
whose outcome is unknown is an error box followed by a dim line. In an
ephemeral chat whose call is still unknown, that line names the command that
settles it, `quip run
reconcile-effect RUN_ID TOOL_ID succeeded|failed`, which reads only the
ephemeral chats' effects. A saved chat's call has no such command yet, and a
call recorded as settled whose result still reports an unknown effect has
nothing left to settle, so for those the line says to check the effect before
you continue. With every switch off, as in the `Pi 1.8` preset, the call is
Pi's box as Pi draws it, with no line.

While a run is live, a call that has not settled is a live row at the end of
the transcript: Quip's spinner, the call's verb in the present tense with its
target, and, for the call the run is executing, from the first second, how
long it has run by the terminal's clock since the terminal first saw it start:
`⠋ Reading src/lib.rs`, `⠋ Searching /TODO/ in src`, `⠋ Writing NOTES.md…`, `⠋
Editing src/calc.py…`, `⠋ Running cargo test · 12s`, `⠋ Starting Reviewer…`,
`⠋ Waiting for Tester`. Quip runs a message's
calls in order, so the calls after it wait, and they, like a call the model is
still streaming, show no time. A write's or edit's text is not shown, hence
the `…`. The row is cut as other rows are. With the kind's switch off, or while
Ctrl-O is on, the call is Pi's pending box instead, with
Pi's write preview. The rows before the first such call are drawn once; the
calls after it are drawn on every frame, before the notices that follow them,
so the spinner and the time move without drawing the transcript again. A call
the model is still streaming is drawn the same way under the streaming reply.
A pending call ends a run of rows, so a message's hidden thinking shows
`Thinking...` while its call runs; when the call settles, it joins the row
above it and the thinking is absorbed. A click on a live row shows the call's
pending box, and a click on that box returns the row. In regular mode, a live
row that rows after it have pushed into scrollback keeps the spinner frame and
time it was last drawn with, since a change there would take a full reprint on
every frame; the live rows still on the screen keep moving.

Ctrl-O shows everything a row folds, as Claude Code's show-all view does, but
in place, as Pi's Ctrl-O does. A row of one call becomes the call's box at
Pi's expanded level. A row of several calls stays as a header, and each call's
box follows it, with the `Thinking...` rows the row absorbed between them, as
Pi draws each message. A read or a fetched page stays at Pi's collapsed level,
its `read <path>` header without the file or the page's first ten lines, while
the `reads` switch is on, so Ctrl-O never prints a whole file; with `reads`
off it shows the file, as Pi does. An edit's box shows its diff. A second
Ctrl-O folds every row again, and each Ctrl-O clears what clicks opened, as
Pi's does. With every switch off, as in the `Pi 1.8` preset, there are no
rows but agent rows, and Ctrl-O is Pi's.

A click shows one more level of one item, as a click on a folded row does in
Claude Code, and then Pi's click takes over. A row of several calls opens into
each call's box at Pi's collapsed level: a command's last five lines, a
search's first fifteen, a read's header without the file, and for a tool
without a Pi renderer of its own, such as `web_fetch` or an MCP tool, Pi's
fallback of its first ten lines. A click on one of those boxes toggles it as
Pi's click does, so a second click on a read shows the file. A click on the
row closes the group. A row of one call becomes its box at Pi's collapsed
level, a second click shows Pi's expanded level, and a third returns the row.
An edit's diff is the same at both levels, so its row and its diff box simply
toggle. Under Ctrl-O a click on an open group's row closes it, and a click on
a single call's expanded box returns its row.

Alt-O does what a click does from the keyboard, and in regular mode, which has
no mouse, it is the only way to open one item. It focuses the newest item on
screen, which while the view follows output is the newest item in the chat: an
activity, change, agent or mail row, a tool box, a thinking block, a mail
card, or a skill, compaction or branch-summary card. The focused item takes
the selection background over all its rows, a box's padding included, and the
editor's cursor hides while it has focus. A terminal that reports no colors
shows it in reverse video. Up and Down move to the previous or next item, and
in fullscreen the view scrolls to keep the focused one shown, its last row
above the jump button. Alt-O itself scrolls only when no row of the item is
shown, so a view that follows output, showing only the tail of a tall item,
stays put and keeps following. Enter or Space shows one more level of it, as a
click does, and focus follows a row into the box it becomes and back to the
row. Esc or a second Alt-O leaves and interrupts nothing, so a running turn
goes on until the next Esc. Any other key, or a paste, leaves and is then
handled as usual: typed or pasted text reaches the editor, so the next Enter
sends it, and Ctrl-O toggles every row. Opening a dialog, a selector or
search, or switching chats also ends focus. Leaving keeps the view where focus
scrolled it.

In regular mode, the rows above the ones the next frame can redraw are in
scrollback, where any change takes a full reprint. So there Alt-O starts on,
and Up and Down move among, only the items whose rows are all below that line;
with none, Alt-O says `No items to inspect on screen.` An item that output
pushes above that line keeps focus. Toggling it reprints the chat once, after
fetching the diffs it shows, as Ctrl-O does. Leaving it or moving off it
reprints nothing: its rows still on the screen lose the highlight, and those
in scrollback keep it, as a live row there keeps its spinner frame, until a
full reprint for another reason, such as Ctrl-O, draws them again.

Agent tools have rows of their own, as Claude Code's background agents do.
Pi has no agent tools, so no switch governs these rows, and the `Pi 1.8`
preset draws them too. Each is drawn from the call, its result and the names
of the chat's parent and children alone, never from an agent's current state,
so it never changes once drawn and reads the same after a restart. A spawn is
a launch block, `⏺ Reviewer(<the objective's first line>)` over `⎿  Started
in the background · /agents to manage`, with the child's model between the two
when it is not the model that made the call. Spawns of one message share a
launch tree, `⏺ 2 agents started (/agents to manage)`, with each child's name
and objective on a branch, and after the objective the child's model when it
is not the spawner's; the objective is cut to eight columns before that model
is dropped. While a later spawn of the message is still
starting, the spawns before it that have started wait below the drawn rows
with the running calls, each as its launch block, so the tree is drawn once,
complete. Spawns of separate messages are separate blocks even with nothing
visible between them: the first is drawn before the next message exists, and
a tree would redraw it. Every other agent tool is
one row: `⏺ Sent Tester an update: <first line>`, `⏺ Asked Reviewer: …`, `⏺
Answered Tester: …`, `⏺ Redirected Tester: …`, `⏺ Reported the result to
main: …`, `⏺ Wait for Tester`, `⏺ Wait for an answer (question 7f3a91c2)`, `⏺
Paused Tester`, and `⏺ Reopened Tester: <objective>` or `⏺ Resumed Tester`.
`agent_list` and `agent_result` fold into activity rows with the `reads`
switch, as `Checked agents` and `Read Tester's result`; a row of several calls
names the agent of its one result, `checked agents, read Tester's result`, and
counts several, `read 2 agent results`. A plan from
`propose_plan` is one row that names its outcome: `⏺ Plan approved 14:03: 3
steps · 2 sub-agents on other models (plan 7f3a91c2)`, `⏺ Plan not approved:
keep planning`, `⏺ Plan declined`, or `⏺ Plan not shown: <reason>`; a result
it does not recognise is quoted, `⏺ Plan: <its first line>`, rather than read
as an answer. A refused
or failed agent call stays Pi's error box. A row too wide for the terminal
cuts the objective or message with `…`, then drops the model, then `/agents to
manage`. Ctrl-O or a click opens an agent row into Pi's box, which says in
words, never in JSON, what the call asked for and what its result recorded:
a spawn's objective, workspace, model and permissions; a message's body and
`Sent to Tester · mail 1ae917e2`; a result's summary, changed paths, checks
and unresolved items; a plan's steps and the sub-agents it grants. A result
keeps at most 8 KiB of what it recorded in the window: a list keeps its first
32 children, each objective cut to 200 bytes, and a result its checks,
unresolved items and changed paths before the start of its summary, and the
box counts what was left out, such as `… 8 more agents`. A result that does
not read as one, such as a result over 16 KiB that the executor saved as a
blob, shows its stored text with Pi's ten-line fallback cap instead.

Rows name agents as the chats do: the root chat is `main`, and a child goes by
its spawn's `name`. Before it paints a history window, the terminal asks the
daemon for the names a spawn in the window does not give, the parent's with
`GetSession` and a child's with `ListAgents` and `GetSession`, and remembers
them for the chat. An agent it cannot name, because the daemon was busy or the
agent is neither the parent nor a child, shows `agent ` and the last eight
characters of its ID.

With the `mail` switch on, delivered agent mail is one row per message: `⏺
Tester: <first line>` for an update, `⏺ Tester reported its result: …` and `⏺
Reviewer answered: …`. A question shows its body under its row, up to ten
lines and Pi's hint. A parent's redirect, `⏺ main redirected you:`, and your
own message to a child, `⏺ You, from main:`, show their whole body, from its
first line that is not blank. With
`mail` off, as in the `Pi 1.8` preset, each message is Pi's custom card titled
`Agent activity`, over its origin (`Agent`, `User`, or `Legacy` for mail
older than coordinated agents), kind, sender and short ID, and the Markdown
body. Ctrl-O or a click opens a mail row into that card.

The rows are drawn from pieces. A grouping pass, which reads no Markdown and
wraps nothing, turns the window's entries into pieces: an entry's text, a
call's box, an activity row, a change row, an agent row, a message's row or
card, or the notices after an entry. It
runs whenever the window, a switch, a fact, a diff or a click changes. Each
piece keeps the rows it was drawn with and everything they depend on besides
the width and theme, so only pieces that changed are drawn again: appending a
node draws the pieces it adds, a fact draws only the row that shows it, and a
new or changed agent name draws only the rows and boxes that name that agent.
Pieces are taken from the newest back until they hold more rows than the
transcript keeps, so older pieces whose rows would be dropped are neither
drawn nor kept, and the edits whose patches the terminal fetches are read from
the pieces last drawn while nothing has changed.

An edit in Pi's box, which is where an edit is with the `changes` switch off or
while Ctrl-O is on, shows its diff as Pi 1.8 does, whether tool output is
expanded or not: removed lines as `-12 text`, added lines as `+12 text`, four
lines of context as ` 13 text`, and `...` where lines are skipped. When one
line is replaced by one line, the words that changed are shown in inverse
video, chosen as jsdiff's `diffWords` chooses them. The diff comes from the
patch the edit recorded, which the terminal fetches with `GetToolPatch` once
the call's display facts say it has one. An edit on a change row needs only its
counts, so its patch is not fetched until its box is shown. Until the patch
arrives, the box shows `Loading diff…`. A daemon too old to send patches shows
`Diff unavailable from this daemon; quip restart to update`. A patch the daemon
could not read, or one still failing after five tries against a busy or
unreachable daemon, shows `Diff unavailable: the daemon could not send it`
until the terminal reconnects. A patch the edit displayed only in part ends
with `... (diff truncated; the full patch is saved as blob <sha12>)`. The patch
arrives with the edit's display facts, which give the file's length after the
edit, so line numbers are padded to the longer file's line breaks plus one and
a final `...` is shown only when lines follow the last change, as in Pi. An
edit recorded before those facts, or one sent by an older daemon, pads to the
last line a hunk covers and shows a final `...` after four lines of context.
Two differences from Pi remain open. `similar`, which produces Quip's patch,
and jsdiff, which produces Pi's, can choose different hunks around repeated
lines. Once a pending edit's arguments are final, Pi draws its diff before the
tool runs, computed from the file in its own process. Quip's terminal does not
read the project's files, and the daemon has no request for such a preview yet,
so a pending edit's box, such as that of an edit waiting behind a running
command, shows only its title until the call settles, as Pi's does while the
arguments stream. This difference is not one of the deviations the design
permits: closing it needs a daemon request that the design does not define yet.
The local `pending` PTY scenario compares that state with Pi and reports it as
a known gap. A pending write's box shows Pi's preview of its content: the first
ten lines, without empty lines at the end, then `... (N more lines, M total,
ctrl+o to expand)`. Pi highlights a write's lines when the path names a
language; Quip draws them in the tool output color, as Pi does for other paths.
Every shortened box ends with Pi's hint: the count muted, then `ctrl+o` dim and
` to expand)` muted.

Patches are fetched by a task of their own, on separate connections, so the
250 ms refresh never waits for them. At most two are fetched at a time: edits
on screen first, then the rest of the history window, newest first. Converted
diffs are cached by tool ID, up to 8 MiB. The cache drops the diffs of edits
that left the window first, then the window's oldest, and never one on screen.
A diff dropped from the cache is fetched again only when its edit is on
screen, and once the window's diffs do not all fit, the rest of the window is
no longer fetched ahead.

In regular mode, a box that appears above the screen changes rows in
scrollback, which takes a full render, and so would each diff arriving after
it. So there Ctrl-O, an appearance saved in `/settings` such as the `Pi 1.8`
preset, and Alt-O's Enter or Space first fetch the diffs of the edits whose
boxes they show, newest first and before any other, and change the transcript
once they are in, or after two seconds at most. A second Ctrl-O while the
first waits cancels it. Diffs that miss the two seconds show `Loading diff…`
and appear together once all of them still being fetched are in, so they take
at most one more full render. Diffs the terminal stopped fetching, those of edits that left the
history window or that are off screen once the window's diffs no longer fit
the cache, are not waited for. Fullscreen has no scrollback to reprint and
changes at once.

`/rename` opens a blank chat-name field. Enter saves the name and Esc cancels.
You can also supply the name inline with `/rename NAME`. Use `/copy` to copy
the last assistant reply on the active branch, including its full stored text.

`/delete` opens a confirmation that names the current chat and its ID. The
default is No: only `y` or `Y` deletes. Enter, `n`, Esc, a single Ctrl-C, a
paste, and any other key cancel. Ctrl-C twice still detaches. In the resume
picker, Ctrl-D (or Ctrl-Backspace with an empty search) asks the same question
for the selected row in the header, with the keys on the row below so a long
name cannot hide them. The picker refuses the attached chat, delegated agent
rows, and rows that are still working. As in Pi, a refusal shows in red in
the header for three seconds and a result for two. A picker delete removes the
row and keeps the search text, scope, and nearest selection. After `/delete`, Quip
returns to the picker and shows `Deleted chat NAME.` An unnamed chat goes by
its first prompt, as its picker row does. If another client deletes
the attached chat, Quip returns to the picker too and closes any search,
settings, or import question that was open over it.

Deleting a durable chat is archival and reversible; Quip never purges one. An
ephemeral chat is the exception: it exists only in the daemon's memory, so
deleting it discards it and nothing can restore it. Its dialog says so instead
of showing a restore command. The daemon archives the root chat together with
its delegated agent chats. It refuses while any of them is running or waiting
for inference, runs a `!` shell command, or compacts or summarizes a branch.
Paused, blocked, and interrupted runs are cancelled in the same transaction:
the run epoch advances and started tools become `outcome_unknown`, so they are
never replayed. Unfinished agents and goals are cancelled and journaled. An
archived chat leaves the picker and `quip session list`, rejects new commands,
and cannot be attached until it is restored. It also starts no extension
processes; one that was already open exits after its idle timeout. Restoring
brings back the chats but not the cancelled work.

```sh
quip session list --archived      # Deleted root chats, most recent first
quip session archive CHAT_ID      # Same as /delete; add --json for the receipt
quip session unarchive CHAT_ID    # Restore the chat and its agent chats
```

The first deletion advances the journal to schema 11 and saves a verified
backup of the previous schema. A build from before chat deletion refuses that
journal by its schema version. Use a schema 11 binary when rolling back a daemon
that has deleted a chat, or restore the backup.

Pi's hosted-service commands explain their local replacements instead of
reporting that they are unavailable. `/share` says that Quip does not host
shared chats and points to `/export` for an HTML page or a JSONL file another
Quip can import. `/bug` asks for `quip doctor` output in a GitHub
issue. `/login` and `/logout` describe endpoint credentials in
`[execution.auth]`, since Quip has no provider login. `/changelog` shows the
installed version and source revision with a link to the commit history.
`/pi-settings` opens the same appearance settings as `/appearance`.

`/hotkeys` and `/help` show the keyboard shortcuts in the transcript. Pi's
Other table gains one row, Alt-O's, since it works in both modes. In
fullscreen mode a Fullscreen table follows Pi's tables. It is a Quip
addition, since Pi has no fullscreen mode, and regular mode leaves it out
because its keys work only in fullscreen.
Available commands also include `/settings`, `/model`, `/effort`, `/goal`, `/tree`,
`/fork`, `/clone`, `/new`, `/delete`,
`/resume [ID]`, `/pause`, `/run-resume`, `/session`, `/older`, `/latest`, and
`/quit`. `/run-resume` retries an unfinished turn after its blockers are resolved.
During an active turn, Enter submits a steering message after the current
response and tool group. Alt+Enter queues a follow-up for when the turn would
otherwise finish. Alt+Up moves pending input back to the editor, with steering
messages first, follow-ups next, and the original draft last. A persistent
chat keeps pending input across terminal closure and daemon restart.
An ephemeral chat keeps it in memory for the lifetime of the chat.
Use `/run-resume` to continue a paused or interrupted turn.

`/model` opens one panel for the chat's model, reasoning effort and context
ceiling. Type to search the model list. When the chat has a saved model scope,
Tab switches between scoped and all models. Down past the last model, or Tab
without a scope, reaches the **Effort** row and then the **Context** slider.
The effort row lists the levels of the highlighted model. Left and Right
change the focused row, and Home on the slider selects max. Enter saves the
rows you changed together as one change. An effort row you did not change
saves no level, so after a model switch the daemon picks the level as it does
for Ctrl+P. Esc closes the panel without saving. If another client saves
first, the panel stays open with the refreshed values. Rows you did not
change, including the model, follow the other client's save, and Enter
applies only your changes. `/model ID` switches directly when the ID matches
one model. `/effort` opens the same panel on the effort row, and
`/effort LEVEL` sets the level directly. `/thinking` keeps Pi's thinking
selector. Ctrl+P and Shift+Tab still cycle models and levels.

Each chat uses the daemon's effective context ceiling unless you choose a
smaller one. The slider offers powers of two up to the ceiling, labeled in the
footer's token format (66k for 65,536). It starts at 16,384 tokens or at the
smallest size whose compaction trigger holds the base and custom prompts, the
native and coordinated-agent tool schemas, and the output reserve. Project
instructions, skills, browser and MCP tools add to that cost per chat. When a
chosen ceiling cannot hold them, the turn stops before calling the model, and
`/compact` fails before summarizing. Both name the smallest ceiling that fits.
Choose it in `/model`, then use `/run-resume`. The last position, max, follows
the daemon ceiling when it changes. A smaller ceiling starts automatic
compaction sooner in that chat and also bounds `/compact`. If the daemon's
ceiling later falls below a saved choice, the chat uses the ceiling until it
rises again. The footer shows the chat's ceiling. `/session` adds the
effective daemon ceiling and why it has that value. The panel says what would
raise the daemon ceiling: a larger `context_tokens` in the backend settings, a
new capacity measurement, or nothing when it is the model's own limit. The
daemon applies either change when it restarts.

Use `/compact [INSTRUCTIONS]` in an idle chat to summarize older context
while keeping recent messages and the original transcript. Optional
instructions guide the summary. Press Esc during compaction to cancel.

Use `--tui-mode=regular` to keep the chat on the main terminal screen.
As in Pi, a change to rows that have scrolled into scrollback, such as Ctrl+O
or Ctrl+T on a long chat, and a terminal resize clear the screen and
scrollback and print the whole chat again. The resume picker opens on that screen
before entering the default fullscreen chat. `quip resume` opens the All view
when another project has a running or waiting chat. Use Tab to switch scopes.
In-chat MCP server controls are in development.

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

### Tool display facts

The native tools record a few counts for the terminal in a result's structured
content, under `display`, outside model context. `bash` counts every output
line, including lines cut from what the model sees. `read` counts the lines the
model received, `grep` and `find` their matches, `ls` its entries, and `write`
the lines written, with `created` when the file did not exist. `edit` counts
the added and removed lines and the hunks of its whole diff, even when the
diff's text is cut, and the edited file's lines afterwards (`file_lines`, as
`str::lines` counts them) and whether it ends with a line break
(`final_newline`). When a result's structured content moves to a blob, the
journal keeps `display` (at most 512 bytes), `exit_code`, `wall_time_seconds`
and `outcome_unknown` beside the blob reference. `quip_types::tool_target`
names what a call works on, such as a path or a command, in at most 120
characters with control and format characters removed.

`GetToolSummaries { session_id, call_ids }` returns these facts for up to 256
of a chat's call IDs, with each call's name, state, error flag, exit code and
wall time, but never its arguments or output. A call recorded before display
facts gets the facts that can be derived from its other fields: its line count
comes only from a field that counted the same lines, so a command whose output
was cut, or a tool other than `read`, `bash`, `grep`, `find` and `ls`, has
none. A fork or clone copies a chat's calls but not their invocations, so a
call it copied is summarized from the chat that made it, up to 16 copies back.
An ID with no invocation is left out. A reply stops at 64 KiB and lists the IDs
it did not reach in `more`. More than 256 IDs are refused as an invalid
request, and one connection may ask four times at once, and then four times a
second, before the daemon answers busy. A terminal that asks on each 250 ms
refresh is never refused, however late in the refresh it asks. An ephemeral
chat answers only on its bound connection. Each lookup uses the
`tools_session_call` index; `tools_session_id` lists a chat's tools by ID. A
journal gains both indexes when it opens, without a schema change.

The request needs no protocol change: a daemon too old for it answers
`InvalidRequest`, and the terminal stops asking on that connection, without an
error, until it reconnects. The terminal asks for the calls of each history
page before it draws the page. On a refresh it asks again, at most once a
second, for calls that were cut, refused as busy or not yet settled, and for
calls without a result while the chat has a run. The executor records a call
only when it starts it, so a call asked about while it waited behind another
may have no invocation yet; once its result is in the history, the terminal
asks about it again with that history. The terminal draws the facts on compact
rows and uses an edit's facts to fetch its patch. A summary also names the run
that made the call, so in an ephemeral chat the line under an unknown outcome
can name the command that settles it. The tests are in
`crates/quip-store/tests/tool_summaries.rs`,
`crates/quip-runtime/tests/turn_execution/tool_summaries.rs` (run with
`--features server`) and `crates/quip-tui/src/network/summaries_tests.rs`.

`GetToolPatch { tool_id, max_bytes }` returns the patch a settled `edit` call
displayed, and nothing else of the call: `patch` is `None` for another tool, a
failed edit or one still running, and an unknown ID is not found. The edit
displays the first 50 KiB and 2000 lines of its patch and saves the whole patch
as an artifact; the reply sets `truncated` and names that artifact in `blob`.
When the call's structured content was moved to a blob, the daemon reads the
patch from it, off the connection task, and holds only the patch while it
parses. A blob it cannot read, for example one whose file is no longer
private, is answered `Internal` (or `Busy`), never `InvalidRequest`, which a
client takes to mean the daemon is too old for the request. `max_bytes` is 1 to 1 MiB; a longer patch is cut after its last whole
line, and `truncated` is set. With a patch, `display` carries the edit's
display facts, so the terminal can number the patch's lines as Pi numbers an
edit's diff; it is absent for an edit recorded before them and from an older
daemon. The scope is that of `GetTool`: an ephemeral
chat's patches are read only on its bound connection. The tests are in
`crates/quip-store/tests/tool_patch.rs` and
`crates/quip-runtime/tests/turn_execution/tool_patch.rs`. The terminal's side
is tested in `crates/quip-tui/src/transcript/diff_tests.rs` (against 160
fixtures generated from Pi's own modules by `diff_fixtures/generate.mjs`, none
left out, with jsdiff's patch standing in for `similar`'s),
`crates/quip-tui/src/app/patches_tests.rs` and
`crates/quip-tui/src/network/patches_tests.rs`.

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

## Terminal screen tests

Whole-screen goldens check what the TUI draws. A test drives an `App` with the
worker's updates and keys, draws it to ratatui's `TestBackend` with a stopped
clock and compares the screen with two files in
`crates/quip-tui/src/app/goldens/`: `<name>.<width>x<height>.txt` holds the
row text, and `.styles` holds the cursor and every run of cells with a
non-default foreground, background or modifier. The header's version is
written as `v<version>`. A test installs a palette on its thread before it
draws, so no golden depends on a terminal probe or on which tests ran first.
The dark palette is solved from the colors the PTY harness's terminal reports:
a dark background, xterm's 16 colors and truecolor. Its goldens show the
backgrounds of tool, message and selected rows. The fallback palette is what a
terminal that reports no colors gets, and its goldens are named
`<name>.fallback.<width>x<height>`. A failure lists every golden that differs
with its first changed line, and every golden that no test checks. Review the
new screens, then accept them; blessing also removes goldens no test checks:

```sh
QUIP_BLESS_GOLDENS=1 cargo test -p quip-tui --lib golden
git diff crates/quip-tui/src/app/goldens
```

The `baseline-*` goldens draw the transcript fixture `goldens/baseline.json`, a
root chat with a child agent, through the screens of the local baseline
scenario below. They use the dark palette at 120x40 and 80x24 and at a tall
size for the long screens, and the fallback palette at 120x40. The test also
checks that the pending, success, custom message and user message backgrounds
appear on given screens, so the goldens cannot lose them unnoticed. They record
the transcript as it was before the transcript-ui work, except for the Pi
parity fixes: a running tool call shows once, and an edit shows its diff. The
walk applies the `Pi 1.8` preset, sends the calls' display facts with each
history page and answers the patch the terminal asks for, so the edit shows
its diff. The `compact-baseline-*` goldens take the same walk with the default
appearance; there the edit's patch is asked for only once Ctrl-O shows its box.

The `compact-calc-*` goldens draw `goldens/compact.json`, the chat of the local
`compact` scenario: the calc fix turn of design 3.12 and a second turn of calls
whose messages hold only hidden thinking. They check the turn at 120x40, 80x24,
40x20 and 20x12, where rows are cut in the documented order, the whole turn on
a tall screen, which is 30 rows from the prompt to the answer where Pi 1.8 with
thinking hidden takes 112, and the second turn before and after Ctrl-T. The
`compact-ctrl-o-*` goldens draw the turn after Ctrl-O, before and after the
edit's patch arrives, at 120x40, 80x24 and a tall 120x260 (TX-02),
and the `compact-click-*` goldens draw the clicks of TX-03: the group opened
into its boxes, a read opened, a command's last lines and an edit's diff. The
`compact-live-*` goldens draw the second turn's count of the sample rows while
it runs, 12 seconds after the terminal first saw it, as a live row under the
message's `Thinking...`, and after it settles, joined to the read's row
(TX-04). Unit
tests in `crates/quip-tui/src/transcript/group_tests.rs` cover each switch,
failed commands, rows without facts, the boxes that stay, narrow widths, and
the piece cache: rows drawn piece by piece as nodes, facts, switches and
clicks arrive equal rows drawn at once, at 20, 80, 120 and 200 columns.

The `focus-*` goldens draw Alt-O's item focus on the calc fix turn at 120x40
and 80x24 (TX-11): the newest item focused, an edit's row, its diff box after
Enter, and the failed command's box after Space. The tests in
`crates/quip-tui/src/app/golden/focus.rs` also move focus through every item
of a scrolled view, keeping each on screen, leave a view that follows output
where it is when it shows only the tail of the focused box, open a group into
its boxes and move into them, leave with Esc during a turn and check that only
the next Esc pauses it, leave on a typed character, Ctrl-O and Ctrl-Shift-F,
leave on a paste so that the next Enter sends it, and on a pasted file path,
find nothing to inspect, end focus when another chat attaches, and draw the
focus in reverse video with the fallback palette. Unit tests in
`crates/quip-tui/src/app/focus_tests.rs` cover which keys focus takes.

Regular mode has its own model test. The inline renderer plans each update
(unchanged, rows repainted in place, a reprint from a row, or Pi's full
render) and then writes it. Tests in `crates/quip-tui/src/terminal/model.rs`
and the baseline walk, which draws after every update and key as the run loop
does, feed the written bytes to a small terminal with scrollback and check that
it shows exactly the document, scrollback included, after each update (TX-16).
Further tests check that Ctrl-O and the `Pi 1.8` preset each take one full
render with the diff already shown, that late diffs take at most one more,
that a live row in scrollback holds still (TX-12), and that Alt-O's focus
stays inside the window, toggles boxes there without a full render, toggles
an item pushed above the window with one that already shows its diff, and
leaves that item, or moves off it, without one, its rows in scrollback keeping
the highlight until Ctrl-O reprints them (TX-11).
The cursor can climb only over the document rows still on the screen: at most
one row less than the terminal's height, and fewer after the document shrinks,
because the rows above it have scrolled into scrollback. A change above that
window, such as Ctrl+O on a long chat or a diff arriving late for an edit drawn
earlier, and a new terminal width or height take Pi's full render, as in Pi's
`doRender`: one synchronized update (`ESC[?2026h` ... `ESC[?2026l`) that clears
the screen, homes the cursor, clears the scrollback and prints the whole
document. On a short terminal, so does a call that settles into an activity row
already in scrollback, as when `Ran 1 command, read 1 file` becomes `Ran 2
commands, read 1 file`; Pi likewise renders everything again when a pending box
in scrollback settles and changes its background. Clearing the document before
a suspend only rewinds over the rows on screen. A randomized test applies
appends, edits, insertions, removals, truncations and resizes to a document
printed below a shell prompt. The logo animates in regular mode only while all
of it is on screen, since a frame that changed a row in scrollback would take a
full render. The draw that moves it off the screen also returns it to its front
face, so no turned frame freezes into scrollback, and quitting rewrites no row
there. Pi does not draw on exit, and a full render on exit would clear the
terminal's scrollback.

The PTY goldens run a debug `quip` in a pseudo-terminal against a scripted fake
model and are kept out of Git in `.local/verification/transcript-ui/`. The
scripts use only the Python 3 standard library. On macOS they run Quip under
`sandbox-exec` with loopback-only networking. Each scenario uses a temporary
home, state and config directory, and the runner refuses the installed binary:

```sh
cargo build -p quip-cli --locked
python3 .local/verification/transcript-ui/run.py target/debug/quip
python3 .local/verification/transcript-ui/run.py target/debug/quip baseline --bless
```

The fake model routes each request to a script by a `SCENARIO:` marker in the
chat's first user message, an `AGENT:` marker in a child's system prompt, or a
literal string the scenario registers, so parallel children never share one
queue. A scenario holds a model reply
open or blocks a tool on a FIFO to freeze a state, without sleeping. Captures
are normalized: temporary paths, UUIDs, timestamps, durations, the version and
spinner frames are masked. Each run leaves raw captures, request and daemon
logs in `out/<scenario>/`. `fixture.py` turns the baseline and compact
scenarios' recorded histories into `goldens/baseline.json` and
`goldens/compact.json`, with the local user name replaced. The `baseline`,
`clicks`, `edit_diffs` and `regular` scenarios, and `pi_oracle.py`, run with
the `Pi 1.8` preset written by `quip settings init --stdin`. The `compact`
scenario runs without settings: the calc turn as rows, absorbed thinking,
Ctrl-T creating no settings file, and Ctrl-T's saved choice holding in a new
terminal. `showhide` (TX-02 to TX-04) also runs without settings: a check held
on a FIFO as a live row, Ctrl-O keeping reads at their header, and clicks
opening one level at a time. `regular_compact` (TX-12) runs the default
appearance in regular mode on a 12-row terminal and counts the scrollback
clears after Ctrl-O, a second Ctrl-O and Ctrl-T: one each, with the edit's diff
in the first reprint and no `Loading diff…`. `focus` (TX-11) sends Alt-O as
`ESC o`. In fullscreen it focuses a check held on a FIFO, opens its pending box
and returns the row, leaves with Esc while the turn goes on, moves to an edit
and opens its diff, and leaves on a typed character that reaches the editor.
In regular mode on a 12-row terminal it keeps focus on an edit that the
answer pushes into scrollback, and counts one scrollback clear for the toggle,
with the diff in, and none for leaving. `pi_oracle.py` compares Quip with Pi
1.8 through `.local/verification/pi-ui-oracle`; it needs Pi under
`~/.local/lib/node_modules` and the harness's virtual environment with `pyte`.
The `edit_diffs` scenario (TX-06 with today's layout) runs Pi 1.8 from there and
Quip, both in regular mode, through the same eight scripted edits and fails
unless every edit's box has the same text and style runs in both. Three of
them need the edit's file facts: a change four lines before the end of its
file, a nine-line file and a file without a final line break. The
harness's terminal erases with the current background, as xterm does, so
rows Quip pads with an erase compare equal to rows Pi pads with spaces. The
`pending` scenario (TX-06 with the preset) runs Pi and Quip through a write, an
edit and a bash call whose replies the fake model holds after the last delta,
before the finish chunk, so each call is pending with its arguments streamed.
It fails unless each pending box matches Pi's, except Pi's `Elapsed` row under
a running command, the existing timer gap. A blank cell compares only its
background and the attributes visible on it.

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
