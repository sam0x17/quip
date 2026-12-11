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

`settings edit` opens a private copy in the configured editor. Use
`settings update --stdin` for a complete TOML document,
`settings update --system-prompt-stdin` for just the custom prompt, or
`settings set PATH VALUE` for one setting, such as
`settings set ui.tui_mode regular` or
`settings set 'thinking.models."qwen3.5"' low`. `PATH` is a dotted TOML key;
quote a key that contains a dot. `VALUE` is read as a TOML literal (`false`,
`5`, `"text"`) when the setting accepts it, and otherwise as text.
`settings set PATH --unset` removes the key, which returns it to its default.
It refuses a path that names a table, such as `mcp` or `agents`, so that a
whole table and its comments are never removed by accident, and a path that
names no setting, so that a misspelled key does not report success.
`schema_version` and `revision` cannot be set. Every edit keeps comments and
rejects concurrent changes to the underlying file. The custom prompt is limited
to 64 KiB.

A running daemon reads some settings again after it starts. Each one belongs
to an apply class:

| Class | Settings | Takes effect |
|---|---|---|
| `client` | `auto_update`, `external_editor`, `[appearance]` | In the terminal that saved it; other terminals when they start |
| `next_use` | `lightpanda`, `[agents]`, `[mcp]`, `[extensions]`, `prompt_paths`, `[providers]` | The next time the daemon uses it, such as before a tool call; a chat reads `[providers]` again at each model request, so turning a provider off stops a running turn at its next request |
| `next_turn` | `system_prompt`, `[skills]` | When the next turn starts; a running turn keeps its prompt and skills |
| `next_daemon_start` | `[execution]`, `[model_storage]`, `lightpanda_executable`, `lightpanda_idle_timeout_seconds` | When the daemon next starts |
| `unused` | `[context]`, `[thinking]`, `[goals]`, `[ui]`, `[images]` | Saved; nothing reads them yet |

Each edit prints a receipt with the new `desired_stamp`, an `activation` naming
the slowest class among the changes (or `none`), and a `changes` list of
`{path, class}` for every changed key. The classes are this build's. A running
daemon from before live settings reads `next_turn` settings only when it
starts, so with such a daemon `activation` is `next_daemon_start` instead of
`next_turn`. `settings show --json` prints the saved
settings, `applied_record` (the daemon's startup record), `apply_classes` (the
table above) and `live`. `live` is `null` when no daemon answers within two
seconds. Otherwise it holds `settings`, the daemon's two applied revisions, and
`applied`, whose `state` is one of `started`, `applied_live`,
`restart_required` (with `paths`), `overrides`, `invalid`, `pending` or
`unrecorded`. `structural` is the revision the daemon started from. `hot` is
the newest valid saved revision whose other settings are in effect.
`restart_pending` lists saved paths that differ from `structural` and need a
restart. If the saved file becomes invalid or is removed, the daemon keeps its
last valid settings and reports the error, which names keys but never values.

`settings apply` asks the running daemon to read the saved file and reports the
same `applied` state. It exits 0 when the saved settings are in effect, 3 when
a restart or a fix is needed (run `quip daemon restart`, or restart a
foreground daemon), and 8 when no daemon answers. A saved file this build
cannot read always needs a fix: the command exits 3 with the error, with or
without a daemon, and `desired_stamp` is `null`. A daemon started without a
settings file and without command-line overrides applies a file saved later
as it does any other save. The command never restarts the daemon itself.

In chat, `/settings` edits the system prompt and global skill discovery.
Use the arrow keys to move and Space or Enter to toggle a checkbox. Fullscreen
mode also accepts clicks. Choose **Save and apply changes** to save the draft.
A draft that changes only the prompt, skills, agents, Lightpanda, appearance or
update checks is saved without restarting the daemon; new turns use a saved
prompt and skills. A daemon from before live settings still restarts to apply a
prompt or skill change. When a daemon is listening but cannot be inspected,
for example because it does not answer within two seconds, a prompt or skill
change is saved and the panel reports that its application is pending.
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
daemons apply saved `next_daemon_start` changes on restart. External inference uses its own model
alias, instance count, and unload policy. Select a catalog entry for the
command to switch to managed oMLX.

`quip doctor` checks local setup and prints the saved settings revision,
the revision loaded by the daemon, whether later saves are in effect or which
paths wait for a restart, service and socket status, and the
readiness of the configured model and tools. Its read-only checks include
the cached verification receipt for managed model files and the startup
configuration for an external endpoint. `quip doctor --json` emits the same
report for scripts. Failed checks exit with status 1. Notices such as a fresh
configuration or a stopped daemon exit with status 0 when all other checks pass.
The `providers.claude.*` and `providers.codex.*` checks are described under
[Provider commands](#provider-commands); they fail the doctor only when that
provider's `enabled` is `"on"`.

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
name the unknown table in the error. A settings document may be up to 8 MiB.
Builds before the preference tables refuse a document over 256 KiB, and their
daemon will not start, so shrink the file below that before rolling back to
one.

Settings also accept the preference tables `[context]` (`auto_compaction`,
`reserve_tokens`, `keep_recent_tokens`), `[thinking]` (`default` and a
`[thinking.models]` map of model IDs to levels), `[goals]`
(`resume_after_restart`), `[ui]` (`tui_mode`, `double_escape_action`,
`tree_filter_mode`, `quiet_startup`, `editor_padding_x`,
`autocomplete_max_visible`, with Pi's values) and `[images]` (`auto_resize`,
`block_images`). They are validated and saved, but no behavior reads them yet;
the features that use them will, and their apply class is `unused` until then. Defaults are never written. The same rollback
limit applies: a build from before these tables refuses a file that contains
one, even an empty one, and names it, so remove them before rolling back.
`applied-settings.json` keeps its own record format, version 1, so a rolled-back
daemon still reads it.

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

After the local engine steps, setup lists the external models it found, as
a chat started in the current directory would find them under `auto`: for
example "Claude: ready, Bearer token (ANTHROPIC_AUTH_TOKEN, user settings
env) via llm-gateway.example.com" or "Codex: can't be used (codex.chatgpt)",
with the full reason for a configuration Quip can't use. When Quip finds no
credential it can use, setup asks `claude auth status --json` or `codex
login status`, as `quip provider check` does, so a claude.ai or ChatGPT
login is named rather than reported as no credential. In a terminal it asks "Show Claude models in Quip? [Y/n]" and the
same for Codex. Yes turns `off` into `auto` and keeps `auto` or `on`; no
turns `auto` or `on` into `off`; any other answer changes nothing. Setup
never asks for a credential and prints labels only. Without a terminal it
asks nothing, keeps `[providers]` as saved, and for each provider that is off
prints the `quip settings set providers.<name>.enabled auto` command that
shows it. Both providers ship `off` until their live gates pass.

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
  local protocol 2, and those from before the chat model catalog use protocol
  3; this build uses protocol 4. An older daemon answers most requests from
  this client with a protocol mismatch and closes the connection on the new
  ones, which the client reports with a hint. Run `quip restart` after
  updating.
- A Pi file is committed before its environment is bound. If binding fails,
  the chat stays unbound; run `quip migration bind-session` while the daemon is
  stopped.
- The HTML page has no syntax highlighting and no search, which need
  scripts. Its tree filters hide entries but keep the full tree's indentation,
  and its sidebar opens with a toggle on narrow screens.

### Claude Code and Codex sessions

```sh
quip session external list --from claude                 # sessions recorded here
quip session external list --from codex --cwd ~/project
quip session external list --from codex --all --include-archived --json
```

`quip session external list` shows Claude Code sessions or Codex threads,
newest first, without a daemon. `--from` takes `claude` (or `claude-code`) or
`codex`. By default it lists sessions recorded in the current folder; `--cwd`
names another folder and `--all` lists the whole store. `--limit` caps the rows
(50 by default, at most 10,000), and `--include-archived` adds Codex's
`archived_sessions/`. `--json` prints one `external_session_list` object whose
rows give the session or thread ID, title and its source, recorded folder, git
branch, absolute path, size, modification time, whether the file is archived
or compressed, the Codex source and provider, and the writing version. Its
`truncated` field says another session would have been listed past `--limit`;
`bounded` says Quip's bound on how much of the store one listing reads stopped
it, so older sessions may be missing whatever the limit. Titles, folders,
branches and the other text a row takes from a transcript are redacted as an
import is (see **Secrets** below), with the credential values of the listing
client's own environment; `redactions` counts the rows that changed. The
rest is printed as recorded and is untrusted text.

The stores are `$CLAUDE_CONFIG_DIR` or `~/.claude`, and `$CODEX_HOME` or
`~/.codex`. A missing store exits 7, as does a `CODEX_HOME` that names no
directory, which Codex refuses too. Listing reads no Claude Code or Codex
settings, so a broken or legacy config file does not affect it.

Claude Code sessions live in `projects/<slug>/<id>.jsonl`, where the slug is
the folder's real path in NFC with every character outside `[A-Za-z0-9]`
replaced by `-` (two for a character outside the Basic Multilingual Plane).
Slugs longer than 200 characters get a hash suffix Quip cannot compute, so
Quip searches the existing directories with the same 200-character prefix and
keeps the sessions whose recorded folder matches. Shorter slugs can collide too
(`/w/a-b` and `/w/a/b`), so a folder listing leaves out sessions recorded in a
folder that is neither the listed one nor below it. Titles follow Claude Code's
order: custom title, AI title, last prompt, summary, first prompt. Subagent
transcripts are skipped. Codex threads live in
`sessions/YYYY/MM/DD/rollout-<local time>-<thread id>.jsonl`. Titles come from
`session_index.jsonl`, else the first prompt that is not injected context.
Subagent threads are hidden. Compressed `.jsonl.zst` rollouts are listed from
the file name and the index without being opened, so a folder listing cannot
place them and says how many it left out.

Listing reads at most 64 KiB from each end of a file (256 KiB at the start of a
Codex rollout, extended up to 1 MiB to finish a first line still open there).
To rule out subagent and other-folder threads, a Codex listing first reads each
rollout's first line in growing chunks, up to 1 MiB. One listing reads at most
50,000 first lines and 5,000 heads and tails, and says when that bound rather
than `--limit` stopped it. Listing ignores a cut or half-written line and
deserializes only the fields it shows. It follows a store's `projects/`,
`sessions/` or `archived_sessions/` directory when that is a symlink, but no
symlink below them, and a notice says how many it skipped. Two crates hold
this code with no Tokio, HTTP or clock: `quip-external-session` (formats,
slugs, discovery and scans) and `quip-external-config` (what each CLI would
resolve, through allowlists that never read credential keys; later commands
use it). The CLI calls them through `quip_runtime::interchange_client`.

Tests use synthetic stores. `fixtures/fake-cli/{claude,codex}` are POSIX sh
stand-ins that answer only `claude --version`, `codex --version` and
`codex debug models --bundled`, the only commands of these CLIs Quip may
spawn, plus `claude auth status --json` (explicit checks, and the settling of an Anthropic
profile on disk) and the explicit-only `codex login status`. The fake
`codex login status` prints Codex 0.175's line for `FAKE_CODEX_LOGIN`
(`chatgpt`, `apikey`, `token`, `pat`, `bedrock` or `error`; anything else is
signed out); Quip keeps only its leading phrase. They log their arguments and home to
`$FAKE_CLI_LOG`. The static queries fail unless the home is a fresh, empty
directory, with their own status (95) when it holds a credential or
configuration file. `auth status --json` prints a fixture captured from Claude
Code 2.1.340 (`fixtures/claude-2.1.340`, with its capture method) and fails
unless nonessential traffic is off and no child-session variable is set. Like
the real one, the fake `codex` prints a catalog larger than 64 KiB, which is
why the bundled query may print up to 16 MiB while a version query may print
64 KiB. `fixtures/fake-cli/ant` answers only `ant auth print-credentials
--access-token`, with a sentinel token from `FAKE_ANT_TOKEN_FILE` or
`FAKE_ANT_TOKEN`, or fails with `FAKE_ANT_FAIL` on standard error, and logs
its folder and arguments to `$FAKE_CLI_LOG`. The credential-command tests
(`crates/quip-external-config/tests/credential_commands.rs`,
`crates/quip-models/tests/credential_commands.rs`) run small `/bin/sh`
helpers and these fakes in temporary homes; none runs a real helper, `ant`
or Codex auth command, or reads or refreshes a real token.

The external-provider tests never leave loopback. With
`QUIP_TEST_DENY_EGRESS=1` (set for every CI job), or once a test starts a fake
provider, `quip_models::external::egress` refuses non-loopback URLs before a
request is sent, answers only `localhost` names without DNS, and refuses
redirects that leave loopback; other redirects follow the client's own policy,
so the external provider layer, which follows none, follows none in tests
either. It covers only HTTP clients built through
`egress::guard` and requests passed to `egress::check_request`: the external
provider layer and its test harness. The workspace's other HTTP clients (the
OpenAI-compatible provider, the model downloader, the oMLX and llama.cpp
engines, Linux provisioning and MCP) don't consult it. `FakeAnthropic` and
`FakeResponses` in `crates/quip-models/tests/support` serve scripted Messages
and Responses streams on 127.0.0.1 and capture each request; the Responses
fake's base URL ends in `/v1`, as a Codex provider's does. Credential tests use random sentinels
(`crates/quip-external-config/tests/support/sentinel.rs`) and check every
rendered output, error and captured request for the whole sentinel and its
first and last eight characters.

The Anthropic provider's request goldens are in
`crates/quip-models/tests/fixtures/external/anthropic/`: a synthetic
conversation, one entry per row of the thinking table, the cache settings,
`max_tokens` and betas, and images per tier. A golden compares key order too,
because the request body is what the prompt cache sees. After an intended
change to a request, rewrite them and review the diff:

```sh
QUIP_UPDATE_GOLDENS=1 QUIP_TEST_DENY_EGRESS=1 cargo test -p quip-models --test anthropic_provider --locked
git diff crates/quip-models/tests/fixtures/external/anthropic
```

The Responses provider's goldens in
`crates/quip-models/tests/fixtures/external/responses/` pin the synthetic
conversation (instructions, replayed reasoning, a tool call and its result
with an image, a later system message), one body per combination of effort,
summary, verbosity, cache key and tools, and images in user messages and tool
results:

```sh
QUIP_UPDATE_GOLDENS=1 QUIP_TEST_DENY_EGRESS=1 cargo test -p quip-models --test responses_provider --locked
git diff crates/quip-models/tests/fixtures/external/responses
```

#### Importing a session

```sh
quip session import --from claude --latest --dry-run       # preview the newest session here
quip session import --from claude --session-id ID --yes
quip session import --from codex --session-id THREAD_ID --use-recorded-cwd --yes
quip session import path/to/rollout-….jsonl.zst --yes --json
```

`--from claude|codex` takes one source: `--session-id` (the newest copy of a
Claude session id under `projects/`, or a Codex thread id under `sessions/`
or `archived_sessions/`), `--latest` (the newest session recorded in the
current folder, subagents left out) or a FILE. A FILE without `--from` is
sniffed: a `.zst` name, a first line of type `session_meta` or a rollout file
name is Codex; a first line with a `sessionId`, or a `<uuid>.jsonl` name whose
first line is not a Quip or Pi header, is Claude Code; anything else goes to
the Quip and Pi importers exactly as before, which refuse the options below
that only apply to Claude Code and Codex (exit 2).

The client reads a snapshot of the file up to its last newline (a compressed
rollout whole). A file over 256 MiB is refused before it is read, and one over
1,000,000 lines before anything is sent (exit 3). The chat's folder is
`--cwd`; else the recorded folder when it is the current folder, directly or
through `realpath` (`recorded_match`); else the current folder, with a notice
(`client`). `--use-recorded-cwd` uses the recorded folder
(`recorded_explicit`). It must exist here, and a Claude Code session must be
stored under that folder's slug, or the import stops with "the recorded folder
does not match where the transcript is stored" (exit 3). Only the daemon
reads a compressed rollout, so for one the client inspects again with the
folder the daemon reported. The daemon parses the recorded folder itself and
stops with "The file changed during import; try again." when it differs from
the client's report. No import grants folder trust.

For a Claude Code session the client also uploads the tool-result sidecars
the transcript mentions. Ids come only from each result's `tool_use_id` and
from `tool-results/<id>.txt` basenames in its text, and must be 1 to 128
characters of `[A-Za-z0-9_-]`. Files are opened from the session's own
layout, `<transcript dir>/<session id>/tool-results/<id>.txt`, through
directory handles that do not follow links, and must be regular files with one
link. At most 2,048 files and 64 MiB are read, newest mention first. Files
skipped for being links, not regular files or past the limits are counted in a
notice, and the daemon counts results that name a file that did not arrive as
lossy. The daemon redacts each sidecar as it redacts the history, before
storing it, and counts it with the redactions; bytes that are not UTF-8
become U+FFFD. An attached sidecar becomes a text `Resource` next to its
result.

Everything travels as one bundle over the existing transfer protocol: JSON
header lines framing the raw bytes and a trailing SHA-256, with each file's
own SHA-256 (`quip_external_session::bundle`). No path is uploaded, only the
basename and the SHA-256 of the transcript's canonical path. A bundle whose
digests do not match is refused with "The upload was corrupted; nothing was
imported."

The daemon decodes the bundle, decompresses a `.jsonl.zst` rollout with the
pure-Rust `ruzstd` decoder (every frame, at most 256 MiB, cut at its last
complete line), reads and converts it, and fits it to a new chat at the
daemon's context ceiling: its compaction trigger, its fixed prompt and tool
costs and 8,000 tokens for the first turn. A daemon without inference fits to
a 64 Ki-token chat. `--fill` (0.2 to 0.95, default 0.5) and `--budget-tokens`
set the budget; `--fit none` keeps every imported node in context and leaves
the first turn to native compaction, with a checkpoint that lists only the
prompts before the source's own compaction or before the window, when there
are any. A read-only import gets no checkpoint, so those prompts are not in
the chat: its notices say so and they count as lossy. Before inspecting, the client captures the
environment snapshot the new chat will bind, so the values of its credential
variables are redacted from the history; `--dry-run` captures none and
redacts token shapes only. Lines over 8 MiB are skipped with a notice, and a
session over 75,000 entries or 64 MiB of lines imports its newest whole turns
with a notice and lists the older prompts in the summary.

`InspectForeign` converts once and caches the result on the connection under
a prepared key covering the upload, the bundle digest, the converter version,
the folder, the environment, the fit settings and the destination capacity.
`CommitForeign` reuses it when it names that key and changes none of those;
anything else converts again. Staging belongs to the connection, so a
restarted daemon needs a new upload. Without a TTY an import needs `--yes`
(exit 6), and a declined import discards the snapshot it captured.

The first foreign import migrates the journal to version 12 (after a backup,
as other migrations do); journals that never import one stay at 11. The
import ledger (`foreign_import_sources`, `_revisions`, `_entries` and
`_receipts`) is append-only through triggers, and one transaction writes the
chat, its nodes, both notices, any checkpoint and the ledger rows, 64 rows per
statement. The transaction holds the journal, so an import is capped at
150,000 nodes, which commit in under 2 seconds in an optimized build; the
store's benchmark test checks that, and a coarser limit for unoptimized
builds. Each entry records its source key, parent key, line number and
SHA-256. The same bytes from the same file return the chat that holds them
(`applied: false`), and the preview shows the folder that chat runs in, with a
notice when another folder was asked for, since an existing chat keeps its
folder; a grown or changed session creates a new chat whose notices name the earlier one
(incremental re-import comes later); and a repeated command returns its
receipt. Any structural finding makes the chat read-only, and a turn on a
read-only branch is refused. A call the source never answered has a synthetic
result, so the next turn never runs it. The source is kept locally as a blob
after dropping Claude Code `session-owner` lines and Codex
`session_meta.payload.account_scoped` and `creator_*` fields, and it is never
exported. A Quip export of the chat carries a `foreign_import` record with
metadata only: format, external id, revision, consumed digest and size,
stored digest, converter version, first materialized turn, read-only flag,
entries and checkpoint. A journal that imports the export keeps the records
with the copy, and an export of the copy carries them on; a copy of a
read-only import refuses turns as the original does.

`--json` prints one object:

```json
{"type":"import_result","applied":true,"chat_id":"…",
 "source":{"agent":"claude_code","session_id":"…","file":"….jsonl","status":"new",
           "turns":12,"entries":40,"materialized_from_turn":1,"sidecars":2},
 "cwd":{"path":"/…","source":"recorded_match","recorded":"/…","folder_trusted":false},
 "fit":{"budget_tokens":60620,"estimated_tokens":18311,"counter":"quip_conservative",
        "outcome":{"kind":"verbatim"}},
 "read_only":false,"findings":{"info":3,"lossy":0,"structural":0},"redactions":1,
 "notices":["…"],"resume":["quip","--session","…"]}
```

A dry run adds `"dry_run": true`, never applies, and names a chat only when
the same bytes were imported before. `status` is `new`, `unchanged` or
`earlier_import_exists`. Exit codes: 3 when the import is refused, 6 when a
choice is needed, 7 when the store, session or file is not found.

#### Exporting a session

```sh
quip session export CHAT --to claude --dry-run          # plan without writing
quip session export CHAT --to claude --yes
quip session export CHAT --to codex --fill 0.8 --yes --json
quip session export CHAT --to codex --codex-provider ID --node NODE --yes
```

`--to claude|codex` writes the chat's active branch, or the branch ending at
`--node`, as a new Claude Code session or Codex thread, and prints the command
that resumes it and the folder to run it in. It never appends to or replaces
an existing file. A destination path and `--format` belong to the HTML and
JSONL export and cannot be combined with `--to`.

The client resolves the target in-process, as a `claude` or `codex` started in
the current folder would see it; the session is recorded in that folder.

- **Claude Code.** The store is `$CLAUDE_CONFIG_DIR` or `~/.claude` (missing:
  exit 7). The model is `--model`, else `ANTHROPIC_MODEL` from the effective
  environment (the process environment with the user and managed settings'
  `env` applied), else the highest settings layer's `model`, else
  `ANTHROPIC_DEFAULT_MODEL`, else `default`, with aliases resolved. The
  working window is 400K for 1M models and the context otherwise;
  `CLAUDE_CODE_DISABLE_1M_CONTEXT=1` caps the context at 200K and
  `CLAUDE_CODE_AUTO_COMPACT_WINDOW` or `autoCompactWindow` replaces the
  working window, capped at the context. The capacity is the compaction
  threshold (working window less 33,000) less 30,000 tokens of Claude Code's
  own context and 16,000 for the first turn: at the default fill a 1M model
  gets a budget of 160,500 tokens, a 200K model (or `DISABLE_1M`) 60,500, and
  `CLAUDE_CODE_AUTO_COMPACT_WINDOW=1000000` 460,500. Project
  `.claude/settings*.json` files are not read yet, and a notice says so when
  they set `env`, `model` or `autoCompactWindow`. `version` comes from
  `claude --version` and the git branch from the repository's `HEAD` file
  (git is not run; a detached head records none). The file goes into
  `projects/<slug>/`, titled `Quip: ` and the chat's name: an unnamed chat
  goes by its first request, as its picker row does, else `Untitled chat`,
  redacted, on one line and at most 120 characters, the name the note and a
  Codex thread's first line also use. For a slug over 200 characters it goes
  into the hashed directory that already holds a session recorded in this
  folder, else into `<state>/interchange/claude-sessions/`, and the resume
  command names its absolute path. `message.model` is written only with
  `--model`, without a `claude/` or `codex/` prefix.
- **Codex.** The home is `$CODEX_HOME` (which must exist, exit 7) or
  `~/.codex`. A top-level `profile =` key in the system, user or managed
  layer exits 3 with the shared guidance, because Codex refuses to start with
  it. The provider is the one Codex resolves now: a `requirements.toml` pin,
  else the highest non-project layer's `model_provider`, else `openai`. It
  must be a built-in id or have a `[model_providers.<id>]` table, or the
  export exits 3, since Codex would refuse to resume the thread.
  `--codex-provider` accepts only configured ids and never one against a
  requirements or managed-config pin (exit 3). When the newest 20 interactive
  threads (`source` cli or vscode, Quip's own exports left out) written after
  the configuration last changed use another provider, a warning names it and
  the flag that selects it; the computed provider is still stamped. The model
  is `--model`, else `model` from the layers, else Codex's catalog default;
  when the default depends on the login type, the one with the smaller window
  sizes the export. The catalog is `model_catalog_json`, else
  `models_cache.json` written by the same `codex --version`, else
  `codex debug models --bundled`, else a 272,000-token window at 95% with a
  notice. The window follows Codex's formula, and the capacity is its working
  limit less 16,000 tokens of scaffold and 16,000 for the first turn: a 272K
  model gives 244,800 and a budget of 106,400 at the default fill. An export
  holds at most 4,000 response items (Codex's cap is 16,320), and its turns
  at most 3,935: the planner keeps 64 free and the note turn takes one.
  `cli_version` is `codex --version`, or `0.0.0` when Codex is absent. The
  file goes into
  `sessions/YYYY/MM/DD/`, dated in the local time zone, read before the CLI
  starts any thread.

Only `claude --version`, `codex --version` and `codex debug models --bundled`
run, each with a fresh, empty, owner-only home that is deleted afterwards.

The daemon's `ExportExternal` reads the branch from a snapshot, so a running
turn is not blocked. When a run is on the exported head and the branch ends
with an assistant step whose tool calls are not all answered, followed by
nothing but their results, that step is left out with a notice. A call
settled by anything after it (a newer prompt, a note, or the interruption
Quip records for a tool whose effect is uncertain) stays, shown without a
result.
Ephemeral chats, empty chats and targets with fewer than 8,192 usable tokens
are refused (exit 3; the message names the window). The chat's snapshot
supplies the known secret values, which are redacted with token shapes before
anything is clipped. Where a stored text's preview, such as the first 16 KiB
of a long tool output, stops short of the stored text, a tail that may be a
secret cut in two (at least four characters of a known value's start, or a
token shape's start) is redacted as well. The plan is the importer's planner
with the target's counter and item cap; nothing is journaled.

- **Shapes.** When the whole branch fits as recorded, or with long outputs and
  messages shortened, and it has no earlier checkpoint, the note opens the
  first request. Otherwise a Claude Code session opens with a
  `compact_boundary` and its summary (the note and the extractive summary
  block), and a Codex thread with a `quip-note` turn whose prompt is the note
  and the summary block, so Codex counts one more turn than the export reports.
  The note says the conversation continues from a Quip chat, which turns are
  shown, how to get the full chat, and when a running step was left out. It
  never tells the model to treat the history as established. When a process
  of the chat itself asked for the export (its `QUIP_SESSION_ID` names the
  chat) and a running step was left out, that step is the export, so the
  document ends with a reply from Quip: the chat was exported here in answer
  to the request above, the request is complete, and the agent should wait
  for the user's next message. Without it, the request for the export would
  be the last, unanswered message, and the resumed agent could export again. Requests in a
  row (a note before a prompt, or prompt-only turns) become one request in
  both agents, and a turn shown without its request continues the one before.
- **Tools as text.** A call is `[tool: name] key=value, …` (each value at most
  300 characters) followed by `[result]`, `[error]` or `[no result
  recorded]` and the output in a `tool-output` fence one backtick longer than
  any run in it (at least three). Long outputs keep a head and a tail of at
  most 600 characters around `[… N chars elided …]`; a turn shows at most 80
  calls in full (24 for a tightened request), the first 16 (8) and the
  newest, with `… N more tool calls not shown (bash ×19, edit ×2) …`. A
  turn shown without its tool activity ends with `[N tool calls already ran
  in Quip, not shown (bash ×2)]`; a latest request shortened to its text
  alone keeps that line, or `[This request was answered in Quip; the reply is
  not shown]`, so the agent does not do it again.
  Thinking is dropped. Images in a request or a tool output become `[image
  not exported]`, stored content (a resource such as a full tool output or
  an imported PDF) becomes `[stored content: <description>, N bytes, not
  exported]` and a loaded skill `[skill: <name>, not exported]`; the report
  counts them in `images_omitted` and `stored_omitted`.
- **Identity.** The Claude session id is a UUIDv4 from
  `sha256("claude-session" ‖ command id)` and line ids hash
  `sha256("claude-line" ‖ command id)`; the Codex thread id is a UUIDv7 of the
  creation time with bits from `sha256("codex-thread" ‖ command id)`. Line
  times are the request's creation time plus one millisecond per line. A
  repeated command therefore renders the same bytes, and a dry run reports the
  fit the export writes.
- **Writing.** The bytes are staged on the connection; the client reads them,
  checks their SHA-256, creates missing folders (0700) and calls
  `quip_external_session::fs::create_new`. It writes `.<name>.quip-tmp` with
  `O_CREAT|O_EXCL|O_NOFOLLOW` at 0600, fsyncs it, renames it without
  replacement (falling back to `link` and `unlink` where the file system
  lacks that), and fsyncs the folder. An identical file already there counts
  as written (`"written": false`); other bytes under the name fail with exit 1
  and are left alone; the temporary file never outlives a failure.

The writers (`quip_external_session::{claude,codex}::write`) are library
APIs: pure functions of a header and typed entries that validate before
returning bytes (alternation, tool results answering the previous calls in
order, id patterns, a summary only after its boundary) and report failures by
entry index without content. The Claude writer covers text, images, tool use
and results, signed and redacted thinking and the compact pair; the Codex
writer covers prompts, assistant text, function calls and their outputs, in
Codex's legacy item shapes. For the claude-session model transport the Claude
writer also writes the attachment lines that open a session (environment,
model and date context, each with a non-empty `rendered` text, refused after
the first message), can write a one-text user entry or tool result as a
one-block list (`SingleText::Block`) so the file holds what the request held,
and returns every entry's line uuid for `--resume-session-at`. It refuses an
empty or blank text block anywhere, a tool result's included, an assistant
entry that holds only thinking (Claude Code drops that turn and merges the user
entries around it), and thinking without its signature or redacted thinking
without its data. It caps no line: a 28 MB line is written whole. Exports use
none of this.

`--json` prints one object:

```json
{"type":"export_result","target":"codex","chat_id":"…","head":"…",
 "external_session_id":"…","file":"rollout-2026-12-09T09-00-00-….jsonl",
 "path":"/…/.codex/sessions/2026/12/09/rollout-….jsonl","written":true,
 "capacity":{"limit_tokens":244800,"usable_tokens":212800,"source":"catalog",
             "model":"…","model_source":"default","window":{"…":"…"}},
 "fit":{"plan":"tiered","budget_tokens":106400,"estimated_tokens":101950,
        "counter":"open_ai_estimate","turns":82,"verbatim_turns":22,
        "condensed_turns":60,"summarized_turns":0,"items":1210,
        "over_budget":false,"condensed":true,"summary":{"kind":"none"}},
 "provider":{"id":"…","source":"user_config","configured":true,
             "recent_threads_checked":20,"recent_threads_agree":true,
             "recent_threads_provider":null},
 "warnings":[],"notices":[],"redactions":1,"images_omitted":0,
 "stored_omitted":0,"thinking_omitted":0,"in_flight_excluded":false,
 "length":51234,"sha256":"…","resume":["codex","resume","…"],
 "resume_cwd":"/…"}
```

`fit.over_budget` is true when the latest request alone did not fit and was
clipped, or when the rendered estimate ends up over the budget anyway; the
notices say which. A dry run prints the same object with `"dry_run": true`,
no `path` and a null `resume`. Without a TTY an export needs `--yes` (exit
6). Exit codes: 1 when another file has the export's name, 3 when the target
is unusable or the daemon refuses, 7 when the store or chat is not found.
Quip never runs the resume command; trying it is up to you.

#### Reading, converting and fitting transcripts

`quip session import --from` and `quip session export --to` use these
libraries.

**Readers** (`quip_external_session::{claude,codex}::read`) take a
transcript's bytes and return the conversation the other tool would resume.
Lines that are not JSON objects, are over 8 MiB or have an unknown type are
skipped and counted, an unparsable last line without a newline is counted as a
live writer's partial line, and more than 1,000,000 lines is refused. Each
reader takes two passes: the first reads only what classifies a line and never
deserializes account fields, `base_instructions` or tool output; the second
parses the lines that are kept. Every kept item carries its source line numbers
and their SHA-256. The newest whole turns that fit 75,000 entries and 64 MiB
are kept; older turns become index lines.

- Claude Code: the head is the last-written leaf that is not a sidechain,
  team or `isMeta` entry, with `last-prompt.leafUuid` breaking a tie between
  leaves written in the same millisecond. Attachments, progress, `isMeta`
  users and system entries other than the compact boundary are spliced out.
  Assistant entries sharing `message.id` merge into one message, and the
  results of parallel calls, which fork the tree, are placed after it in call
  order. The latest compact boundary on the branch cuts history: its summary
  becomes the prior summary and the prompts before it, reached through
  `logicalParentUuid`, become index lines. Merge siblings and result forks do
  not count as other branches. A file whose first chain line is a sidechain is
  a subagent transcript; `Agent` and `Task` calls are counted, and their
  transcripts are not read.
- Codex: turns run from `task_started` to `task_complete` (or the `turn_*`
  aliases). User messages starting with an injected-context prefix or a
  transfer marker, messages with any text item that Codex 0.175 treats as a
  contextual fragment (AGENTS.md instructions, environment and `<external_*>`
  context, user shell commands, subagent and message board notifications,
  skills, aborted-turn notes, internal model context, recommended plugins,
  hook prompts and three legacy warnings, each matched by its start and end
  markers), compaction summaries recorded as user messages, and developer and
  system messages are spliced out; a goal auto-continue is kept as a
  `codex.goal_continue` custom message. `thread_rolled_back` drops the newest
  N user turns and everything after them, counting turns as Codex does: a
  user message that is not contextual and not a compaction summary, an agent
  message (or an older `inter_agent_communication` record), or an assistant
  message that is inter-agent mail in JSON starts one; realtime end-of-call
  input does not. Inter-agent mail reads as an agent message. A genuine
  prompt is marked confirmed by an `item_completed` `UserMessage`, else a
  legacy `user_message`, with the same text ignoring whitespace in the same or
  a neighbouring turn; a file with
  neither falls back to the prefix filter alone, and a mismatch is counted
  without dropping the prompt. The latest `compacted` record whose summary is
  readable (its `message`, else a summary message in `replacement_history`,
  without Codex's preamble) cuts history; a thread that starts from a
  checkpoint also indexes the prompts that checkpoint retains. Encrypted-only
  compactions are ignored, so the raw history before them stays. Only a turn's
  last `token_count` is kept. When a thread has several `_<rollout id>`
  files, `codex::filename::newest_rewrite` picks the newest by name;
  discovery does not call it yet.

**Conversion** (`quip_agent::interchange::import`) turns a read transcript into
prepared nodes for an import transaction: a start notice, the source's summary
as a `Compaction` node when there is one, the history, and an end notice. Both
notices are `CustomMessage` nodes of kind `quip.import_boundary`; the start
notice names the file by basename and a short hash, says the content is
untrusted and that its tool calls ran in the other tool and will not run in
Quip. Call ids become `imp_<id>`, or `imp_h<16 hex>` when unsafe, and a repeated
id gets a `-2`, `-3` suffix (`#` is not valid in Claude tool ids). Every call
gets exactly one result: a missing one gets a synthetic result saying Quip did
not run it, and a result with no pending call becomes assistant text after its
group. Tool output over 16 KiB or 2,000 lines keeps a head and a tail of at most
600 bytes inline, with the full text in a `Resource` blob. A tool-call argument
string over 64 KiB keeps a head and tail within 16 KiB the same way, with its
full value in a `Resource` next to the call, and counts as lossy. When the
calls of one message are still too large for a journal record together, their
longest strings are cut to 2 KiB the same way until the message fits. A title
is cut to 1,024 bytes. The daemon then runs the import transaction's own checks
on the prepared nodes and fields, so what it would refuse, such as a thinking
block too large for one record, is refused by the inspection before anything
is confirmed. Harness text,
empty and redacted thinking are dropped and counted; images are admitted by
signature and size as for Pi imports, and a rejected one leaves a placeholder.
Codex tool namespaces go into the entry's provenance, never the tool name, and
a call recorded without a name is named `unnamed_tool`. The prepared nodes are
checked with the native projector, and any issue makes the import read-only.
The notice's file name is the basename when it is 1 to 120 characters of
`[A-Za-z0-9._-]`, else `file-<12 hex of its SHA-256>`.

**Keep rule.** When native compaction or a fit checkpoint covers a start
notice, the notice is copied verbatim to the top of the checkpoint summary
under `## Imported history notice`, outside the model-written part. When it
also covers the end notice, `[End of imported history]` is carried at the
bottom of the summary. The summarizer sees the earlier summary without those
parts, so repeated compaction neither drops nor rewrites them. Only text that
is exactly what Quip generates counts as a notice: a start notice must parse
and regenerate to the same text, and an end notice at the bottom counts only
under a kept start notice. A summary line that starts like a notice gets a
backslash in front, a Pi custom message of the boundary kind becomes
`foreign:quip.import_boundary`, and a copied chat keeps only genuine notices
(single-text messages in the exact template) under that kind.

**Secrets** (`quip_secrets::KnownSecrets`, also `quip_agent::secrets`).
Imported nodes and the prepared import's title, source summary, goals and
indexed prompts are redacted, and so is the transcript text of a listing
row. Values of environment
variables whose name has a `KEY`, `APIKEY`, `TOKEN`, `SECRET`, `PASSWORD`,
`PASSWD`, `CREDENTIAL(S)` or `PAT` segment, or is one of the known credential
names, are replaced wherever they occur with `<redacted:NAME>`; values under 8
characters and paths are skipped. API keys, GitHub and Slack tokens, AWS key
ids, JWTs and private key blocks become `<redacted>` in all text. Bearer tokens
and `key = value` pairs are redacted only in text Quip generates. Other
secrets pass through.

**Counting** (`quip_agent::context::counters`). Every counter starts from the
bytes the executor's estimate renders. `QuipConservative` is that estimate
(`bytes + ceil(bytes / 8)` per message); `ClaudeEstimate` and `OpenAiEstimate`
are `ceil(bytes × 11 / 28)` and `ceil(bytes × 11 / 30)` plus 8 tokens per
message and 24 per tool call or result. `QuipExact` plans with the
conservative estimate; checking the plan with the engine's tokenizer is not
wired yet.

**Fitting.** Both directions plan over turns (`interchange::ir`), each
opened by a genuine request. What comes before the first request forms a turn
of its own only when the model reads it, such as a reply or a note; the model
and effort a Codex rollout records before each prompt open no turn, so turn
numbers and counts match the source's requests. A destination's budget is
`min(usable, --budget-tokens or floor(usable × fill))`, where
`usable = limit − overhead − first turn` and the destination is too small
below 8,192 usable tokens. A local chat's default
capacity is its compaction trigger under its context ceiling, its fixed prompt
and tool costs, and 8,000 tokens for the first turn: a 184,320-token ceiling
gives a 138,240-token trigger and, with 9,000 tokens of overhead, a budget of
60,620. The planner (`interchange::plan`) keeps the newest turn at the best
tier that fits beside a summary reservation of `clamp(budget / 5, 2,000,
24,000)`, squeezing the summary when only the bare request fits and clipping
the request (over budget) when it does not fit beside 2,000 tokens. The room
left is split 60/40 into independent pools for older turns in full and older
turns without tool activity; everything older goes into the summary's index.
An item cap demotes full turns, then elides conversation turns, keeping 64
items free, and the untiered plans keep the same 64 free. Budgets are clamped
to 2^40 tokens and every sum saturates. The planner also charges an
untiered overhead (messages outside every turn) and a tiered overhead (the
checkpoint's fixed parts) against the budget. For a contiguous destination,
where every node from the first kept one to the head stays, older turns are
shown in full only beside an anchor shown in full; a shortened anchor leaves
all the room to the conversation tier.

For a Quip chat (`interchange::fit`) the plan becomes one checkpoint under the
end notice: the start notice, a line saying which turns are shown, the
extractive summary block, the conversation tier under `## Recent conversation
(tool activity omitted)`, and the latest request under `## Latest request
(verbatim)` when it is not kept as a node. The request is copied whole, its
blob-stored parts loaded (up to three bytes per budget token, then marked as
elided), with a note when it had images; conversation-tier turns say how many
images they leave out. When the fit keeps no node, the end notice is carried
at the bottom of the checkpoint. The reported estimate is what the context
holds once the checkpoint is appended, and a fit over budget says so. Imported
text in the checkpoint is quoted: `<quip-transfer-summary` and
`</quip-transfer-summary` are escaped as `<\quip-transfer-summary` and
`<\/quip-transfer-summary` in any letter case, and a line starting with `#`,
`[Imported history notice]` or `[End of imported history]` gets a backslash
in front.

The summary block (`interchange::extractive`) is wrapped in
`<quip-transfer-summary>` and prefaced as a record, not instructions. It holds
the source's earlier summary (at most 35%), goals and the first request, an
index line per elided request (`YYYY-MM-DD HH:MM — first line`, short replies
folded), files and commands (at most 10%), the last reply before the shown
turns, tool error counts and where the full history is. Goals and the first
request take at most 15%, each line shortened to fit and the rest counted.
Parts that do not fit are dropped from the end, and a budget too small for the
bare wrapper is reported. When the index does not fit, its lines shorten from
180 to 120, 80 and 40 characters, then collapse to one line per day, then the
oldest days are dropped.

The transfer work is built to the adopted defaults D-1 to D-12 listed in the
[user guide](interchange.md#defaults-adopted-for-this-slice), each reversible
until the design's open decisions are made.

The reader fixtures in `fixtures/interchange/{claude,codex}` are synthetic.
Each `*.input.jsonl` has an `*.expected.json` digest; after a deliberate change,
rerun the reader tests with `QUIP_BLESS_FIXTURES=1` and review the diff. An
ignored test reads files listed in `QUIP_INTERCHANGE_SMOKE` with both readers
and prints counts only. A seeded fuzzer builds structured Claude Code and
Codex transcripts (random uuid links and flags, every block kind, small tool
id pools, harness context, mail, compactions and rollbacks) and checks that
each imports cleanly and fits within its estimate.

The end-to-end tests run the real `quip` binary with temporary homes, a
private daemon whose model endpoint is unreachable, and the fake CLIs first on
`PATH`. In `quip-cli/tests`, `interchange.rs` covers listing and the long
help, `foreign_import.rs` imports and `external_export.rs` exports.
`skill_transfer.rs` takes the `quip` commands out of the `SKILL.md` the
daemon wrote, runs them through `sh` as written, and checks the JSON fields
the skill reports and exit codes 0, 3, 6 and 7. It then has a fake
chat-completions endpoint play a model that follows the skill: a chat whose
daemon was started with `--state-dir` and `--config-dir`, beside another
daemon at the default directories, imports a session and exports itself
through its `bash` tool. The import must reach the chat's own daemon, and the
written export must end with the reply that says the export was made there.
`chat_environment.rs` checks `QUIP_SESSION_ID` in a `bash` tool call and a
user shell command.

#### Exit codes

`quip-cli/src/exit.rs` holds one table for every command:

| Code | Meaning |
| --- | --- |
| 0 | Done. |
| 1 | An error, with a message on stderr (for an export, another file with the same name). |
| 2 | Usage error; in print mode, the run paused. |
| 3 | Blocked or unusable: the daemon refused, a limit was hit, or the target cannot be used. |
| 4, 5 | Print mode only: interrupted, cancelled. |
| 6 | A choice is needed and there is no terminal or `--yes`. |
| 7 | Not found: an external store, a session id, a chat or a file. |
| 8 | A provider endpoint or the daemon is unreachable (`quip provider check`). |
| 9 | A provider rejected the credentials (`quip provider check`). |
| 130 | This client received Ctrl-C. |

The [user guide](interchange.md#exit-codes) maps them to the three transfer
commands.

#### Offline resume gates

`quip-cli/tests/resume_gates.rs` checks that the real CLIs resume Quip's
exports. Each gate runs only when its variable names the binary, and otherwise
passes after printing that it skipped:

```sh
QUIP_TEST_CLAUDE_BIN=$(command -v claude) QUIP_TEST_CODEX_BIN=$(command -v codex) \
  cargo test -p quip-cli --test resume_gates
```

Each gate works in one temporary root under `/tmp`. `HOME`, `TMPDIR`,
`XDG_CONFIG_HOME`, `XDG_CACHE_HOME`, `XDG_DATA_HOME`, `XDG_STATE_HOME`,
`XDG_RUNTIME_DIR`, `CLAUDE_CONFIG_DIR` and `CODEX_HOME` all point inside it,
and nothing else from the caller's environment is passed on. Quip's daemon and
CLI run first, with the fake CLIs, to import synthetic Claude Code sessions
and export them. Then the test binary runs itself again inside a sandbox
(`gate_inner`): `sandbox-exec` on macOS with a profile that allows network
traffic only on loopback, Unix-socket connects and file writes only inside
the root (and `/dev`), and no lookup of the keychain services (the file
keychains' `com.apple.SecurityServer`, every `com.apple.securityd*` name of
the data-protection keychain, and the security agent); on Linux, `bwrap` with new
namespaces (loopback only), the system folders read-only, an empty `/tmp` and
only the root and the binaries' folders bound in. A gate whose variable is set
fails when neither sandbox works. Inside, the test serves a fake Anthropic
Messages or OpenAI Responses endpoint on `127.0.0.1`, runs the CLI against it
with a dummy key, and writes what it saw into the root. The real CLIs never
run outside the sandbox and never see an auth file; the test checks that no
`auth.json` or `.credentials.json` appears in the root.

- **Claude Code** (V-7). Four sessions resume with `claude -p --resume <path>
  "<question>" --tools "" --max-turns 1 --output-format json
  --strict-mcp-config`, `ANTHROPIC_BASE_URL` at the fake endpoint and
  `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`: a verbatim export whose source
  had a thinking block, a compacted export whose summary holds a codeword from
  the first prompt, an export of parallel tool calls whose output holds a code
  fence, and a session rendered through `claude::write` with structured
  `tool_use` and `tool_result` blocks. The one Messages request of each run
  must hold the file's texts in order and the question last, user and
  assistant turns alternating (Claude Code's own `system` turns aside), no
  thinking block, the codeword for the compacted export, the fenced output
  intact, and the structured call followed by its result. Each file must
  still start with the bytes Quip wrote.
- **Codex** (V-8). `config.toml` defines a provider `quipgate` with
  `wire_api = "responses"`, a dummy `env_key` and the fake endpoint as
  `base_url`. A condensed export is listed by a private `codex app-server` on
  stdio (`thread/list` filtered by that provider), read, resumed, and given a
  turn; the one Responses request must hold the note turn, the exported
  prompts and replies in order, and the new prompt last. A copy stamped with
  an unconfigured provider must fail to resume with
  `modelProviderNotConfigured`, and an export written without `codex` on
  `PATH` (`cli_version` `0.0.0`) must resume.

`the_gate_sandbox_keeps_to_loopback_and_the_temporary_root` runs on every
machine with a working sandbox: from inside, loopback TCP and a Unix socket in
the root work, while a Unix socket and a write outside the root are refused.
Each network and keychain check is one that an unsandboxed process would
pass. On macOS a connection to a non-loopback address must fail with
`PermissionDenied` (the sandbox's refusal, not a missing route), and a
bootstrap lookup of `com.apple.SecurityServer`, `com.apple.securityd.xpc`,
`com.apple.securityd.general` and `com.apple.security.agent` must find
nothing, while `com.apple.trustd` resolves inside and the same lookups run
outside the sandbox find `com.apple.SecurityServer`. On Linux the sandbox
must have a network namespace other than the test's, whose IPv4 and IPv6
routes all use `lo`.
`gates_skip_cleanly_without_their_binaries` runs both gates without their
variables and checks that they pass and say they skipped. On Linux only the
sandbox check has run so far, for an unprivileged user in a Debian container.

Per D-9 nothing resumes a session in your own Claude Code or Codex setup. The
[user guide](interchange.md#seeing-the-result-yourself) describes the check
you can run yourself after a real export.

### Claude models in chats

With `[providers.claude] enabled` set to `"on"` or `"auto"`, each chat also
lists the Claude models the user's Claude Code configuration would use. The
setting ships `"off"` until the live gate passes.

```toml
[providers.claude]
enabled = "on"                   # auto | on | off (default off)
honor_claude_code_env = true     # Claude Code's model knobs, such as CLAUDE_CODE_EFFORT_LEVEL
thinking_display = "summarized"  # summarized | omitted
cache_ttl = "5m"                 # 5m | 1h; CLAUDE_CODE_PROMPT_CACHE_TTL wins when honoured
# default_context = 200000       # at least 49384; unset: 400K for 1M models, else CLAUDE_CODE_AUTO_COMPACT_WINDOW
models = []                      # extra wire ids to list
max_concurrent_requests = 4
```

- **Per chat.** A chat resolves from its own captured environment and
  working directory, as a `claude` started there would. The direct Messages
  API path takes an API key, a bearer token, a gateway, `apiKeyHelper` or an
  Anthropic profile's `ant` token; a claude.ai login or
  `CLAUDE_CODE_OAUTH_TOKEN` goes through the Claude-session transport
  (below).
  Resolutions are cached by snapshot, directory and settings generation for
  at most 15 seconds, so an edited Claude Code settings file applies within
  that, and a saved Quip setting at the chat's next model request.
- **Credential commands.** `apiKeyHelper` from the managed or user settings
  (managed wins) fills each header slot that `ANTHROPIC_AUTH_TOKEN` and
  `ANTHROPIC_API_KEY` leave empty, as Claude Code does. With both slots
  empty, an Anthropic profile (`ANTHROPIC_PROFILE`, a complete set of
  federation variables, or the active or default profile under
  `ANTHROPIC_CONFIG_DIR`, else `~/.config/anthropic`) takes a bearer token
  from `ant auth print-credentials --access-token` and sends it to the
  profile's own `base_url` unless `ANTHROPIC_BASE_URL` is set; without `ant`
  in an absolute `PATH` entry the chat is `claude.ant_missing`. Claude Code
  puts its claude.ai login ahead of a profile on disk (but not of
  `ANTHROPIC_PROFILE` or federation), so for one of those Quip runs `claude
  auth status --json` first: the daemon keeps the answer for ten minutes per
  binary, config dir and environment (30 seconds after a failure), and
  `quip provider show`, `check` and the model flags ask it each time. A
  claude.ai login gives `claude.subscription`, a key Claude Code keeps gives
  `claude.keychain_key`, any other answer or no `claude` on `PATH` uses the
  profile, and no answer gives `claude.profile_unconfirmed`. Listing,
  resolving and `quip provider show` run neither credential command; a
  chat's request, and the reachability check of `quip provider check` and
  the doctor, do. A helper
  runs as `/bin/sh -c <helper>` from `$HOME`, never from the chat's folder
  (`claude.command_no_home` without an absolute `HOME`), and one whose first
  word is a relative path such as `./get-key` is refused
  (`claude.helper_relative`). Each run gets the chat's environment with the
  settings `env` values Quip reads (credential, endpoint and model
  variables and `CLAUDE_CODE_API_KEY_HELPER_TTL_MS`), `PATH` without empty,
  `.` or relative entries, no standard input and its own process group,
  which the timeout kills whole: 60 seconds for a helper, 30 for `ant`. A
  helper still running after 10 seconds writes "quip: waiting for
  apiKeyHelper in user settings to print a credential" to the daemon log, or
  to standard error in `quip provider check` and the doctor. A command runs
  before a request's deadline starts, so a slow one is never reported as the
  host not answering, and one past its own timeout fails as that command.
  The trimmed standard output, at most 64 KiB, is the credential and stays
  in memory. It is reused for 5 minutes (a helper's
  `CLAUDE_CODE_API_KEY_HELPER_TTL_MS` overrides that) or until a JWT's `exp`;
  concurrent requests share one run; and a 401, or a 403 for a helper, runs
  the command again and sends the request once more. Each new value meets
  the subscription-token guard before it is sent. A helper that fails three
  runs in a row, or `ant` once, fails the request with `Authentication`,
  the guidance (`claude.helper_failed`, `claude.ant_failed`) and one line of
  its standard error, scrubbed and cut to 512 bytes; the next message runs
  it again.
- **Rows.** Claude models are `claude/<wire id>` with `display_id` set to
  the wire id, the badge `Claude`, efforts instead of thinking levels, and
  their own context choices: a 1M model offers 200K, 400K (the default) and
  1M. `ChatModelChange::Effort` and `Context` set the chat's effort and
  per-model ceiling (`context_by_model`); a model switch clears an effort the
  new model lacks. `--thinking` and `:<level>` reach efforts through Pi's
  clamp.
- **Routes.** A Claude request takes a permit from the provider's own
  semaphore (`max_concurrent_requests`), not local admission. It compacts at
  Claude Code's threshold, the ceiling less 33,000 tokens, while keeping
  Quip's output reserve (`CompactionPolicy::for_external`). No Claude
  ceiling is below 49,384 tokens, Quip's smallest ceiling plus that
  33,000: a smaller `default_context` is refused, and a smaller
  `CLAUDE_CODE_AUTO_COMPACT_WINDOW` or `autoCompactWindow` is raised to it.
  A ceiling whose trigger cannot hold the system prompt and tool schemas
  blocks the chat and names the smallest larger choice that can, as a local
  ceiling does. Its estimate is
  the previous reply's usage plus a Claude counter over newer messages while
  the prefix is unchanged; otherwise Quip counts with `count_tokens` where the
  endpoint answers it, else with the counter. A failed count falls back to
  the estimate, except that a count that finds the request over the window
  compacts before any request is sent. Messages record the internal
  id. A chat whose saved Claude model its configuration no longer serves
  blocks with `provider_unavailable: <code>` and the guidance; it is never
  sent to a local model.
- **Redaction.** Every tool result and `!` command output is journaled with
  the chat's credential values replaced by `<redacted:NAME>`: secrets in its
  snapshot and every credential in the env blocks of Claude Code's settings
  files, whether Claude is on or off and whether Quip sends, refuses or never
  uses the credential. URL passwords, credential query values and custom
  headers that carry a credential count; a routing header such as
  `x-portkey-provider` does not, since tool output can hold a file the model
  edits next. A credential added to the settings during a run is redacted
  from then on. The daemon keeps the last four values each credential
  command printed, so a value is redacted (`<redacted:apiKeyHelper>`,
  `<redacted:ant>`) after the command has printed a newer one. Full raw
  output saved as a blob is kept as captured; reading it back goes through
  the same redaction.
- **Children.** A child that `agent_spawn` starts without naming a model
  runs on its parent's selected model, with the parent's thinking, effort
  and ceiling for it, written as the child's own model settings when it is
  registered. Naming the daemon's model runs the child on that model. The
  agent record's `model` stays the daemon's model string, which the
  scheduler checks at claim; the child-models design replaces both.
- **Goals.** `quip goal create`, `queue`, `replace` and `status` print
  "Goal runs on Claude claude-opus-5-5 (metered API usage)" on standard error
  when the chat's model is a metered or gateway-billed external model.

- **In the terminal.** `/model` lists the rows with the `[Claude]` badge
  (or `[Codex]`, followed by "untested" for an untested Codex model) and
  names the endpoint host on the name line ("Model Name: Claude Opus
  5.5 via llm-gateway.example.com"). The Effort and Context rows follow the
  highlighted model: a Claude row lists its efforts (`low` to `max`) and its
  own ceilings, and a 1M model reads `200K ─ ●400K (Recommended) ─ 1M`, so
  1M is one Right away. Home selects the default. Choosing the default
  saves `Context(None)`, any other choice `Context(Some(tokens))`, and an
  effort `Effort(Some(id))`. Shift+Tab and `/effort LEVEL` walk and name the
  model's efforts. When an enabled provider is unusable it lists no rows and
  the panel ends with one dim line, "Claude unavailable: <guidance> Run
  `quip provider check claude`." With more than one provider listed, the
  footer shows the provider before the model: `(Claude) claude-opus-5-5 •
  medium`. While a daemon retry waits, the working row reads Pi's
  "Retrying (1/3) in 5s... (escape to cancel)", and a retry that fails adds
  Pi's "Error: Retry failed after 3 attempts: <error>" to the transcript.
  The daemon does not retry yet, so neither appears until retries are on.

The runtime tests in `crates/quip-runtime/tests/turn_execution/claude.rs` run
these paths against `FakeAnthropic` with sentinel credentials.

#### Claude-session steps

The claude-session transport runs each model step as one `claude -p`
resuming a temporary session file; "The Claude-session transport" below says
what routes to it. It is
`quip_models::wire::claude_session`, and `ModelProvider::ClaudeSession`
(`ClaudeSessionProvider`) drives it. Everything lives under
`$QUIP_STATE/claude-session/`, created owner-only:

```text
cwd/                          the neutral working directory, empty
config/                       the isolated profile's CLAUDE_CONFIG_DIR
calibration/<version>-<identity>.json
                              one record per Claude Code binary, 0600,
                              the newest two per binary path
run/<instance>.lock           locked while its daemon lives
run/<instance>/step-<uuidv7>/ s/<session id>.jsonl, system.txt, overlay.json,
                              pid, debug.log
run/<instance>/calibration-<uuidv7>/{home,config}
```

Each step also gets a scratch directory, `/tmp/quip-cs-<uid>/<instance>/<n>/`
(`/private/tmp` on macOS), as its `CLAUDE_CODE_TMPDIR` and `XDG_RUNTIME_DIR`.
Claude Code binds a messaging socket at `$XDG_RUNTIME_DIR/cc-socks/<pid>.sock`
when that variable is set, else under `CLAUDE_CODE_TMPDIR`, and falls back to
the shared `/tmp/cc-socks-<uid>/` when the path is longer than a socket path
can be (103 bytes on macOS, 107 on Linux). A step directory under a long home
is too long, and a socket in a shared directory outlives a killed step, so the
scratch is short and Quip's own. Its directories are owner-only and must be
owned by Quip's user; a missing root or instance directory is made again, and
a step whose socket path would not fit is refused before anything starts. The
scratch goes with its step, the instance's with the instance, and the root
when it is empty.

A step's command line is the design's fixed flag set with paths into its
directory, the `--resume-session-at` uuid and the model id; the system prompt,
the settings overlay and the session are files, so nothing secret or large is
on it. With `audit = "debug-log"` Quip makes the step's `debug.log` empty and
owner-only before the start: Claude Code 2.1.341 appends to a debug file that
exists and keeps its mode, but makes a new one 0644. Its environment is
computed per profile and replaces the daemon's: user-config and isolated pass
the chat's snapshot without the variables a Claude Code session sets for its
children (`CLAUDECODE`,
`CLAUDE_CODE_SESSION_ID`, `CLAUDE_CODE_CHILD_*` and the rest of
`REMOVED_VARIABLES`); calibration passes only `PATH`, `SHELL`, `LANG` and
`CLAUDE_CODE_SHELL`, a fresh `HOME` and config dir, the loopback base URL and a dummy key. The
control variables go last, in the environment and in the overlay's `env`.

`claude` runs in its own process group. A missed startup (20 s, from spawn)
or idle (120 s, from the last line) watchdog, a stdout line over 32 MiB or
more than 64 MiB of output kills the group with `SIGKILL`. Reading a line is
cancel safe: a read dropped mid-line keeps the partial line, and the watchdogs
do not restart. A write to stdin runs under the same watchdog. Lines for stdin
wait in the step until they are written whole (`queue`, `flush`), so a write
dropped part way is finished by the next one, never torn or repeated, and
closing stdin waits for them. Dropping a running
`StepProcess` also kills the group; that is how a step is cancelled, and it
removes the step directory at once. `finish` closes stdin, gives `claude` 3 s to exit, and kills whatever is
left of the group before reaping the leader. Standard error is scrubbed before
it is cut to 512 bytes. The leader's peak memory (`VmHWM` on Linux, the
lifetime peak physical footprint on macOS) comes back with the exit; Claude
Code 2.1.341 peaked at about 165 MiB in a text step.

The workspace forbids `unsafe`, so there is no `PR_SET_PDEATHSIG`. When the
daemon dies, `claude`'s stdin closes, but Claude Code finishes a request in
flight before it exits, and a response that never ends keeps it alive. At the
next start the daemon sweeps `run/` in the background, whatever the settings
say: for each instance whose lock it can take, or directory without a lock
file, it kills a step's group when the leader recorded in `pid` still runs and
started when the record says, so a reused process id is never signalled, and
removes the directories and the instance's scratch. A scratch root that is a
link or another user's is left alone. The sweep also keeps the newest two
backups in the isolated config dir. A `claude` killed with `SIGKILL` leaves
`sessions/<pid>.json` and a `.key` file in its config dir, which Claude Code
removes when it next starts there; Quip never touches the user's config dir.

`crates/quip-models/tests/claude_session_process.rs` drives
`quip-fake-claude` (`tests/fakes/claude/main.rs`), a binary that only the
test-only `fake-claude` feature builds, so the tests run under
`--all-features`. A `claude` symlink to it goes first on each test's `PATH`.
The fake exits 97 on any other command line; 98 on a removed variable, an
overlay variable the environment lacks or holds differently, or a
`CLAUDE_CODE_TMPDIR` that is not an empty owner-only directory outside the
step directory (naming the variable only); and 99 on a wrong file, mode or
session chain. It answers `initialize`, asks Quip's MCP server for its tools,
makes one request to `FakeAnthropic` on loopback, replays its stream, and logs
its arguments and environment names, never values, to `$FAKE_CLAUDE_LOG`. Like Claude Code it binds `<pid>.sock`
under `XDG_RUNTIME_DIR`, else `CLAUDE_CODE_TMPDIR`, or in
`$FAKE_CLAUDE_SHARED_SOCKS` when that path is too long, and the tests check
that it lands in the step's scratch. `FAKE_CLAUDE_SCENARIO` picks `text`,
`crash_before_init`, `slow_init`, `hang_after_stop`, `stderr_flood` or
`stderr_secret`; `FAKE_CLAUDE_GRANDCHILD=1` leaves a `sleep` in its group. The
daemon-death tests run the test binary's ignored `daemon_stand_in` as a child,
kill it mid-request and check what is left and what the next sweep does. One
ignored test runs the real binary, offline and with zero tokens, in the
calibration profile against `FakeAnthropic`, on macOS inside `sandbox-exec`
with only loopback connections and no writes under `~/.claude`. It checks that
the socket lands in the step's scratch with a decoy `XDG_RUNTIME_DIR` set, that
no shared socket directory gains one, even after a step is killed, and that
Claude Code keeps the debug log owner-only. It needs `QUIP_TEST_CLAUDE_BIN`
and fails without it:

```sh
QUIP_TEST_CLAUDE_BIN="$(command -v claude)" cargo test -p quip-models --all-features \
    --test claude_session_process the_real_claude -- --ignored --nocapture
```

Daemon start runs the sweep from `Supervisor::new`
(`ExternalProviders::sweep_claude_sessions_at_start`).

A request becomes a step in `ClaudeSessionProvider::stream`. `encode` builds
the session from the direct path's projection, the Messages request builder's
`messages` and system prompt: every message is one session entry, each
assistant entry is stamped with the request model, only seals bound to the
transport's endpoint key and the request model are replayed (`SealDrops`
counts the rest), and the calibrated context lines open the session, so even
a first message has a line before it to resume at. The final user message
goes on stdin with the session's last uuid, as the file's last line holds it,
with an empty text block after a last text block that starts with `/` (the
slash escape). A final user message with a top-level image stays in the file
instead: the step resumes at that line and stdin holds only
`[{"type":"text","text":""}]` (`EMPTY_STDIN`), because Claude Code 2.1.341
adds a `[Image: source: <path>]` block to an image it reads from stdin but
sends images in the file as they are. `Encoded::request_messages` is what
Claude Code sends: the file's messages with the context lines' system message
after the first, a string, or a block list ending a one-message request. The
goldens in `src/wire/claude_session/goldens/` hold it for the three canary
rounds; `QUIP_BLESS_GOLDENS=1` rewrites them. The step sets `TZ=UTC`, so
Claude Code's date is the UTC date Quip writes into the `date` line. The effort, the
chat's, else `CLAUDE_CODE_EFFORT_LEVEL`'s (`ClaudeSessionSettings::effort_knob`,
where `auto` sends none), else the model's default, as on the direct path,
reaches Claude Code as `output_config.effort` in `CLAUDE_CODE_EXTRA_BODY`, and
the request's output limit, capped by the model's, as
`CLAUDE_CODE_MAX_OUTPUT_TOKENS`. `[providers.claude] thinking_display` goes on
the command line as `--thinking-display`; `summarized` reaches the request as
on the direct path, while for `omitted` Claude Code 2.1.341 sends its own
`updates`. The endpoint key,
`EndpointKey::claude_session(config dir, profile, gateway host)`, hashes the
config dir's real path, so a seal from this transport is never replayed to
the Messages API and the reverse.

On stdin the step writes the `initialize` control request, which registers
Quip's in-process MCP server `quip`, then the user frame, and keeps stdin
open for Claude Code's control requests (`protocol`): `mcp_message` gets the
server's answer to `initialize`, `ping` and `tools/list` (the request's
tools, sorted by name, as `{name, description, inputSchema}`), a notification
gets an empty result, any other method "method not found", and a
`tools/call` none at all; `can_use_tool` is held; anything else is refused.
`ClaudeSessionStream` feeds each `stream_event` to the direct path's
`EventMapper`, so the events and the result are those of the Messages API
for the same response. Claude Code 2.1.341 asks about a tool call right after
its block, before `message_stop`, and about the next call only once that ask
is answered. At `message_stop` the stream denies the held asks with
`{"behavior":"deny","message":"Tool calls are executed by Quip.","interrupt":true}`,
never `updatedPermissions`; the interrupt ends the turn, so Claude Code asks
about no other call and ends with `terminal_reason` `aborted_tools`, which is
success. Stdin closes once every call is denied or held, or at `result`.
After `message_stop` the idle watchdog drops to the 3 s post-stop grace: the
step ends at `result`, at the end of stdout or when the grace kills the
group, and the response stands. A stop reason other than `end_turn`,
`tool_use`, `stop_sequence` or `pause_turn` kills the group at
`message_stop`, before Claude Code continues by itself, and maps as on the
direct path (`max_tokens` is `Truncated`); a second `message_start` kills it
and keeps the first message. A step with `assistant` frames and no stream
events, Claude Code's non-streaming fallback, is replayed through the mapper
from those frames.

`next_event` is cancel safe, since the executor races it with its progress
flush in a `select!` and drops it routinely. Frames are handled without
waiting: an answer is queued for stdin, which the next call writes first, and
an ending step's exit (`StepProcess::finish`) is kept in the stream, so a
dropped call never kills Claude Code as it exits after `result` or loses the
exit, the step directory or the reason an early exit gives. Errors, the
mapper's provider text and standard error are scrubbed with the snapshot's
credentials and shapes, then with `ClaudeSessionSettings::scrub`, the
resolution's scrubber, which knows the credentials of Claude Code's settings
files and of credential commands; milestone T3 fills it.

| Failure | Kind |
|---|---|
| No stdout within 20 s of the spawn | `Transport`, `Timeout` |
| No stdout line for 120 s | `Transport` before any stream event, `UncertainResponse` after, `Timeout` |
| A stdout line over 32 MiB, or 64 MiB of output | `LimitExceeded`, not retried |
| `claude` ends before `system/init` | `Transport`, `Connect`, with its scrubbed standard error |
| stdout ends before `message_stop` | `Transport` or `UncertainResponse`, `StreamTruncated` |
| A `result` with `api_error_status` | the direct path's classifier for that status and type |
| Another error `result` | `Transport` or `UncertainResponse`, its `terminal_reason` as the code |
| `claude` not found | `Unsupported`, `claude.cli_missing` |

`StepReport` keeps `system/init`'s labels (version, `apiKeySource`, tool
names), the asks, denials and held `tools/call`s, the `terminal_reason`, the
exit, the last `rate_limit_event`, the drift a well-behaved Claude Code never
shows (`Drift`), and the audit.

Claude Code's own failures map through `errors::step_failure`: a
`startup_failure_reason` is `Transport`, transient `Connect`;
`prompt_too_long`, `blocking_limit` and `model_context_window_exceeded` are
`ContextOverflow`; 413 and `image_error` `LimitExceeded`; 401, 403 and the
signed-out categories `Authentication` with `SIGNED_OUT`'s guidance; 402
`QuotaExhausted`; 429 `QuotaExhausted` with `resets_at` when the step's
`rate_limit_event` is `rejected` or the text names a usage limit, else
`RateLimited` with a 5 s floor; 404 "<model> isn't available to your Claude
Code login."; an unknown terminal reason `Transport`, not retried, with an
`UnknownReason` drift. A spawn that fails with `ETXTBSY`, a binary being
replaced, is retried once after 200 ms.

**Calibration and audit.** A provider built `with_gate(ClaudeSessionGate)`
checks every step. Before a binary's first step for a model,
`ClaudeSessionGate::prepare` calibrates it (`calibrate`) against `Loopback`,
an in-process Messages server on `127.0.0.1:0` that accepts only the dummy
`x-api-key`, answers scripted SSE, and records request bodies, never headers.
The calibration steps are ordinary steps under the calibration profile: one
without context lines, whose `environment`, `model` and `date` attachment
lines Claude Code writes into the file and which become the model's
`Templates`; three canary rounds (`canary_requests`) whose requests must be
exactly `request_messages` with Quip's system prompt, tools, effort and
`max_tokens`, and whose audit must be clean; and, once per binary, a round
answered with a signature 400 whose hidden strip the audit must see. It costs
no tokens and a few seconds. The record is keyed by `BinaryIdentity` (real
path, size and mtime) and the Quip version, and holds each model's
calibration under `calibration_key`: the model and the snapshot's `SHELL` and
`CLAUDE_CODE_SHELL`, which Claude Code's `environment` line names, so chats
with different shells don't recalibrate each other. The store loads an
identity's newest record and each save keeps the newest two of the binary's
path. A failed record blocks the route
with `ErrorKind::Refused` and `claude.session_calibration_failed`; a version
below `MIN_CLAUDE_SESSION` gets `claude.session_version`; a version outside
`TESTED_CLAUDE_SESSION` that passes gives a notice. An update behind a stable
path, a version manager's shim or a wrapper script, keeps the identity, so
each step compares the version `system/init` reports with its calibration's:
another one ends the step before its request, transient (or
`claude.session_version` when too old), and the binary calibrates afresh;
a wrapper whose calibration and steps see different versions is refused
with `claude.session_calibration_failed`. After each step the
audit (`audit`) reads the request records Claude Code appended to the session
it resumed (`api-request`, `-shape`, `-blob`, `-route`, `thinking_stripped`),
or with `audit = "debug-log"` the debug log, and checks one request, Quip's
system prompt, tools, model, `max_tokens`, thinking and `context_management`,
and the message digests. The gate (`ClaudeSessionGate::observe`) blocks at
once on a changed system prompt, tool list or model. A changed conversation
fails the step transient (`ProviderFinishError`) and recalibrates the
model's key once per calibration: steps prepared from the same calibration
all retry on that one recalibration, a verdict from a calibration since
replaced only retries, and only a change from a fresh recalibration before
any clean step blocks (`claude.session_drift`). A `date` line Claude Code
wrote because the UTC date turned while the step ran retries with nothing
recalibrated. A step with nothing to audit, one that made no request, gets
no report; missing records switch the binary to the debug log only after
Claude Code answered and ended by itself, and for ten minutes
(`RECORDS_RECHECK`), after which a step reads the records again. The gate
keeps notices for a hidden resend, a credential label and drift
(`take_notices`, or `ModelEvent::Notice` with `report_notices`). Blocks are
saved in the record. A strip after a signature 400 sets the stream's
`seals_stripped`. Claude Code's `JSON.parse` holds every number as a double,
so a tool call's input goes into the session as JavaScript holds it
(`js_normalized`), with an integer beyond 2^53 rounded as Claude Code would
send it, the digests print numbers as JavaScript does, and tool schemas are
compared after the same normalization; the canary carries both kinds.

`crates/quip-models/tests/claude_session_provider.rs` runs the provider
against the fake, which also answers the MCP handshake before `system/init`,
sends the listed tools and `CLAUDE_CODE_EXTRA_BODY` in its request, prints an
`assistant` frame per block, asks about calls one at a time and continues
500 ms after a stop reason Claude Code would continue after. It writes its
side of the protocol, labels and ids only, to `$FAKE_CLAUDE_PROTOCOL_LOG`:
the tools listed, each ask and answer and whether it came after
`message_stop`, each tool it ran (never, in these tests), each `tools/call`.
More scenarios: `mcp_tools_call`, `late_asks`, `second_message_start`,
`nonstreaming_fallback`, `api_retry` and `exit_mid_stream`;
`FAKE_CLAUDE_EXIT_DELAY_MS` delays its exit after `result`, as Claude Code
takes 15 to 100 ms, and `FAKE_CLAUDE_ECHO` is what `stderr_secret` prints
instead of the key. One test checks that the same scripted response gives the
direct path's events and result, another drains steps beside a 2 ms timer as
the executor does. The ignored real-binary test runs the installed Claude Code
the same way as the process test, through a `sandbox-exec` wrapper on macOS,
behind a gate that calibrates it first. It also checks the request: Quip's
system prompt after Claude Code's two blocks, the history with the calibrated
context lines as one system message after the first user message, nothing
after the final user message, a clean audit, the effort and the thinking
display:

```sh
QUIP_TEST_CLAUDE_BIN="$(command -v claude)" cargo test -p quip-models --all-features \
    --test claude_session_provider the_real_claude -- --ignored --nocapture
```

The fake models 2.1.341's request and records: it reads the session up to
the resume point, merges the stdin message into a user message before it,
adds the image path block, renders the context lines (folding them into the
first message for Opus and Sonnet 4.6, as 2.1.341 does), adds its own context
line and a notice for any object it computes differently, appends the
request records, and resends once after a 400 or 422 with the debug-log line.
`FAKE_CLAUDE_VERSION` sets its version. More scenarios: `startup_failure`,
`blocking_limit`, `turn_setup_failed`, `rate_limit_warning`,
`rate_limit_rejected`, `digest_drift`, `system_drift`, `missing_records` and
`deferred_records` (its records are written only when it ends by itself, so
a kill loses them). It reads the session, the stdin message and the tool list
as `JSON.parse` does, each number the nearest double written back as
JavaScript writes it. A calibration step passes the fake only `PATH`,
`SHELL`, `LANG` and `CLAUDE_CODE_SHELL`, so
`crates/quip-models/tests/claude_session_gate.rs` points a provider at a
wrapper script that sets the fake's variables to stand for another binary. It
covers the record per binary identity, a failed calibration blocking the
route with nothing sent, the `[1m]` suffix, the version policy, a version
changed behind the same path, a wrapper whose calibration sees another
version, recalibrating once and then blocking, concurrent steps sharing one
recalibration, templates per shell, an immediate block, hidden resends in
the records and the debug log, missing records and their recheck, a step
with nothing to audit, numbers beyond 2^53, the image file route and the
error rows.

### Codex models in chats

With `[providers.codex] enabled` set to `"on"` or `"auto"`, each chat also
lists the models the user's Codex configuration would serve through a
provider Quip can call directly: an API key, a bearer token, a gateway, or a
local provider without credentials. The setting ships `"off"`.

```toml
[providers.codex]
enabled = "on"                 # auto | on | off (default off)
# profile = "work"             # Codex's --profile: $CODEX_HOME/work.config.toml joins the layers
reasoning_summary = "auto"     # auto | concise | detailed | none; Codex's model_reasoning_summary wins
untested_models = false        # also list Responses Lite and code-mode models
models = []                    # extra slugs to list
max_concurrent_requests = 4
# credential_env = "MY_KEY"    # the bearer for a provider that would need the Codex login
```

- **Per chat.** A chat resolves from its own captured environment and
  working directory, as a `codex` started there would: `CODEX_HOME` (or
  `~/.codex`), the system, user, profile and managed layers, the provider
  (a `requirements.toml` pin, `model_provider`, else `openai`) and its table
  (a table of that id in `requirements.toml` replaces the layers' whole):
  `base_url` (or `openai_base_url` for `openai`), `http_headers`,
  `env_http_headers`, `query_params`, `wire_api`, `requires_openai_auth`,
  and the credential: `env_key`, `experimental_bearer_token` (even empty),
  the `[auth]` command, none when `requires_openai_auth = false`, Quip's
  `credential_env`, then `CODEX_API_KEY`. A FedRAMP key (`sk-proj-fedramp-`
  or `sk-svcacct-fedramp-`) adds `X-OpenAI-Fedramp: true` and, for a
  provider named `OpenAI` without its own base URL, goes to
  `https://gov.api.openai.com/v1`, as in Codex. Values are read into memory
  only, and each value's source names the layer that set it.
- **Auth commands.** A provider's `[model_providers.<id>.auth]` table is
  merged key by key over the layers, as Codex merges it, and read as Codex
  0.175 reads it: `command` (required, not blank), `args`, `timeout_ms`
  (default 5,000), `refresh_interval_ms` (default 300,000; 0 never expires
  the token by age) and `cwd` (relative to the file that sets it, with `~`
  expanded; default `CODEX_HOME`). Other keys are ignored, as Codex ignores
  them without `--strict-config`. An absolute `command` runs as it is, one
  with a `/` from `cwd`, and a bare name from `PATH`. The command runs only
  when a request needs a token, with the chat's environment, `PATH`
  without empty, `.` or relative entries, no standard input and its own
  process group, which `timeout_ms` kills whole. Its trimmed standard
  output is the bearer, reused until `refresh_interval_ms` passes or the
  endpoint answers 401, which runs it again and sends the request once
  more; concurrent requests share one run. Each new token meets the ChatGPT
  token guard before it is sent. A failed run fails the request with
  `Authentication` and `codex.auth_command_failed`, with one line of its
  standard error, scrubbed and cut to 512 bytes. The command and its
  arguments are held as secrets and scrubbed from error text, and tool
  output is redacted of the last four tokens the command printed
  (`<redacted:auth.command>`).
- **Refusals.** What makes Codex 0.175 refuse to start makes Quip use
  nothing from the configuration: a layer, trusted project layer or
  `requirements.toml` it can't read or parse, or a key of the wrong type
  (`codex.config_error`), and an invalid table under any provider id, such
  as a reserved id, an empty name or an `openai` table that changes more
  than `model_catalog_url` (`codex.provider_invalid`).
- **Guards.** `chatgpt.com`, `chatgpt-staging.com` and their subdomains,
  `chat.openai.com` and the host of the resolved `chatgpt_base_url`,
  compared after IDNA mapping and
  without a trailing dot, are refused before any byte is sent
  (`codex.chatgpt_backend`), as is any credential, header or query value
  that holds a ChatGPT access token (`codex.chatgpt_token`). There is no path
  rule: a bearer gateway on its own host that serves `/backend-api/codex` is
  direct. The Codex login itself (`auth.json`) is never read or used: a
  provider that needs it is `codex.needs_codex_login`. A legacy top-level
  `profile =` is `codex.legacy_profile`, as Codex refuses it.
- **Rows.** The catalog is `model_catalog_json`, else `models_cache.json`,
  else `codex debug models --bundled`, else none. The daemon keeps the
  answers of `codex --version` and `codex debug models --bundled` per binary
  path, size and modification time; a timeout or failed start is retried
  after 30 seconds, concurrent first calls share one run, and the run
  leaves the runtime worker free. A provider named `OpenAI`,
  as Codex decides it, lists the catalog's API models by priority; any other
  lists its `model`, the extra `models` and Codex's default. Listed models
  are `codex/<slug>` with `display_id` set to the slug, the badge `Codex`,
  the catalog's reasoning levels as efforts with Codex's default, images
  when the catalog's input modalities include them, and context choices up
  to Codex's effective window (the window at its effective percent, 95% by
  default). Models that use Responses Lite or a code-mode tool format are
  hidden (`codex.model_not_drivable`) unless `untested_models = true`, which
  lists them marked "untested". `model` from the layers is the default; when
  it is not listed, Codex's default is. When either is not drivable, the next
  drivable model is, with a `codex.default_replaced` notice.
- **Routes.** A Codex request goes to the provider's Responses endpoint with
  `ResponsesProvider`, the chat's effort (else the catalog default), Quip's
  `reasoning_summary` when the model supports summaries and the effort is
  not `none`, the catalog's verbosity, and the chat id as
  `prompt_cache_key`. It takes a permit from the provider's own semaphore.
  It compacts at Codex's auto-compact threshold while keeping Quip's output
  reserve (gpt-5.5's 258,400-token window compacts at 226,100), and also
  before 12,000 input items, with reason `request_limit`, below the API's
  16,384-item cap. The estimate is the previous reply's usage plus an OpenAI
  estimate over newer messages.
- **Redaction.** Tool results and `!` output are redacted of the Codex
  credential values, as for Claude.

The runtime tests in `crates/quip-runtime/tests/turn_execution/codex.rs` run
these paths against `FakeResponses` with a temporary `CODEX_HOME` and
sentinel credentials.

`quip-codex-pipe` is the client for the Codex pipe transport, which nothing
calls yet. It reaches the user's Codex 0.175 app-server daemon over WebSocket on
`$CODEX_HOME/app-server-control/app-server-control.sock`, only when that is a
symlink to exactly the socket Codex binds for this `CODEX_HOME`
(`/tmp/codex-daemon-<uid>/` and the SHA-256 of the canonical link path, as
Codex's own clients require), in a 0700 directory the user owns, at a socket
they own, with a 500 ms connect, and only on the upgrade path `/`. Its
requests are the variants of a private enum, one per allowlisted method
(`initialize`, `account/read`, `modelProvider/list`, `thread/start`,
`thread/inject_items`, `turn/start`, `turn/interrupt`, `thread/unsubscribe`,
then `initialized`); `account/read` always says `refreshToken: false` and
keeps only the account's type and plan. Frames are capped at 16 MiB each
way, less outbound when the daemon advertises less. The router sends each
notification and `item/tool/call` request to its thread. It answers only
requests that name one of the connection's threads, since Codex sends some,
such as its token refresh, to every connection and takes the first answer;
it declines the rest on Quip's threads, and interrupts the turn of a tool
call nobody can take instead of answering it. Dropping a thread's events
interrupts its turn and unsubscribes it. Quip's `mcp__` tool names, which
Codex reserves, travel as `mcp-` in a `quip` namespace. The daemon's own
text in errors and turn errors loses the source lines it quotes and
anything shaped like a credential, through `quip-external-config`'s scrub,
before any cut. The crate caps the
`log` crate at debug level, so tokio-tungstenite's trace logs of whole
frames compile out of every binary that links it. Its tests
(`crates/quip-codex-pipe/tests/`) run a fake daemon under a temporary
stand-in for `/tmp` (through `socket::verify_in`, which only the crate's
`test-support` feature has) that answers and filters notifications as 0.175
does and checks Codex's tool-name rules, the socket checks against wrong
links, owners, modes and targets (the chown cases need root, so they run
only in a Linux container as root), and a scan of the crate's source for
any other method or endpoint, such as `getAuthStatus`, `config/read`, a
login, logout, resume, fork or compaction, or the daemon's shutdown path.
No test touches a real `CODEX_HOME` or `/tmp/codex-daemon-<uid>`.

`quip-models`' `wire::codex_pipe` is the transport's model provider
(`ModelProvider::CodexPipe`), which nothing routes to yet. A `CodexPipe` owns
one `CODEX_HOME`'s connection, its session threads and its leases; providers
for that home share it. A fresh thread gets `thread/start` with Quip's system
prompt, its tools in the `quip` namespace, the per-thread overrides, the pure
catalog (required: a model it doesn't list is refused before anything is
sent) and an empty working directory under `$QUIP_STATE/codex-pipe/neutral`;
the checks on the answer; a lease; the history injected in frames of at most
8 MiB, with items over 12 MiB refused before anything is sent; a wait of at
most 5 s for the echoes of the thread's scaffold and of every injected item
(Codex numbers the echo turns `auto-compact-0`, `-1`, … per inject), during
which an MCP server starting for the thread fails the step; the pre-flight
audit of those echoes; and `turn/start` with empty input. Tool calls
return to Quip's loop with their `item/tool/call` requests held. Any sign that
Codex sampled again on the turn after the response completed ends the step at
once and is recorded (`sampled_again`).

With a session key in `CodexPipeSettings::session` (a chat and branch), the
step's thread is parked when it ends, if it holds exactly what Quip would send
a fresh one: no request or record Quip didn't expect, and Codex's output
items equal, as the model sees them (`model_view`), to Quip's replay of the
response. The chat's next step continues it when the controls digest (model,
provider, effort, summary, verbosity, tier, images, prompt, tools, catalog,
disabled MCP servers and the daemon's user agent) and the connection are
unchanged and the projected history is what the thread holds plus new items:
new messages are injected and a turn started; outputs for exactly the held
calls, in order, are sent as the answers, after injecting any user or
developer messages that follow them, which Codex queues on the open turn and
records after the outputs (D5). Anything else releases the thread and starts
a fresh one (`ThreadUse::Replaced` says why). Without a key, with
`PipeOptions::session_threads` off, or when every one of the
`max_live_threads` (4) is busy, the step's thread is released when it ends.
Over the cap, the least recently used idle session goes first, then the oldest
held one; a parked session unused for `idle_ttl` (10 min) is released, and
once nothing lives the connection closes after `connection_idle` (60 s), by a
background task holding only a weak reference to the pipe; a sweep counts as a
step, so a connection opened only to sweep closes the same way. A response
holding an output item of a type Quip doesn't replay, such as `compaction`, is
never parked. Releasing a thread interrupts its open turn, waits at most
`cancel_wait` (2 s) for the turn to end, then unsubscribes and deletes the
lease. Only Codex's `thread not found`, `invalid thread id` and `no active
turn to interrupt` refusals (-32600) and `notLoaded` mean nothing is left to
release; a request refused as overloaded (-32001) is sent again up to three
more times, 250 ms apart with jitter, and a turn that didn't end, any other
refusal or a connection that failed keeps the lease. A turn the thread
reported with `turn/started` goes in the lease before the release, even when
`turn/start`'s answer never came. A cancel or a dropped stream releases the
thread. Every daemon request has `rpc_watchdog` (10 s), after which the
connection is closed at once, and the stream fails a step whose events stop
for `stream_idle` (the direct path's 300 s). Leases are owner-only JSON files
in `$QUIP_STATE/codex-pipe/leases/` (mode 0700) naming the home's key, the
socket, the thread, its open turn and the connection's epoch; each pipe holds
an exclusive `flock` on its own file in `leases/owners/`, so a lease whose
owner's lock can be taken belongs to a dead Quip. On every new connection,
before any step uses it, the sweep sends `turn/interrupt` for the lease's
turn and `thread/unsubscribe` for each lease of this home that a dead owner
left or that this pipe kept from an earlier connection, and deletes it, with
the release's rules for refusals and retries. `CodexPipe::sweep` runs it on
demand and `has_leftovers` checks for leftovers without creating anything.

Before injecting, the step fits images to the detail Codex 0.175 gives the
model (`encode::fit_images`, `ImageDetail`): a model whose catalog entry is on
the Responses Lite shape or sets `supports_image_detail_original`, every model
of the bundled catalog, has Codex's unified image budget, so its images are
sent and recorded at `detail: "original"` and fitted to 6000 px and 10,000
patches; any other model gets high detail, 2048 px and 2,500 patches. A PNG or
JPEG over the limits is resized with the filter and size Codex uses, a JPEG at
quality 85, and every image is labelled by its bytes, so Codex passes it on
unchanged; GIF and oversized WebP are left to Codex. The step then refuses a
call without its output or an output without its call (`check_pairs`), which
Codex would otherwise patch silently. The pre-flight audit (`audit::audit`, CP
§12.1) compares the echoes with what was sent, without the history metadata
Codex 0.175 stamps on every recorded item
(`internal_chat_message_metadata_passthrough`: the turn, a creation time,
content kinds and provenance) and without ids. On a fresh thread the scaffold
comes first, and only when Codex records the thread's tools and system prompt
in its history (`audit::tools_in_history`: a model on the Responses Lite
shape, the catalog's `use_responses_lite`, or the Bedrock and GCP built-in
providers): an `additional_tools` item, when there are tools, holding exactly
the `quip` namespace with Quip's tools sorted by name, then Quip's system
prompt as the only developer message. Any other model gets the system prompt
as the first item of each request and the tools in the request's `tools`, so
its threads echo neither, and calibration checks that request instead. The
global `AGENTS.md` follows when the `thread/start` answer named it. Each
injected item must follow in order, equal apart from ids, Codex's metadata and
the normalizations Codex is known to make: `content` and `encrypted_content`
of `null` on reasoning, an image's `detail` left out, a GIF or oversized image
re-encoded to the format and size Codex's rules give at the model's detail
(`ImageFacts::as_codex_sends`); a status must be kept as sent. Any other
difference, an extra item or a missing one fails the step with
`codex.pipe_purity` before `turn/start`, so no request is made, and counts as
drift. An MCP server Codex started that the route didn't list is turned off
for the pipe's threads (`mcp_servers.<name>.enabled = false`) and the step
retried once on a fresh thread, with `PipeNotice::McpServerDisabled`. Codex
splits a config key on every dot, so only a name a key can address
(`quip_codex_pipe::addressable`: the characters Codex allows in a server name
but the dot) is turned off; a server whose name has a dot fails the step as
impure and is never added to the pipe's list, and the route's own list leaves
such names out. Codex's records of a held call's answers are audited after the
fact: an output Codex changed fails the step as impure, though its request has
gone out.

A response's message content and call arguments that Quip's own replay would
change, such as annotations or the model's spacing, are kept as an
`ItemReplay` (at most 64 KiB) on the part's `ItemTag`, under the pipe's
endpoint key and model, and the Responses builder sends them back only to the
same endpoint and model and never with seals stripped (`replay::attach`).
Turn errors map onto EP's classes (`errors::turn_error`): `unauthorized` is
`Authentication` with `codex.pipe_login` and Codex's login message, a usage
limit `QuotaExhausted` with Codex's message, a rate limit `RateLimited` after
the message's "try again in" and at least 5 s, a bad request
`InvalidRequest`, connection and stream failures transient, and a transient
failure after output a `StreamReset`. At Codex's first `willRetry` the step
fails as transient and interrupts its turn, so Quip's model-retry decides
(D3); a custom provider's threads have Codex's retries off. A bad request
whose message is about encrypted content or a reasoning item, on a step that
replayed seals, is retried once on a fresh thread with every seal stripped,
and the chat's `SealMemory` retires them (`CodexPipeStream::seals_stripped`).
Replay records count toward the journal's bound on an assistant message, so
when a message is too large for its record the executor drops them, largest
first, before any seal (`executor::output::shed_replays_and_seals`).

The version policy (CP §12.3, `PipeInner::check_version`) runs on each
connection's first step and keeps its verdict per version. A daemon older than
`MIN_CODEX_PIPE` is refused with `codex.pipe_version`; a version in
`TESTED_CODEX_PIPE` runs. Any other version is calibrated once when a `codex`
of that version is found (`PipeOptions::codex_binary`, else the first `codex`
on `PipeOptions::codex_path`, each asked `--version` under a scratch
`CODEX_HOME`): a pass runs with `PipeNotice::UntestedVersion`, a failure is
refused with `codex.pipe_calibration_failed`, naming the failed check; with no
binary of its version the version runs on the per-step audit alone, with the
notice. A search for the binary whose `--version` runs past its 20 s, as the
first run of a freshly updated binary can on a loaded machine, finds nothing
for certain, so it is treated as a calibration that couldn't finish rather
than as no binary. Calibration (`calibrate`, CP §12.2) starts `<codex>
app-server` over stdio with a cleared environment: a scratch `CODEX_HOME`,
`HOME` and `TMPDIR` under `$QUIP_STATE/codex-pipe/calibration/scratch` holding
no credentials, `PATH=/usr/bin:/bin`, and a `config.toml` whose providers
point at `Loopback`, Quip's fake Responses server on 127.0.0.1, and at a
closed port, with retries off, a canary `notify` program and canary
`developer_instructions`, and plugins and apps off. It runs the scenarios on
threads started as the pipe starts them, with the route's pure catalog and
model: the `thread/start` answer, the audited echoes of a fixed history, the
first request equal to the echoes as Codex sends them to a provider other than
OpenAI (the system prompt first unless the thread keeps it in its history,
without the history metadata, without image `detail` on a Lite model) and
carrying the tools in `tools` exactly when the thread doesn't keep them in its
history, two held calls answered by call id, in whatever order Codex asks,
making exactly one next request with the outputs in the calls' order, an
inject on an idle thread extending the request exactly, an interrupt of a
stalled response making no further request, a 429 making one request and no
retry, an unreachable provider failing within 2 s, and the canaries never
firing. No model call is made and nothing connects anywhere but loopback.
`CalibrationStore` keeps each `CalibrationRecord` (version, binary digest,
pass, raw events, failures by kind, the Quip version that ran it) owner-only
in `calibration/<version>-<sha16>.json`, so a version and binary calibrate
once per Quip version. A run that failed for its surroundings
(`calibrate::environmental`: no scratch directory, loopback server or config,
a private server that didn't start, initialize or stay up, or a wait that ran
out of time) is never kept: the step is refused with
`codex.pipe_calibration_unfinished`, and the first step after
`PipeOptions::calibration_retry` (60 s), doubled for each such failure in a
row up to an hour, calibrates again. `CodexPipe::recalibrate` forgets the
daemon version's records and verdict, so the next step calibrates it again.
Drift (echoes that differ, a refused `thread/start` field, an unknown method)
makes the next step recalibrate the version, once, even a tested one. When
`thread/start` refuses `experimentalRawEvents`, the pipe runs without it only
on a version whose calibration passed without raw events: threads start
without the field and without the echo audit, the stream builds the items from
the deltas and the `item/tool/call` requests and ends each response at its
token usage, and `PipeNotice::Degraded` is queued
(`CodexPipeStream::degraded`); otherwise the version is refused with
`codex.pipe_version`. `CodexPipe::take_notices` hands each notice out once per
pipe.

Its tests (`crates/quip-models/tests/codex_pipe.rs` for steps,
`codex_pipe_sessions.rs` for sessions, cancel, watchdogs, the cap, the TTL,
leases and the sweep, `codex_pipe_audit.rs` for the error mapping, the retry
interrupt, replay records, the echo audit and the projection goldens, and
`codex_pipe_calibration.rs` for the version policy, calibration and the
degrade path, with the harness in `tests/support/codex_fake.rs`) drive
`quip-fake-codex-appserver`, a binary of the crate that only the test-only
`fake-codex-appserver` feature builds, so they run under `--all-features`. The
fake binds its socket as a 0.175 daemon does, under a temporary stand-in for
`/tmp`, and records as violations whatever Codex would refuse or the pipe must
never send: a method outside the allowlist, a `jsonrpc` field, a refreshing
`account/read`, a missing or changed override (`model_catalog_json` among
them), a custom provider with its retries on, an impure catalog or one without
the thread's model, input on `turn/start`. It counts the answers to held calls
and the calls Codex would execute itself, which it answers itself and then
samples again, as Codex does; it queues items injected during a turn, reports
every item it records on a turn, refuses `turn/interrupt` with 0.175's -32600
messages for a thread that isn't loaded, no active turn or another active
turn, and unloads a thread once nobody subscribes and no turn runs, on
unsubscribe, at turn end or when its subscriber disconnects, while a busy
thread stays loaded. It mirrors what real Codex 0.175 was seen to do: every
item it records carries the history metadata Codex stamps on its kind, which
it leaves out of a request to any provider but `openai`; it keeps the tools
and system prompt in a thread's history only for a Lite model, or a Bedrock or
GCP provider, and otherwise sends the system prompt as the request's first
item and the tools in its `tools`; images keep the detail they were sent with
in its records. It plays scripted responses (`text`, `reasoning`,
`tool_calls`, `codex_tool`, `undeclared_tool`, `mixed_undeclared_tool`,
`follow_up`, `follow_up_retry`, `upstream_unauthorized`, `config_error`,
`thread_start_drift`, `mcp_startup_status`, `mcp_startup_late`,
`mcp_startup_after_turn`, `no_echoes`, `slow_inject`,
`unresponsive_turn_start`, `stall`, `silent`, `slow_interrupt`,
`overloaded_interrupt`, `overloaded_unsubscribe`, `turn_start_answer_lost`,
`unknown_item`, `raw_items`, `bad_request_seals`, `usage_limit`,
`rate_limited`, `stream_retry`, `mcp_startup_stubborn`,
`echo_extra_developer`, `echo_functions_namespace`, `echo_changed`,
`changed_output`, `raw_events_refused`, `notify_canary`,
`leak_developer_instructions`, `held_calls_reversed`, `dies_first`,
`mcp_startup_scoped`, `mcp_startup_dotted`) instead of calling an upstream,
sends a call's `item/tool/call` request as soon as its item completes, as
Codex does, and closes every connection on `drop`. `--fake-version` sets the
version it reports. Run as `app-server`, it serves one client over standard
input and output, as `codex app-server` does for calibration, and samples by
posting to the `base_url` its home's `config.toml` gives the thread's
provider, playing the server-sent events back with Codex's retries off;
`Fake::codex` writes a `codex` script that reports a version and runs it that
way, logging each run, so the calibration tests count runs and read the
private server's violations. The crash test runs this test binary's ignored
`crash_child` as a child process, kills it with `SIGKILL` while it holds a
held session thread and an unleased idle thread, and checks that the idle
thread unloaded with the connection and that a new pipe's sweep releases the
busy one. The error scenarios put fake credentials in Codex's error text,
which no Quip error may carry. `QUIP_UPDATE_GOLDENS=1` rewrites the goldens in
`tests/fixtures/external/codex_pipe/`: `thread_start`, `projection` (a history
with every element of CP §6.1, including replay records and seals for this
endpoint and model, another model and another endpoint) and `codex_records`
(Codex's records of it in the shapes the spike's captures of the real binary
show, history metadata and original image detail included, with every
normalization, which the audit must accept).

`tests/codex_pipe_real.rs` is the real-binary offline gate (CP §19.3), opt-in
and zero tokens: with `QUIP_CODEX_PIPE_REAL_CODEX` naming an installed
`codex`, it takes the bundled catalog from `codex debug models --bundled`
under a temporary `CODEX_HOME`, calibrates the first Lite model and the
first other one, and on a private `codex app-server` with a temporary home
holding a global `AGENTS.md` checks that a fresh thread echoes an injected
message after exactly the scaffold the audit expects, each echo with the
metadata fields the fake and the goldens give its kind. On macOS `codex` runs
under `sandbox-exec` with every outbound connection denied but loopback and
Unix sockets (`QUIP_CODEX_PIPE_REAL_UNSANDBOXED=1` turns that off), which
checks that calibration needs nothing else. It never touches the real
`CODEX_HOME`, daemon or account. Without the variable it passes at once.

```sh
QUIP_CODEX_PIPE_REAL_CODEX="$(command -v codex)" \
    cargo test -p quip-models --all-features --test codex_pipe_real -- --nocapture
```

### The Codex pipe

A login only Codex can use, a ChatGPT sign-in, an API key in Codex's
credential store or an access-token login, goes through the Codex pipe
while the user's Codex daemon runs (`codex app-server daemon start`); a
credential Quip can send itself stays direct. `docs/providers/codex-pipe.md`
is the user's page; the design is `codex-pipe-transport.md` (CP).

```toml
[providers.codex]
transport = "auto"            # auto | direct | codex-pipe (forced, for testing)

[providers.codex.pipe]
enabled = true                # false: never connect to the daemon
max_concurrent = 0            # 0: 2 for ChatGPT logins, 4 otherwise
max_live_threads = 4
idle_ttl = "10m"              # 10s to 24h
session_threads = true
service_tier = "default"      # default | inherit | fast | flex
```

- **Selection.** `quip_external_config::codex::transport::choose` is the
  rule, over the resolver's code, the two settings and the daemon socket's
  presence, which the runtime probes by files only, at most once every 10 s
  per home (`codex_pipe::Pipes::presence`). Codex's default provider with
  no visible credential is refined first: the chat's next model listing or
  request reads `account/read {refreshToken: false}` through the pipe
  (`ExternalProviders::prepare_codex`, at most 5 s; a failure stands 10 s),
  then resolves again.
- **Routes.** `ReadyCodex` holds either the direct `ResponsesProvider` or a
  `PipeRoute`: the home's shared `CodexPipe`, the login kind, the provider
  id, the pure catalog written under `$QUIP_STATE/codex-pipe/catalog` for
  exactly the listed models, and the MCP servers to disable. A route builds
  `CodexPipeSettings` with the chat's effort, summary, verbosity, tier,
  seals and session key, and `report_notices` on.
- **Notice.** The first route per `CODEX_HOME` realpath, kind and notice
  version carries the one-time notice in `InferenceRoute.notices`; the
  executor puts it, with the pipe's own notices, on `TurnPreview.notices`.
  `$QUIP_STATE/provider-notices.json` holds only digests of what was shown
  (`notices::NoticeStore`).
- **Tests.** Selection, permits, the notice and refinement are unit tests
  in `quip-runtime` with a fake presence and login (the test-only
  `Pipes.fake`); a failed read is exercised against a temporary
  `CODEX_HOME` with no socket. The account cache is tested against
  `quip-fake-codex-appserver` (`crates/quip-models/tests/codex_pipe_login.rs`).
  The CLI's lines are tested with a temporary HOME and state; nothing
  connects to a real daemon.

### The Claude-session transport

A login only Claude Code can use, a claude.ai subscription or
`CLAUDE_CODE_OAUTH_TOKEN`, goes through the claude-session steps above once
`[providers.claude] enabled` is `auto` or `on`; a credential Quip can send
itself stays direct. `docs/providers/claude-session.md` is the user's page;
the design is `claude-cli-transport.md` (CT).

```toml
[providers.claude]
transport = "auto"            # auto | direct | claude-session (forced, for testing)

[providers.claude.session]
enabled = "auto"              # auto: subscription and setup token | on: also the opt-in kinds | off
setting_sources = "none"      # none | user (hooks and plugins off)
max_concurrent = 0            # 0: 2 for subscription kinds, 4 otherwise
audit = "records"             # records | debug-log
```

- **Selection.** `quip_external_config::claude::transport::choose` is the
  rule, over the login kind, the two settings and whether a credential,
  endpoint or transport variable comes from the user settings' `env`
  block. `claude.no_usable_credential` is refined first: the chat's next
  model listing or request runs `claude auth status --json` (labels only)
  through `profile::ProfileChecks`, cached ten minutes per binary, config
  dir and environment digest, then chooses again. A step of Claude Code's
  own login (subscription, credential-store key) refused as
  `claude.session_not_signed_in` marks the config dir (`Sessions::observer`),
  bumps the session epoch so the cached resolution is rebuilt, and the next
  route forgets that dir's answer and asks again. A refused setup token
  (`claude.session_token_refused`) or forced credential
  (`claude.session_credential_refused`) says how to fix that instead and
  marks nothing, since `auth status` can't tell (`ClaudeSessionSettings::login_kind`). A failed `auth status`
  leaves the verdict and its guidance. `off` never spawns `claude -p` and
  refines nothing, so `claude auth status` runs for a chat only to settle an
  Anthropic profile on disk (EP §4.2.4 step 3), as with the transport on;
  the off sentence (`claude.session_off`) joins the reason once an explicit
  check or Recheck has named the login. Direct kinds never spawn `claude
  -p`. The CLI's reports apply the
  same rule and refinement (`report.rs`), and, as the daemon, neither while
  `[providers.claude] enabled = "off"`.
- **Routes.** `ReadyClaude` holds either the direct `AnthropicProvider` or a
  `SessionRoute` (`execution/external/claude_session.rs`): the login kind,
  the plan, the binary, its version (`claude --version` through the shared
  caching spawner), the config dir, the endpoint key, the user's
  `cleanupPeriodDays` and enabled plugins, and the usage memory. A step
  builds `ClaudeSessionSettings` with the chat's effort, display, output
  limit and window, the profile, the setting sources, the audit, the
  overlay values, the known secrets, the version, the chat's start date
  (the session id's UUIDv7 time), the seals and an observer. The session
  host and its gate are made on first use; a failure is
  `claude.session_state`.
- **Permits.** The transport's semaphores are apart from the direct
  path's: one sized `max_concurrent` that every login shares when it is set,
  else one of 2 for the subscription kinds and one of 4 for the others
  (`PermitClass`), so subscription steps never get more than 2 however other
  logins' routes interleave. Each is shared by chats, goals, subagents and
  summaries; a new size takes effect for steps that start after it. The
  Codex pipe's permits work the same way, with 2 for ChatGPT logins.
- **Rate limits.** The observer keeps each `rate_limit_event`'s utilization
  per config dir and puts it on `ProviderTransport.plan_usage` (the
  five-hour window, then the most used weekly one), which `/login` and the
  `/model` detail line show; the footer keeps its fixed fields. An
  `allowed_warning` streams one notice per window and reset time, from the
  first step whose events reach a user: a summary or compaction step
  (`report_notices` off) keeps the usage and leaves the warning. A
  `rejected` event fails the step `QuotaExhausted` with `resets_at`.
- **Notice.** The first route per config dir, kind and notice version
  carries the one-time notice (`claude.session_notice`), as does a route
  that loads user settings (`claude.session_user_settings`, keyed by the
  variable). `notices::Offers`, shared with the Codex pipe, keeps an offered
  notice due until a client fetches a `TurnPreview` holding it, and records
  only digests in `$QUIP_STATE/provider-notices.json`. `quip provider show`,
  `session` and doctor repeat its text on request, and `quip setup` lists a
  served login as `Claude: ready, Claude subscription via Claude session`
  with the text under it, before asking whether to show Claude's models.
- **Tests.** The selection matrix, the notice, the route's settings, the
  `auth status` cache and its rerun, and rate-limit events are unit tests in
  `quip-runtime` (`claude_session.rs`) against the fake `claude` with a
  temporary `HOME`, `CLAUDE_CONFIG_DIR` and state; the observer is in
  `crates/quip-models/tests/claude_session_gate.rs`; the CLI's lines and the
  print and JSON notice are tested in `quip-cli` with temporary dirs. A
  daemon test (`turn_execution/claude.rs`) takes the notice from a
  subscription chat's route through the executor to the turn's preview and
  `notices_delivered`, against the fake `claude` with a claude.ai answer.

### Provider commands

`quip provider` reports what a chat started in the current directory would
use, resolved in the invoking process from Claude Code's files and the
environment, as the daemon does. It prints labels only: variable names,
settings layers, the endpoint host and the base URL without its userinfo or
query, never a credential value.

```sh
quip provider list [--json]
quip provider show claude|codex [--cwd DIR | --session ID] [--json]
quip provider check [claude|codex] [--cwd DIR]
quip provider session claude [--cwd DIR] [--json]
quip provider doctor claude|codex [--cwd DIR] [--release]
```

For Claude, `show` adds the Claude-session transport (`session` in
`--json`: the rule's choice, the login kind and label, the profile, the
binary and the one-time notice's text) and repeats the notice.
`check` and `doctor` add `providers.claude.transport`, `.session_version`
(older than 2.1.299 fails, untested is a notice), `.calibration` (the
binary's record), `.hooks` (managed hooks run in every step), and
`.leftovers` (an ended daemon's step directories, whatever the settings);
`doctor` adds `.session_notice`. `session claude` gathers the status (in
use, blocked, off, or why not used), the reason, the settings, the login,
profile, binary, permits and audit, these lines, the notice, and how to
turn the transport off, or on when it is off; it sends nothing.

For Codex, `show` adds the transport, the daemon socket's state, the login
the pipe read, the global AGENTS.md block (path, size, SHA-256 prefix) and
any `[otel]` table, without connecting. `check` and `doctor` connect when
the socket is there: `providers.codex.daemon` (version, tested or not),
`.originator` (a notice when Quip set it), `.agents`, `.otel` and
`.leftovers`; `doctor codex --release` releases the threads an ended Quip
left (`providers.codex.release`).

- `list` prints one row per provider: `enabled`, a status (`ready`,
  `disabled` or `unavailable`) and a detail, which is the credential and
  host when ready and otherwise the reason with its code. It runs no Codex
  command while Codex is off.
- `show claude` names the Claude Code version, the status and reason, the
  config directory, the endpoint and the variable and layer that set it,
  each credential slot ("Bearer token  (ANTHROPIC_AUTH_TOKEN, user settings
  env)"), custom header names, an ignored project `.claude/` directory, the
  default model and its source, billing, and one line per model with its API
  window, default ceiling, output limit, efforts (the default starred) and
  images. `--session ID` shows what that chat resolved, from the daemon.
  It exits 3 when a chat started there would not list Claude, which
  includes `[providers.claude] enabled = "off"`, and 7 for a missing
  directory or unknown chat.
- `check` runs the explicit checks and prints `[ok|notice|failed] name
  detail` lines: `providers.claude.cli`, `.version` (oldest supported 2.1.0,
  tested 2.1.340), `.credential` (or `.guard` for a refused token),
  `.login` (`claude auth status --json`, compared with Quip's slots; a
  subscription login refines `no_usable_credential`), `.reachable`,
  `.project`, `.managed`, `.tls` and `.config`. Reachability is one free
  `GET /v1/models?limit=1` with a 5 second timeout: 200 is reachable, 404 is
  reachable without a Models API, and 401 or 403 is a rejected credential.
  An answer from a host other than Anthropic's that carries
  `anthropic-ratelimit-unified-*` headers adds a `.guard` notice that the
  gateway appears to serve a subscription login upstream; nothing is
  refused.
  It exits 3 when Claude is unusable or off in settings, 8 when the endpoint
  does not answer and 9 when it rejects the credential; a 5xx is a notice.
  A login the Claude-session transport serves but whose every request its
  gate refuses (a Claude Code older than 2.1.299, or a failed calibration
  record that the detected version doesn't replace) is unusable too:
  `ClaudeReport::gate_session` applies `claude_session::standing_block`, so
  `check` exits 3 and `show`, `list`, `session`, `quip setup` and the
  daemon's resolution (`/login`, `/model`) name `claude.session_version` or
  `claude.session_calibration_failed` instead of ready. `check codex` exits
  3 the same way when the pipe serves the login and the daemon is older
  than the pipe's minimum (`codex.pipe_version`).
  With Claude off, `quip provider check` alone prints that it is disabled
  and runs nothing; `quip provider check claude` checks it anyway and still
  exits 3 when everything answers.
- `quip doctor` runs the same checks except `.login`, which it shows only
  when Claude Code disagrees. They are notices unless `enabled = "on"`; with
  Claude off the doctor prints one notice that it is disabled in settings.
  A local model whose id starts with `claude/` gets a `providers.claude.ids`
  notice, since an enabled Claude hides it.
- `show codex` names the Codex version, the status and reason, `CODEX_HOME`,
  the profile, the provider and the key that chose it, the base URL and its
  source, the credential ("Bearer token  (experimental_bearer_token of
  model_providers.gateway in ~/.codex/config.toml)"), header and query
  names, the default model, billing, the catalog source, one line per model
  (untested ones marked), and a `not yet` line for each model hidden as not
  drivable. It exits 3 when a chat started there would not list Codex,
  including `[providers.codex] enabled = "off"`.
- `check codex` prints `providers.codex.cli`, `.version` (tested 0.175.0),
  `.credential` (or `.guard` for a refused destination or token), `.login`,
  `.reachable` and the `.project`, `.managed`, `.tls`, `.guard` and `.config`
  notices. `.login` runs `codex login status` with the user's `CODEX_HOME`,
  the one Codex command Quip runs there, and only for `check` and the
  doctor; Quip keeps its leading phrase ("Logged in using ChatGPT") and
  nothing after it. When the provider needs the Codex login, the phrase
  narrows the reason (`codex.chatgpt`, `codex.api_key_login`,
  `codex.token_login`, `codex.cloud_provider` or `codex.not_logged_in`).
  Reachability is one `GET <base_url>/models` with a 5 second timeout, read
  as for Claude. The exits are those of `check claude`.
- `quip provider check` without a name checks each provider that is not off
  and prints a notice for each that is. The first failing provider decides
  the exit; with both off it exits 3.
- The doctor shows `.login` only when it narrows the reason or fails, and a
  local model whose id starts with `codex/` gets a `providers.codex.ids`
  notice while Codex is enabled.

The model flags and `--list-models` include Claude when it is enabled.
`--model` takes `claude/claude-opus-5-5`, the label `claude-opus-5-5` alone,
or `Claude/claude-opus-5-5`, and Claude Code's aliases resolve after
`claude/` or with `--provider claude` (`--provider claude --model opus:high`).
An unknown id prints Pi's error. With Codex enabled, `--model` also takes
`codex/gpt-5.5` or the slug `gpt-5.5`. The rows come from the same
in-process resolution, which reads Claude Code's and Codex's files,
credentials included, into memory only and sends nothing.

In print mode a turn that an unusable provider blocks exits 3 with
`quip: provider unavailable (claude.no_usable_credential): <guidance>` on
standard error. `--json` writes a typed record before `run_end`:

```json
{"version":1,"type":"error","run_id":"…","error":"provider_unavailable","code":"claude.no_usable_credential","guidance":"…"}
```

`rpc` returns the blocked run unchanged; its reason reads
`provider_unavailable: <code>. <guidance>`, which
`quip_types::ProviderUnavailable::parse` splits.

The CLI tests in `crates/quip-cli/tests/print/providers.rs` and
`crates/quip-cli/tests/print/codex.rs` run these commands with temporary
homes, sentinel credentials, the fake `claude` and `codex`, `FakeAnthropic`
and `FakeResponses`.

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
issue. `/login` opens Pi 1.8's "Select provider to configure:" selector
over the chat's providers, with Pi's search, keys and status suffixes:
`✓ env: ANTHROPIC_API_KEY` for a key from the shell, `✓ configured` for one
from settings, a helper or a Codex provider, `• not configured`, `• off in
settings`, or a short reason Quip can't use it, such as `• ChatGPT login
can't be used by Quip`. When the two providers authenticate differently,
each row carries Pi's tag: `[API key]`, `[account]` for a helper, `ant`
profile or Codex auth command, or `[subscription]` for a Claude
subscription, a ChatGPT login or a Codex provider that needs Codex's own
login. Enter opens the provider's panel, Pi's dialog for a provider
configured outside it: the status, then, once its first check finishes,
`quip provider show`'s fields and `quip provider check`'s lines, and the
full reason for an unusable provider. Opening a panel for the first time in
a chat checks the provider; Enter rechecks. A provider that is off in
settings is not checked until Enter, which its panel offers as "check
anyway", since the check runs its credential command and sends a request.
The daemon drops the chat's cached resolution, resolves the provider again
from the chat's environment snapshot and directory, and runs
`claude --version` and `claude auth status --json`, or `codex --version`,
`codex debug models --bundled` and `codex login status`, plus the free
reachability request, with any credential command run through the daemon's
credential cache, so the check probes with the value the chat sends. The
daemon keeps the login answer for the chat until its next Recheck: when
Quip found no credential it can use, the chat's rows, `/model` and a
blocked turn then give the narrower reason, such as `codex.chatgpt` for a
ChatGPT login, and the selector shows it. Escape goes back to the selector
the panel was opened from. `/login claude` or `/login codex` opens that
panel directly, and Escape then closes it, as Pi's does; any other argument
starts the search. Quip never signs in, and the panel shows labels, never a
credential. An older daemon refuses the check and the panel says to run
`quip restart`. `/logout` says, as Pi does with nothing
stored, that there are no stored credentials to remove, and points to
`claude auth logout` and `codex logout`. `/changelog` shows the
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
change the focused row, and Home on the slider selects the highlighted
model's default: max for a local model, 400K for a 1M Claude model. Enter saves the
rows you changed together as one change. An effort row you did not change
saves no level, so after a model switch the daemon picks the level as it does
for Ctrl+P. Esc closes the panel without saving. If another client saves
first, the panel stays open with the refreshed values. Rows you did not
change, including the model, follow the other client's save, and Enter
applies only your changes. `/model ID` switches directly when the ID matches
one model. `/effort` opens the same panel on the effort row, and
`/effort LEVEL` sets the level directly. `/thinking` keeps Pi's thinking
selector. Ctrl+P and Shift+Tab still cycle models and levels.

The launch flags choose a model and level before the chat's first turn, as
Pi's do. `--model PATTERN` takes an exact model ID or label, `provider/ID`,
`provider/label` or a pattern that matches one of the daemon's models, with an
optional `:LEVEL` suffix; Claude rows are described under
[Provider commands](#provider-commands).
`--provider NAME` narrows the search and needs `--model`. `--thinking LEVEL`
takes Pi's levels `off`, `minimal`, `low`, `medium`, `high`, `xhigh` and
`max`, and overrides the suffix. Without `--model` it applies to the chat's
current model. A level is clamped to the levels the model offers. The last of
each flag wins, including after `resume` or `continue`. The flags apply to the
chat that `quip`, `resume`, `continue`, `--session` or `--print` opens, or to
the first chat chosen in the picker, as one saved change. An unknown model,
or `--provider` without `--model`, prints Pi's error and exits 1 before the
terminal changes or piped input is read. An invalid level prints Pi's warning
and is ignored. Other subcommands refuse the flags. `quip daemon run --model`
is a different option, which names the endpoint's model.

`--list-models [SEARCH]` prints Pi's table of the daemon's models, sorted by
provider and ID: the context ceiling, the request output limit, and whether
each model offers thinking levels and images. The next argument is the search
unless it starts with `-` or `@`, and Pi's fuzzy filter matches it against the
provider and ID. The model flags' diagnostics print first. The command exits 0,
even after a model error, before piped input is read. With `--print` or
`--json` the table goes to stderr, as Pi's does in print mode, where stdout
belongs to the answer. When no daemon is running, it lists the models the saved settings
give a daemon, after any capacity receipt. With Claude enabled, the Claude rows
a chat in the current directory would list are added. If
the daemon refuses the request, a warning says so and the settings' models are
listed instead.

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
In-chat MCP server controls are in development.

### Print, piped input, and JSONL

Print mode waits for its requested turn and writes only its final assistant text
to stdout. Reasoning and tool commentary stay out of plain output. A stopped
turn can return its partial assistant text with a nonzero exit status.

```sh
"$QUIP_DEV_BIN" --print 'Explain this project'
"$QUIP_DEV_BIN" --print --session SESSION_ID 'Check the latest change'
"$QUIP_DEV_BIN" --print --model ID --thinking low 'Explain this project'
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

Every command exits with a code from one table. Print mode keeps its own
meanings for 2 to 5.

| Exit code | Meaning |
| --- | --- |
| 0 | Done; in print mode, the requested turn completed |
| 1 | Client, protocol, or other operational error, with a message on stderr |
| 2 | Usage error; in print mode, the run paused |
| 3 | Blocked or unusable: the daemon refused or the target cannot be used; in print mode, the run is blocked |
| 4 / 5 | Print mode only: the run was interrupted / cancelled |
| 6 | A choice is needed and there is no terminal or `--yes`; the message names the flag |
| 7 | Not found: a Claude Code or Codex store, a session ID, or a file |
| 8 | Unreachable: a provider endpoint or the daemon |
| 9 | A provider rejected the credentials |
| 130 | This client received Ctrl-C |

`crates/quip-cli/src/exit.rs` defines the table. A command picks a code by
returning a `CliExit`; other errors exit 1.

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
Tools and skill discovery use that snapshot when the session resumes. Every
process Quip starts for a chat (the `bash` tool, `!` commands, MCP servers and
extensions) also gets `QUIP_SESSION_ID`, the chat's id, as Codex sets
`CODEX_THREAD_ID`, and `QUIP_HOME` and `QUIP_CONFIG_HOME`, the canonical state
and configuration directories of the daemon that runs the chat. They replace
values the snapshot captured, such as those of an outer chat whose shell
started the client, so a `quip` run there reaches the daemon that knows the
chat even when that daemon was started with `--state-dir` and
`--config-dir`. None of them is a secret. Skill
discovery reads `HOME`, with optional absolute `CODEX_HOME` and
`CLAUDE_CONFIG_DIR` overrides, to find global Codex skills, global Claude skills,
and enabled user-installed Claude plugin skills. Without a captured `HOME`,
there are no implicit global skill directories.

The model initially receives a bounded metadata index of skill names,
descriptions, and paths. That index uses some context; full bodies are read only
when the model calls `load_skill` for a relevant skill. Loaded instructions are
stored with source provenance and enter the active context without duplicating
an already loaded body. Configure discovery in the `[skills]` table using
`enabled`, `codex`, `claude`, `claude_plugins`, `builtin`, `additional_dirs`,
and `disabled_skills`. Changes apply when the next turn starts, without a
daemon restart.

Quip ships one skill, `conversation-transfer`, which drives `quip session
external list`, `quip session import --from` and `quip session export --to`
([guide](interchange.md)). Its text
is embedded in the binary (`crates/quip-tools/src/skills/builtin/`). When the
daemon starts it writes the file to
`<state>/skills/builtin/<version>/conversation-transfer/SKILL.md`: the folders
owner-only (0700), the file 0644, through a temporary file and a rename, and
only when the bytes on disk differ. Discovery searches that root after every
other one, so a skill of your own named `conversation-transfer` replaces it
without a warning, and the frontmatter keeps to the Agent Skills fields Pi
accepts (`name`, `description`, `license`, `compatibility`, string
`metadata`). `builtin = false` stops both the writing and the offering, and
`disabled_skills = ["conversation-transfer"]` hides it alone. Like the other
roots, it is searched only for chats whose captured environment has `HOME`.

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
`quip-agent`, `quip-models`, and `quip-codex-pipe`. The SDK must also exclude
`quip-runtime`, the MCP client, and native search/process libraries. CI verifies
these trees and checks that only the requested root feature is enabled. Keep the
dependency exclusions current as native tools and MCP gain dependencies; the SDK
must stay usable without either implementation. The example extension builds by
itself with only `quip-tools/sdk`, and its normal dependency tree must exclude
the runtime, the Codex pipe, Tokio, the MCP client, and native search/process
libraries.

The TUI's normal, build, and development dependency trees must exclude
`quip-agent`, `quip-store`, `quip-models`, `quip-tools`, and
`quip-codex-pipe`. Its
`quip-runtime` dependency must enable exactly the `client` feature. CI builds
the TUI separately and checks all three dependency kinds so test helpers cannot
silently pull execution back into the terminal client.

`quip-external-config` has a `credentials` feature for the external
providers: the `Secret` type and Claude credential selection. The runtime
client and TUI trees include the crate without that feature, and CI checks
both. Only `quip-models`' external HTTP layer may call `Secret::expose`; the
workspace `clippy.toml` lists it under `disallowed-methods`, so a call anywhere
else fails strict Clippy. The runtime gets a chat's credential values for
redaction from `AnthropicProvider::redaction_credentials`, which reads them
there into a `quip_secrets::Credentials` set that gives no value back, so no
other crate can print one.
The configuration crate's tests run with the feature on and off, so the
credential canary passes either way:

```sh
cargo test -p quip-external-config --no-default-features --locked
```

`quip-agent` depends on `quip-external-session` for the transcript readers.
That crate stays a pure leaf: no regex, Tokio, clock or Quip server crate, so
the runtime client can keep using it. Secret redaction lives in
`quip-secrets`, whose only dependencies are `regex`, `aho-corasick` and
`zeroize`: the runtime client redacts listings with it, and `quip-agent`
re-exports it as `quip_agent::secrets` for imports and exports.

## CI and packaging

[Checks](../.github/workflows/checks.yml) runs on macOS 15 ARM64 and Ubuntu 24.04
x86_64 with Rust 1.100.0 and 1.89.0. It verifies the runner architecture, builds
and tests the workspace, checks the client and SDK configurations, builds the
example extension with only the SDK, and builds the TUI in isolation with its
normal/build/development dependency boundary enforced. On Linux it also mounts
a 64 KiB tmpfs and checks that writing a Claude Code or Codex session file
there reports the full file system and leaves nothing behind
(`QUIP_TEST_TINY_FS`).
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
