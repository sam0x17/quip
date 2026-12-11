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

In chat, `/settings` edits the system prompt and global skill discovery,
including the Codex, Claude, User and Project skill sources described under
Skills. Use the arrow keys to move and Space or Enter to toggle a checkbox.
Fullscreen mode also accepts clicks. Choose **Save and apply changes** to save
the draft.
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
The settings file keeps schema 1 while new tables and keys are added to it,
and a build refuses a file with a table or key it does not know. Before rolling
back to a build without native extensions, remove every `[extensions.NAME]`
table, even a disabled one, or that build's daemon will not start. Builds from
this one on name the unknown table in the error. Likewise, before rolling back
to a build without project trust, remove a `default_project_trust` line, which
Quip writes only for `always` or `never`. Before rolling back to a build
without Pi's user and project skill roots, remove `user = false` and
`project = false` from `[skills]`; Quip writes them only while a source is off.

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

A chat's MCP view (below) lists Lightpanda after the configured servers. A
view that connects checks the daemon's tool catalog in the background and
starts no browser for the chat. Reconnecting Lightpanda closes the chat's
browser and checks the catalog again. A failed check stays until a reconnect,
applying the saved flag or a successful check clears it. When the settings
name an executable but the daemon started without one, the row asks you to
restart the daemon. A daemon that started with an executable keeps the row
until it restarts, also after the settings stop naming one.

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
A turn opens it when it collects tool definitions, unless a client connected it
for the chat already. The terminal connects a chat's enabled servers in the
background when it opens the chat, as a Pi session does at startup, and keeps
them open while the chat stays open in it. Requests to different servers in the
same chat do not wait for each other, so a slow tool call holds up only its own
server. A connection stays open while a turn runs in its chat or a client keeps
the chat open. Without either, it closes after 60 idle seconds, or as soon as
its server has exited. It also closes when its settings change or it is disabled, or when
the daemon stops.

`quip mcp list` lists the global definitions. Use `quip mcp enable notes` to
approve a server and `quip mcp status notes` to inspect its connections and last
error. A failed connection stays the last error while a turn runs in the chat
or a client keeps the chat open, also when it failed before connecting, for
example for a missing credential or at the connection limit, and for 60
seconds after that. A later successful connection, a change to the server's
settings, a reconnect or applying the saved enabled flag clears it. A
connection whose server has exited stops counting as connected.
`quip mcp disable notes` applies at the next dispatch check. A request already
admitted can finish within its deadline. Both commands change only the server's
`enabled` key, keep the file's comments and write nothing when the key already
has the value. When another client saved the file between the read and the
write, they read it again and write once more; a second conflict fails. The
terminal's settings host saves the same flag in the same way for the `/mcp`
manager's Enable and Disable. For
Lightpanda it saves the top-level `lightpanda` flag. On is the default, which
the file omits, so enabling Lightpanda removes the `lightpanda = false` line
and moves the line's comments to the end of the file, as a `/settings` save
does. Enabling Lightpanda is refused while the file names no
`lightpanda_executable`, as in `/settings`, also when the daemon still lists
Lightpanda because it started with one: the executable applies only at the next
daemon start.

The global settings file controls which MCP servers an unrestricted root chat can use. Generic servers can run commands or modify files, so a restricted root chat or a child agent has no connection to them. Lightpanda has its own browser permission. Project manifest review is planned separately.

The local protocol has a per-chat MCP request, which the `/mcp` manager sends.
Each answer is the chat's view after the request:
every configured server with its state (disabled, starting, connecting,
connected, disconnected, failed with its error, or unavailable with the
reason), its command line, or its URL without userinfo and with each query
value shown as `…`, a connect attempt number that only the chat's own connects
advance, and the tools it offers under the names its server gave. A view can
connect the chat's enabled servers. Such a connect runs in the background for
up to 30 seconds and holds no lock a turn waits on: a turn waits at most 3
seconds for it, once, and otherwise leaves the server out of its model requests
until it finishes. A view never retries a server whose connection failed.
Reconnect closes the chat's session and connects again; a retried Reconnect
that names an earlier attempt does nothing. When a newer connect starts before
an older one ends, only the newer one decides the server's state, and the older
one closes what it opened. Applying the saved enabled flag connects an enabled
server, or closes a disabled one at once, after which its advertised tools are
refused. A view can also mark the chat's sessions used, which keeps them open
and their failures recorded; when a server announced that its tools changed, it
lists them again under the same attempt number. Child chats, and root chats
without full agent permissions, see every server as unavailable with the
reason; widened permissions apply at the next view. A stopping daemon answers
only views that connect nothing. A daemon refuses every request from a client
of another protocol version except lifecycle requests, so run `quip restart`
after updating. A daemon started without an inference endpoint answers with an
empty view that says it runs no MCP servers. Both refuse an unknown chat, and a
deleted chat as binding it does. A connection must bind an ephemeral chat
before sending it this request, as for other commands, and an ephemeral chat's
failures show without their text.

The same protocol has a request that reloads one chat's resources, for
`/reload`. The daemon restarts the chat's MCP connections, unless a turn runs
in the chat, and then reads the chat's inventory again, as the startup listing
shows it, on one of its resource workers, so a slow skill tree holds up
neither the daemon's other requests nor the chat's other connections. The
answer carries the inventory and what happened to the connections: restarted,
after which the chat's next connecting view or turn starts a new server
process; not restarted, with `MCP servers were not restarted because a turn is
running. Run /reload again after it finishes.`; or unavailable, for a child
chat and for every chat of a daemon started without an inference endpoint,
which still answers with the inventory. A restart also stops a connect that a
view started and that still runs, and closes the server it started, as Pi's
reload closes connections still connecting. Lightpanda is not restarted;
Reconnect in `/mcp` checks it again. A reload never changes a running turn.
Unknown and deleted chats are refused as for the MCP request, an ephemeral
chat must be bound first, and a stopping daemon refuses the request. The
terminal's `/reload` sends it, and restarts the chat's extensions with the
extension listing's own request.

The same protocol has requests to read the project trust of a chat's folder and
to save a trust choice, for the MCP servers and extensions a project folder
defines. They answer with the folder's decision and each resource's state
against it, and a choice names the folder and the resources the user
reviewed, so that it never lands on a folder the user did not see. Until the
daemon can start project resources, it refuses both with `project trust is not
available in this daemon yet`, keeps the connection open and writes nothing.
A client learns from that refusal, not from the protocol version, whether its
daemon serves project trust.
`quip mcp status` and `quip extension status` print rows from the global
settings file as before.

The settings file accepts Pi's fallback for a folder that no decision covers:
`default_project_trust = "ask"`, the default, which the file leaves out,
`"always"` or `"never"`. Saved decisions will be kept in
`<state>/trust/projects.json`, a private file outside the journal, so chat
exports and imports never carry them; a Pi `trust.json` and Pi's
`defaultProjectTrust` are not imported. The daemon reads neither yet, so
project MCP servers and extensions still never start.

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
The first extension diagnostic appears in the status line, and the startup listing shows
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
many entries are on the active branch. A `/skill:` command's message shows as
a collapsed skill card and its arguments, as described under Skills and
captured environments. Quip escapes all recorded text, and the page's content
security policy allows only inline styles and data images.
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
  local protocol 2, and those from before the per-chat MCP and reload requests
  use protocol 3; this build uses protocol 4. Older daemons still accept
  lifecycle requests such as `quip restart`. A protocol-3 daemon answers every
  other request from this client with a version mismatch and keeps the
  connection open. A protocol-2 daemon does the same for the requests it can
  read but closes the connection on actions it cannot read, which the client
  reports with a hint. Run `quip restart` after updating.
- The daemon lets a connection other than the one that opened an ephemeral
  chat bind it only while the chat runs a turn. While the terminal sees a turn
  running there, it reads an ephemeral chat's resources, and sends its
  `/reload`, on a connection of its own bound to the chat. Otherwise it uses
  the connection that holds the chat, waiting up to 30 seconds, during which
  it sends that chat nothing else. A wait that runs out closes that
  connection, which ends the chat unless a turn runs there. Extension
  commands, including the extension restart of `/reload`, and the `/mcp`
  manager use connections of their own, so in an ephemeral chat they fail,
  reporting that the session was not found, unless a turn runs there.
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
| Page Up / Page Down | Scroll the transcript. Fullscreen pages keep four rows of overlap. While the completion menu is open, they move its selection instead |
| Ctrl-Home / Ctrl-End | Fullscreen only: scroll to the top or bottom of the transcript |
| Ctrl-Up / Ctrl-Down | Fullscreen only: move the previous or next prompt to the top. Ctrl-Shift-Up and Ctrl-Shift-Down do the same except on WSL |
| Ctrl-Shift-F | Fullscreen only: search the transcript. On WSL, use Ctrl-F |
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

`/hotkeys` and `/help` show the keyboard shortcuts in the transcript. In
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
The resume picker opens on that screen
before entering the default fullscreen chat. `quip resume` opens the All view
when another project has a running or waiting chat. Use Tab to switch scopes.

Use `/mcp` to manage the chat's MCP servers, also during a turn. The manager
takes the editor's place, below the working row. Like any command, it is
refused, with the draft kept, while a prompt or command you just sent awaits
its receipt. It lists failed servers first, then disconnected, starting or connecting, connected and
disabled ones, each with its state and scope. Enter opens a server's menu.
Tools lists a connected server's tools, Reconnect starts a new connection, and
Enable or Disable saves the server's `enabled` key in the global settings file
and applies it to the chat; a server that a project's settings define or
override has neither. Switches are saved one after another in the order you
chose them, also after the manager closes. Exposure shows Pi's choices, but
Quip declares MCP tools directly, so the others cannot be saved. Escape or
Ctrl+C goes back, and closes the manager from the list. The mouse wheel
scrolls the transcript, as in Pi. While the manager is open it connects the
chat's enabled servers and refreshes the list every 2 seconds, or every 250
milliseconds while a server connects, over its own connection to the daemon.
A failed save shows on the server's menu until its next action, and the
manager shows a server's message again when it reopens in the same chat.

Opening a chat connects its enabled MCP servers in the background. Once none
is connecting, or after 30 seconds, a warning lists settings errors and
servers that failed, as Pi's does at startup:

```text
Warning: MCP servers need attention:
  config: <error>
  notes: failed: <first line of the error>
Run /mcp to fix.
```

Child chats and chats without full agent permissions connect nothing and get
no warning. While the chat stays open, the terminal asks the daemon every 20
seconds to keep its MCP sessions open, also with the manager closed. Opening
the same chat again, as a tree change does, connects nothing new.

`/mcp reconnect [server]` closes a server's connection and connects again. It
takes a server that connects, is connected, disconnected or failed. Without a
name it picks the only such server, or the only one that failed or
disconnected, and otherwise asks which in Pi's selector, which takes the
editor's place until Enter, Escape or Ctrl+C. A question that arrives while a
dialog, the tree, or the model or settings panel is open waits until it
closes, and a reconnect picked without asking leaves a delete confirmation
open. It then waits for the attempt and reports
`Reconnected to MCP server "<name>" (<state>).`, or the error's first line. Pi
signs in to OAuth servers with `/mcp login` and `/mcp logout`; Quip's servers
use bearer credentials from the settings, so these say how to configure one
instead. An unknown server name is an error. Subcommands
started right after opening a chat wait for its servers to settle, as Pi's
wait for the startup connections. Other arguments show Pi's usage. Tab
completes the subcommands and, after `reconnect `, the chat's servers with
their state.

`/reload` reloads the chat's resources as Pi's does. While a response streams
it only warns `Wait for the current response to finish before reloading.`, and
while compaction, manual or automatic, or a `/tree` branch summary runs, `Wait
for compaction to finish before reloading.` The first warning stands below the
streaming reply and stays there once the reply is saved. Every status, warning
and error line that arrives while a reply streams does the same, and stands
before the reply's tool calls that start streaming after it. These warnings
come at once, also while a command's receipt is pending, and clear the editor;
any other `/reload` waits for a pending receipt with the draft kept. Otherwise
it closes the `/mcp` manager and shows `Reloading keybindings, extensions,
skills, prompts, themes, and context files...` in the editor's place, which
takes every key but a double Ctrl+C, while the daemon reloads the chat's
resources and the terminal reads its settings file again off the UI thread. The
daemon restarts the chat's MCP connections, unless a turn runs in the chat, and
its extension processes, and lists the chat's context files, templates, skills
and extensions again. Other chats keep their MCP connections and extension
processes, and Lightpanda keeps running, as the reload request above describes.
Nothing changes until both halves answer. Then, as Pi rebuilds its chat,
earlier status, warning and error lines leave the transcript, a Show thinking
choice saved in `/appearance` since the terminal last applied one takes effect,
while a Ctrl+T choice, which Pi saves and this terminal does not, and the Ctrl+O
state stay, and the startup listing and the slash menu follow the new
resources. A warning says when the MCP servers were not restarted because a
turn runs, and `Reloaded keybindings, extensions, skills, prompts, themes, and
context files` follows. The terminal then reads the chat's models again and
connects its MCP servers again, which repeats the warning about servers that
need attention. If the daemon refuses or does not answer within 30 seconds, the
box goes and `Error: Reload failed: <message>` says why. The extensions have
restarted anyway, since the listing request restarts them alongside, but the
transcript, the listing and the slash menu stay as they were, and an inventory
read still in flight, such as the one after attaching, arrives as usual; after
a successful reload such a read never replaces the reload's inventory. Without
an open chat only the settings file is read. Leaving the chat ends its reload
without a message. A persistent chat's reload goes on a connection of its own,
so it does not wait for a command's receipt, and a slow skill tree does not
hold up the terminal's other requests. The settings warnings that Pi's reload
shows in the place of its `models.json` error, for an invalid file and for
settings that need a daemon restart, need the daemon's live settings, which
this build does not have yet; an invalid file still appears under `[Resource
diagnostics]`.

After a `/settings` save the terminal reads the chat's resources again
without a status, so the listing and the slash menu follow changed
`prompt_paths` and extensions without `/reload`.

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
`CLAUDE_CONFIG_DIR` overrides and the `PI_CODING_AGENT_DIR` that also locates
Pi's instruction files. Without a captured `HOME`, discovery finds no skills.

Discovery searches these roots in order, and the first skill with a given
name wins:

1. `additional_dirs` from settings.
2. User roots, as Pi searches them: the `skills` directories of Quip's config
   directory (`~/.quip/skills`) and of the Pi agent directory, then
   `~/.agents/skills`.
3. Global Codex skills, global Claude skills, and enabled user-installed
   Claude plugin skills.
4. Project roots of the chat's working directory: its `.quip/skills` and
   `.pi/skills`, then `.agents/skills` in it and in each parent directory up
   to the one that holds `.git`, whether a directory or a worktree's file, or
   up to the filesystem root outside a repository.

Project skills come last, so a repository cannot replace a user's skill of
the same name; the startup listing names each such collision under
`[Skill warnings]`. Pi puts a trusted folder's project skills first, which
waits for Quip's project trust decisions to reach discovery. Project roots
hold text the model reads, so project trust does not gate them, and
`project = false` in `[skills]` turns them off. A project root that is also a
user root, such as `.agents/skills` or `.quip/skills` in a chat that runs in
the home directory, counts as the user's, and `user = false` turns off the
user roots.

The user and project roots follow Pi's rules. A directory with a `SKILL.md`
is one skill, and nothing below it is searched. Markdown files directly in
the `skills` directories of Quip's config directory, the Pi agent directory,
`.quip` and `.pi`, or anywhere below an `.agents/skills` directory, are
skills when their frontmatter has a description, named by their `name` or
else by the directory they were found in; other Markdown files are passed
over without a warning. In every root, the directory that names a skill is
the one discovery found, so a skill reached through a symbolic link takes the
link's name rather than its target's, as in Pi. Hidden entries and
`node_modules` are skipped. As in Pi, a missing root, a directory that cannot
be read and a symbolic link that cannot be followed, whether broken, looping
or barred, are passed over without a warning, while a skill file that cannot
be read is reported. `.gitignore`, `.ignore` and `.fdignore` files in the
root and below it hide what they match, without regard to case, with each
file's patterns prefixed by its directory's path as Pi prefixes them. As in
Pi, nothing in a hidden directory can be re-included, and a nested ignore
file's `/` hides its own directory. As in Pi, an ignore file that cannot be
read adds no rules and no warning. An ignore file over 64 KiB, or one past
4,096 patterns in a root, leaves its directory out with a warning. The
additional, Codex, Claude and plugin roots find only `SKILL.md` files and
also skip `target`, `venv` and `__pycache__`. Project roots may use at most a
quarter of each discovery limit, 128 skills, 4,096 directory entries, 256
directories and 2 MiB of paths, so a large repository cannot crowd out the
global roots; past that, `project skill limit reached; later project skills
were not loaded` appears under `[Skill warnings]`, naming the first project
skill left out. A file that is not a skill, a disabled skill or a duplicate
name never counts toward a skill limit. Discovery runs when each turn starts,
so a new project skill reaches the model at the chat's next turn, and the
slash menu when the chat opens or after `/reload`.

The model initially receives a bounded metadata index of skill names,
descriptions, and paths. That index uses some context; full bodies are read only
when the model calls `load_skill` for a relevant skill. Loaded instructions are
stored with source provenance and enter the active context without duplicating
an already loaded body. The index gives a user or project skill's source as
`user` or `project` only, not its root's path. Configure discovery in the
`[skills]` table using `enabled`, `codex`, `claude`, `claude_plugins`,
`user`, `project`, `additional_dirs`, and `disabled_skills`; `user` and
`project` are on unless set to `false`. Changes apply at the next daemon
start. The terminal's startup listing shows the same skills under `[Skills]`,
and a skill whose name an earlier source took under `[Skill warnings]`.

Enter `/skill:name args` to send a skill's instructions yourself, as in Pi.
The name runs to the first space, and the terminal drops trailing whitespace
before expansion, as Pi's editor does, so a newline after the name does not
become part of it. The daemon looks the name up among the
skills the chat's next turn would find, reads that skill's file again, and
replaces the command with Pi's block:

```text
<skill name="name" location="/path/where/discovery/found/SKILL.md">
References are relative to /path/where/discovery/found.

The file's text without its frontmatter
</skill>

args
```

The block names the file where discovery found it, before symlinks are
resolved, and the arguments follow only when there are any. Bytes in the
file's body that are not UTF-8 become U+FFFD, as Pi reads them; the model's
`load_skill` still refuses such a body. A skill marked
`disable-model-invocation: true` can be sent this way too. When no skill has
the name, including while skills are off or the skill is listed in
`disabled_skills`, the command reaches the prompt templates, so a template
named `skill:name` still expands; otherwise the text is sent as typed. If the
skill's file cannot be read, for example because it changed since discovery
or is larger than the 2 MiB skill limit, the terminal shows
`Skill "name" could not be loaded: <reason>`, and print mode and
`session prompt` write that message to stderr. Then, as Pi does, a template
named `skill:name` expands in the command's place, and otherwise the command
is sent as typed. For that second step the client asks the daemon to expand
the command as a template only, with the optional `templates_only` field of
the prompt expansion request; a daemon from before the field answers with the
same error, and the command is sent as typed. Queued commands keep the
expanded block if the file changes later, and editor history keeps the
command as typed.

The slash menu lists each skill the chat's inventory names as `skill:name`,
after the built-in commands, the prompt templates, the extension commands and
`mcp`, as Pi lists skills after its other commands. Each description starts
with Pi's source tag: `[p]` for a project skill and `[u]` for a user skill,
including Codex, Claude, plugin and `additional_dirs` skills. Pi's `[t]`, for a
skill path given on the command line, waits for Quip to accept such paths. A
name with whitespace, `/` or a control character is left out, because the
command ends at the first space. The menu takes the list from the inventory
read when a chat opens, after a settings save and after `/reload`.

In the transcript a message that holds Pi's block shows as Pi's skill card,
not the raw block: `[skill] name (ctrl+o to expand)` in the custom message
colors, which Ctrl+O expands to the name in bold and the skill's text as
Markdown. The arguments follow as an ordinary user message. A message over
256 KiB is saved as a text blob with a 16 KiB preview, so its card shows the
preview, arguments included, and the saved text's size on a line after it.
A click does not toggle the card yet. An unnamed chat still goes by the
message's text, block included, as its picker row and Pi's picker show it.
The HTML export shows the same message as a collapsed `[skill]` card followed
by the arguments, then any pasted text saved as a blob, and its tree names
the entry `skill: name · user: args`, as Pi's export does. A message saved
whole as a text blob shows as a card, and is named so in the tree, only when
the page reads it back, up to its 4 MiB text limit; a larger one is an
ordinary message in both. A JSONL export keeps the block's text as Pi writes
it.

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
Below the startup header, the terminal lists the chat's resources as Pi
does. `[Context]` names the instruction files in the order they are read,
relative to the working directory when they are inside it. `[Skills]` names
the skills the chat's next turn offers the model, `[Prompts]` the template
commands, and `[Extensions]` the enabled extensions its turns may start, by
their names in settings, each in sorted order. Extensions start only in root
chats and only while the agent permissions are full, so a child chat, a chat
under restricted permissions and a daemon without inference list none.
Ctrl+O expands `[Context]` to one path per line, with `~` for the home
directory, and groups the other sections under `project`, for the working
directory's `.quip/prompts` and `.pi/prompts` and the project skill roots,
and `user`, for everything else, with a Claude plugin's skills under
`plugin:<name>` and each extension at its executable's path. A
`prompt_paths` template is a `user` template even inside the project's prompt
directories.

Problems show without Ctrl+O. `[Skill warnings]` lists skills that could not
be read, and `[Prompt conflicts]` templates that could not be read or whose
name an earlier template took, with the copy that loaded marked `✓` and each
skipped copy `✗`. Unreadable context files appear under `[Resource
diagnostics]`, and so does an invalid `settings.toml`: the listing then
leaves out the `prompt_paths` templates and the extensions, while a daemon
with inference still lists the skills its turns use. Each list keeps at most
64 prompt and context warnings together and 128 skill warnings, and ends with
how many more it left out. If the listing would pass 6 MiB, which takes
thousands of long or escaped paths, long messages are cut first, then
warnings from the longest list, then the last skills' descriptions, then the
last skills, and the warnings and skills left out are counted the same way.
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

Terminal parity is checked against the installed Pi 1.8.0 in a real
pseudo-terminal. A local script drives Pi and a Quip binary built from the
checkout with the same keys at the same size, with fake model endpoints, fake
MCP servers where a check needs them, and temporary HOME, state and config
directories. It compares each screen's text and visible styles after named
allowances, such as the logo or a settings path. The scripts and captures are
not part of the repository: they are kept on the maintainer's machine under
the ignored `.local/verification/`, so a checkout cannot rerun them, and
[progress](progress.md) records what they showed.

Model downloads, backend installation, live browser checks, long-context tests,
memory measurements, and NVIDIA qualification run separately from this workflow.
Passing CPU-only CI makes no claim about the Mac's 1M-token profile or Linux
inference support. Record hardware, versions, commands, and measured results for
those gates as the plan requires. Keep credentials, private chats, connection
details, model weights, and runtime databases out of Git and crate contents.
