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
`[images] auto_resize` is saved for Pi's **Auto-resize images**, but nothing
reads it yet.

With `[images] block_images = true`, as with Pi's **Block images**, a model
request carries the text `Image reading is disabled.` in place of each image in
user input and tool results. Consecutive copies in one message become one, as
in Pi. The images are not read, so the image count and size limits do not
apply to them, and the chat keeps them: turning the setting off sends them
again. The daemon reads the setting before each model request, so a change
also applies to the next request of a running turn. A turn's token estimates,
its automatic compaction and `/compact` then charge each image's placeholder
text instead of its vision tokens, so a manual compaction keeps as much of the
recent tail as the next request can hold.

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

The executor's compaction policy can carry the `[context]` settings: automatic
compaction on or off, a reserve and a recent tail. A configured reserve stays
between the output limit and a quarter of the window, so compaction never
starts below three quarters of it, and a configured recent tail between one
token and a sixteenth of the window. Both are applied again when a chat ceiling
or the window a tokenizer reports lowers the window. When a configured reserve,
larger than the automatic one, leaves no room below the trigger for the system
prompt, the tool schemas and a summary, that request uses the automatic
reserve, so it runs, compacts or fails as it would without the setting. A chat
ceiling too small for the system prompt and tool schemas is judged the same
way, and the larger ceiling it names is the smallest that holds them under the
configured reserve. With automatic compaction off, a request over the trigger
is sent as it is, as in Pi. A request that would need compaction to fit blocks
instead: a token count or generation that reports the context over capacity, a
request over a size limit that compaction would clear, or an estimate that
leaves no room for the output. The run stops with "Context exceeds the model's
capacity and auto-compaction is off. Run /compact, or turn on Auto-compact in
/pi-settings." Compaction keeps the newest message or tool group, so a request
whose newest message exceeds a size limit on its own blocks with that limit
instead, as it does after automatic compaction. `/compact` still works.

The daemon reads `[context]` again whenever a turn starts, goal and child
turns included, so a saved change applies from the next turn without a
restart, and a running turn keeps the policy it started with. `/compact`
reads it when it starts, so it keeps the saved recent tail and gives way to
the automatic reserve as a turn does. The ceilings `/model` offers, the
budget a Claude Code or Codex import is fitted to, and the footer's ` (auto)`
follow the saved settings as well. The chat model state and
`GetDisplayProfile` report the policy as `context_policy`: whether compaction
is automatic, the trigger, and for the reserve and the recent tail the tokens
in effect, the configured value, and `clamp` (`backend` or `system_prompt`)
when the two differ. A chat's state gives these at the chat's ceiling and
`GetDisplayProfile` at the daemon's. Both judge the reserve against the base
and custom prompts and the tool schemas only, or against a count of them as
the next paragraph describes, so project instructions or skills can still
make one request fall back to the automatic reserve. The field is optional:
clients from before it ignore it, and the protocol version does not change.

A system prompt and tool schemas estimated above 32,768 tokens are counted by
the backend's tokenizer when the backend has one. Before its first request, a
turn sends them alone, with no messages, to the tokenizer under the turn's own
admission. A chat template that requires a user query refuses that request;
the turn then counts them with a one-character user message, whose few tokens
are charged with the prompt. The daemon keeps the count in memory for its 32
most recently used prompts, keyed by the model and a SHA-256 of the prompt as
the model reads it and of the tool-schema JSON, so later requests and
`/compact` with the same prompt and tools reuse it. A smaller prompt keeps the
estimate from its bytes, so its requests are unchanged. A count that fails
keeps the estimate too, and the same prompt is not sent to the tokenizer again
for a minute, so a backend that refuses it is not asked on every request.
The count replaces the estimate wherever compaction uses the fixed costs: the
ceiling check, the room left for history and the checkpoint. Before a turn or
`/compact` compacts, it checks that the system prompt and tools leave room for
a retried summary below the trigger: 4,096 tokens at a 16,384-token ceiling
and 8,192 from 32,768 tokens when the output limit allows. When they do not,
the turn or `/compact` stops with "The system prompt and tools take about N
tokens (estimated), leaving no room for a summary below this chat's
compaction trigger of M tokens. Shorten the custom prompt in /settings, raise
the context ceiling in /model, or use a backend that counts tokens." A counted
prompt says `(counted)` and leaves out the last suggestion. This check is
stricter than the one before it, which stopped only when the fixed costs left
no room at all and otherwise compacted with a shorter summary: on the
32,768-token llama.cpp default, a chat whose system prompt and tools take
more than 16,384 of the 24,576 tokens below the trigger, for example through
project instructions or MCP tools, now stops at its first compaction. With
automatic compaction off, a request that would need compaction stops with
this message instead of the auto-compaction one when compaction could not
make room. The ceilings `/model` offers and the turn's ceiling check use the
same rule, so every offered ceiling can compact. They, `context_policy` and
the budget an import is fitted to use the newest count for the default model
of a prompt built from the daemon's base and custom prompts, so a ceiling the
estimate ruled out becomes a choice once a turn has counted. A chat whose
project `SYSTEM.md` replaces the base text does not supply that count.
`context_policy.fixed_tokens` gives the system prompt and tool tokens in use,
and `fixed_counted` says whether the tokenizer counted them; both are
optional. Counts last until the daemon stops.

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
Setting a key to a default the file leaves out, such as
`settings set skills.builtin true`, removes it too, so a build that does not
know the key still reads the file.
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
| `client` | `auto_update`, `external_editor`, `[appearance]`, `[ui]` | In the terminal that saved it; other terminals when they start. Terminals read `[ui]` when they start, and `/pi-settings` applies its changes at once in the terminal that makes them |
| `next_use` | `lightpanda`, `[agents]`, `[mcp]`, `[extensions]`, `prompt_paths`, `[goals]`, `[images]` except `auto_resize` | The next time the daemon uses it, such as before a tool call or, for `[images]`, a model request; `[goals]` at the next daemon start's goal recovery, with no restart reported as pending |
| `next_turn` | `system_prompt`, `[skills]`, `[context]`, `[thinking]` | When the next turn starts; a running turn keeps its prompt, skills, compaction policy and thinking levels |
| `next_daemon_start` | `[execution]`, `[model_storage]`, `lightpanda_executable`, `lightpanda_idle_timeout_seconds` | When the daemon next starts |
| `unused` | `images.auto_resize` | Saved; nothing reads it yet |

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
A draft that changes only the prompt, skills, context policy, default thinking
level, goal recovery, agents, Lightpanda, appearance or update checks is saved
without restarting the daemon; new turns use a saved prompt, skills, context
policy and default level. A daemon from before live settings still restarts to
apply a prompt or skill change. When a daemon is listening but cannot be
inspected, for example because it does not answer within two seconds, a prompt
or skill change is saved and the panel reports that its application is pending.
**Appearance** (also available as `/appearance`) sets the defaults for showing
thinking blocks and expanding tool output. Ctrl-T and Ctrl-O toggle those views
in the current client.

The panel also lists the settings that new turns and goal recovery read.
**Context policy** shows `automatic compaction` or `compaction off` and opens a
page with the **Automatic compaction** checkbox and the **Reserve tokens** and
**Recent tail tokens** budgets. A budget reads `auto (N)` when the daemon sizes
it, the saved number otherwise, and `(clamped to N for this backend)` or
`(clamped to N to fit the system prompt)` when the daemon uses less. Type a
whole number from 1 to 16,777,216 or leave the field empty to restore
automatic sizing. The page's first lines give the daemon's effective limit,
where compaction starts and the counted or estimated tokens of the system
prompt and tools, read from the running daemon when the panel opens; they
describe the saved values, so a budget changed in the draft shows only its
number until it is saved. **Default thinking** shows the chosen level, or
`backend default (LEVEL)` with the backend's default level that the chat's
model state reports, as `/thinking` marks it ` · default`; a draft that drops a
saved default reads `backend default` until it is saved. It opens the list
titled `Default thinking level for new chats`: Quip's levels with their
descriptions, a level only Pi has when one is saved, such as an imported
`medium`, and **Use backend default**, which removes `[thinking].default`. The
draft's choice is marked `(current)`. **Resume goals after restart** is
`[goals].resume_after_restart`. A save of context or thinking settings reports
`Settings saved. New turns use them.` and reads the daemon's display profile
again, so the footer's ` (auto)` follows at once; a save of only the goals
setting reports `Settings saved. Goal recovery uses it at the next daemon
start.`

**Inference backend**, **MCP servers: N of M enabled** and **Extensions: N of
M enabled** open read-only pages. The backend page gives the mode, the model,
an external endpoint, the configured context and output tokens, the ceiling
the daemon uses and why, and the system prompt's and tools' tokens; change the
backend with `quip setup`. The MCP and extension pages list each entry as
enabled or disabled; change them in `[mcp.servers]` and `[extensions]` with
`quip settings edit`. **Pi appearance and session preferences**, after the
save row, closes the panel and opens `/pi-settings`. Unsaved changes are
discarded, and the transcript says `Unsaved Quip changes were discarded.`
"Terminal preferences" below describes `/pi-settings`.

With managed oMLX, `/settings` also selects the model, sets the RAM-limited
instance count, and sets the idle unload interval in seconds. Use `0` to keep
models loaded while the daemon runs. When you select a model whose weights are missing,
choose **Save and apply changes** to download and verify it. The panel shows
bytes, speed and ETA. Esc cancels the transfer and keeps the draft. Saving
again resumes a partial download when the source still matches.

Managed edits use the setup transaction. If active work prevents the service
from stopping, the draft stays open so you can retry. If the new service
fails to start, Quip restores the prior settings and service. Foreground
daemons apply saved `next_daemon_start` changes on restart. External inference uses its own model
alias, instance count, and unload policy. Select a catalog entry for the
command to switch to managed oMLX.

Until the setup transaction finishes, it keeps the settings documents from
before and after the change in a private record, `service/setup.json` in the
config directory. Rerun `quip setup` after an interruption to finish or undo
the change. The record may be four times the settings document limit plus
512 KiB, so it holds two documents of any allowed size. Builds before this one
limit it to 512 KiB. They refuse a larger record with `service ownership check
failed: service file exceeds its size limit` and change nothing, so recover an
interrupted setup before rolling back to such a build.

`quip doctor` checks local setup and prints the saved settings revision,
the revision loaded by the daemon, whether later saves are in effect or which
paths wait for a restart, service and socket status, and the
readiness of the configured model and tools. Its read-only checks include
the cached verification receipt for managed model files and the startup
configuration for an external endpoint. `quip doctor --json` emits the same
report for scripts. Failed checks exit with status 1. Notices such as a fresh
configuration or a stopped daemon exit with status 0 when all other checks pass.
When the running daemon paused goals at startup because
`goals.resume_after_restart` is false, a `goals` notice says how many. The
count describes that startup, so the notice stays while the daemon runs, even
after the goals have been resumed, and its hint covers only goals still paused.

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
`block_images`). The daemon applies `[context]` at the next turn, as the
compaction section above describes, and `[thinking]` at the next turn, as the
chat model section below describes. It reads `[goals]` when it starts, as
"Persistent goals" below describes, and `[images] block_images` before each
model request, as the image section above describes. Chat terminals read
`[ui]` when they start, and `/pi-settings` changes it at once, as "Terminal
preferences" below describes.
`images.auto_resize` is validated and saved, but no behavior reads it yet, and
its apply class is `unused` until one does. Defaults are never written. The
same rollback limit applies: a build from before these tables refuses a file
that contains one, even an empty one, and names it, so remove them before
rolling back. A build that has the tables but does not read `[ui]` accepts the
table and ignores it, and reports its apply class as `unused`.
`[thinking].default` takes any of Pi's levels, `off`, `minimal`, `low`,
`medium`, `high`, `xhigh` and `max`. A build from before that refuses a file
whose default is `minimal`, `medium` or `max` with "invalid settings: unknown
fields or invalid field types" and leaves the file unchanged, and its daemon
will not start; set the default to `off`, `low`, `high` or `xhigh`, or remove
it, before rolling back.
A build from before goal recovery read `[goals]` accepts
`resume_after_restart = false` without an error but ignores it, so its daemon
resumes every running and waiting goal when it starts. Before rolling back to
one, pause each goal that should stay stopped with `quip goal SESSION_ID pause`
or `/goal pause` in its chat; `quip stop --force` pauses only the goals whose
turns are running, not those waiting for a retry.
A build from before image blocking read `[images]` likewise accepts
`block_images = true` without an error but sends every image in a chat's
context to the model. After rolling back to one, continue only chats whose
images may reach the model, and attach no images that must not.
`applied-settings.json` keeps its own record format, version 1, so a rolled-back
daemon still reads it.

A chat that uses a global `SYSTEM.md` keeps its text in a separate system
prompt section on each branch. A build without `SYSTEM.md` support sends that
section after the built-in instructions instead of in their place, so the chat
gets both. To avoid that, remove `SYSTEM.md` and, before rolling back, run a
turn on every branch that used it, in forked chats too. Removing the section
from one branch leaves it on the others, so a branch that has not run since
the file was removed still sends both prompts on the older build.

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
If a qwen-pi `settings.toml` value falls outside Quip's supported range, setup
reports the validation error before activation. The source installation stays
available for chat import.

Setup also reads Pi's `settings.json` in the qwen-pi runtime's `pi` directory
and maps these keys:

| Pi `settings.json` | Quip setting |
|---|---|
| `externalEditor` | `external_editor` |
| `defaultThinkingLevel` | `[thinking] default` |
| `modelThinkingLevels["PROVIDER/ID"]` | `[thinking.models]` entry `ID`, when `ID` is a model in Quip's catalog |
| `compaction.enabled` | `[context] auto_compaction` |
| `compaction.reserveTokens`, `compaction.keepRecentTokens` | `[context] reserve_tokens`, `keep_recent_tokens`, except qwen-pi's bundled 65,536 and 16,384, which keep Quip's budgets |
| `hideThinkingBlock` | `[appearance] hide_thinking` |
| `quietStartup`, `doubleEscapeAction`, `treeFilterMode`, `editorPaddingX`, `autocompleteMaxVisible`, `tuiMode` | `[ui] quiet_startup`, `double_escape_action`, `tree_filter_mode`, `editor_padding_x`, `autocomplete_max_visible`, `tui_mode` |
| `images.autoResize`, `images.blockImages` | `[images] auto_resize`, `block_images` |

A mapped value replaces Quip's. A `modelThinkingLevels` entry replaces only
the level of its own model, and the provider before the slash does not
matter; if two providers give one model different levels, the first applies.
A key is read only inside its object, as Pi reads it, so a top-level key
such as `"compaction.enabled"` is an unknown key. qwen-pi's bundled compaction
budgets equal Quip's automatic reserve and recent tail at 1,048,576 tokens, so
for them a stock installation keeps the automatic budgets and a budget already
saved in Quip stays; the review lists them as unmapped with the reason
`(qwen-pi default)`. Pi's other keys are listed as unmapped. A value Quip
cannot take is listed as unmapped with the reason, such as
`pi.editorPaddingX (out of range)` for a padding of 5; a name Quip does not
know, such as an unknown tree filter, is out of range too. Quip keeps its own
setting for such a value, and nothing is clamped. The review names a
`modelThinkingLevels` key only when its model is in Quip's catalog or is
qwen-pi's `local-qwen4` alias, and shows a provider that is not a plain name
as `<provider>`. Any other key, which can name a private provider, endpoint
or model, is listed as `pi.modelThinkingLevels.<model>`. qwen-pi names its
model `omlx/local-qwen4`, which Quip calls by its catalog ID, so a level Pi
saved for it is listed as `(not a Quip model)`. Set it again with
`quip settings set 'thinking.models."qwen4-abliterated"' LEVEL`, or
`qwen4-standard` for the standard model. A value of the wrong JSON type stops
the review with an error that names its key, such as
`Pi settings.json: pi.editorPaddingX has the wrong JSON type` for a string
padding; a file that is not a JSON object stops it as malformed. A JSON
`null` counts as an unset key. Setup saves the imported values through the
settings store, which changes only those keys of an existing settings file and
keeps its comments.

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
and their parameters, with a global `SYSTEM.md` in place of the built-in
instructions it replaced; later system entries show the sections and tools
they change. Tool calls are collapsible and show their results. A result pairs with
the latest earlier call that has the same ID and no result yet. A failed model
attempt ends with Pi's `Error:` line and the provider's diagnostic, after a box
naming each tool call it had started; other
interrupted output ends with `Interrupted (not executed)` and its reason. A checkbox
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
  local protocol 2, and those from before the chat model catalog and Claude
  Code and Codex transfers use protocol 3; this build uses protocol 4. A
  protocol 3 daemon answers every request from this client, new actions
  included, with a version mismatch, which the client reports with a hint to
  run `quip restart`. Only daemons from before protocol 3 close the connection
  on a request they cannot read; the client reports that with the same hint. A
  terminal still open from an older build gets a mismatch from an updated
  daemon; open it again. Run `quip restart` after updating.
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
`codex debug models --bundled`, the only commands Quip may spawn. They log
their arguments and home to `$FAKE_CLI_LOG` and fail unless the home is a
fresh, empty directory. Like the real one, the fake `codex` prints a catalog
larger than 64 KiB, which is why the bundled query may print up to 16 MiB while
a version query may print 64 KiB.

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
costs and 8,000 tokens for the first turn. The custom prompt in the fixed
costs and the `[context]` reserve behind the trigger are those that saved
settings give the next turn, read again at the inspection and at the commit,
so a change saved in between converts the import again. Each image costs the
most vision tokens one image can take, or while `[images] block_images` is
on, the placeholder text that replaces it. A
daemon without inference fits to a 64 Ki-token chat. `--fill` (0.2 to 0.95, default 0.5) and `--budget-tokens`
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
as other migrations do), through any earlier versions it has not reached;
journals that never import one keep their current schema, at most 11. The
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
Codex's legacy item shapes.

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
| 8 | Unreachable: no daemon is running. |
| 9 | Reserved: a provider rejected the credentials. |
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

To keep goals stopped after a restart instead, set `resume_after_restart =
false` in `[goals]`, for example with `quip settings set
goals.resume_after_restart false`. When a daemon starts with that setting, it
settles the attempts the previous daemon left and then pauses every goal that
is running or waiting, timed retries included, before it claims any of them. A
goal the user paused, a blocked goal and a finished goal keep their state. Each
pause is its own journaled goal operation whose reason is `RuntimeStopped`, the
reason `quip stop --force` records, so a crash during startup leaves the
remaining goals for the next start, which skips those already paused. The
daemon logs `N goals paused at startup because goals.resume_after_restart is
false`, and `quip doctor` reports the same count while that daemon runs. Resume
each goal with `quip goal SESSION_ID resume` or `/goal resume` in its chat. The
daemon reads the setting only when it starts, so a save takes effect at the
next start; it is not reported as a pending restart, since restarting is what
it controls. A daemon started without a settings file resumes goals.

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
| Esc twice within 500 ms | On an idle chat with an empty draft, open `/tree`, `/fork` or nothing, as `[ui] double_escape_action` sets |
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
`/pi-settings` opens Pi's settings list, which "Terminal preferences"
describes, and `/appearance` opens the Appearance page of `/settings`.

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
The effort row lists the levels of the highlighted model and marks the level
the chat would get on it. Left and Right change the focused row, and Home on
the slider selects max. Enter saves the rows you changed together as one
change. An effort row you did not change saves no level, so after a model
switch the daemon picks the level as it does for Ctrl+P, which is the level
the row showed. An effort row you changed saves its level with a model
switch, even a level the chat already has, unless the new model offers only
one. Esc closes the panel without saving. If another client saves first, the
panel stays open with the refreshed values. Rows you did not change,
including the model, follow the other client's save, and Enter applies only
your changes. `/model ID` switches directly when the ID matches one model.
`/effort` opens the same panel on the effort row, and `/effort LEVEL` sets the
level directly. `/thinking` keeps Pi's thinking selector, with Pi's
"Shift+Tab cycles thinking levels in-session" line and key hint, and it marks
the default level, the chat model state's `thinking_default`, with ` · default`.
Enter sets the chat's level. Ctrl+S, as in Pi, also saves the selected level
as `[thinking].default`. Pi sets the session's level and then queues the
settings write without waiting for it, so Quip sends the chat's change at
once, as Enter does, and writes the default beside it. The chat's model
controls wait only for the change's receipt, never for the settings file, so a
write that waits for the settings lock while `quip setup` or a settings
activation holds it does not hold them. Once both the receipt and the write
are in, the status reads `Default thinking level: LEVEL`, or `Thinking level:
LEVEL · default not saved: REASON` when the write fails; the chat's level is
set either way. A saved default makes the client read the chat's model state
again, so the selector marks it. A refused chat change, or another model
change made while the write waits, reports itself instead. Ctrl+S never writes
`[thinking.models]`. The write changes only that key in the settings file,
keeping comments, and goes to the newest saved revision: when another writer
saves between its read and its write, it reads again, up to three more times.
Preference writes land in the order they were made, as Pi queues its settings
writes, so a second Ctrl+S saves the second level. Without a settings file the
write is refused and creates none; a save from `/settings` or `quip settings
init` creates the file. Ctrl+P and Shift+Tab still cycle models and levels.

A chat without a level of its own uses the level saved for its model in
`[thinking.models]`, when that is one of Pi's levels, else `[thinking].default`,
else the backend's default, `high`. Each is clamped to the levels the model
offers as Pi clamps them: the level itself, else the first offered level above
it, else the nearest below. On Quip's models `minimal` gives `low`, `medium`
gives `high` and `max` gives `xhigh`. A chat's own level is clamped the same
way, and a model without levels gets none. A `[thinking.models]` value that is
not one of Pi's levels, such as an external provider's effort name, is kept
but ignored here. As in Pi, a model switch in a chat that does not also set
a level, such as Ctrl+P, `/model ID` or a `/model` save with the effort row
unchanged, drops the chat's own level when a saved level or default applies
to the new model. The chat then follows the saved levels, so a later save
reaches it. Otherwise the chat keeps its own level, saved clamped to the new
model as Pi saves it, so the next switch starts from the clamped level; a
model without levels leaves `off`. A switch that sets a level keeps it. The
launch flags differ, as Pi's do: `--model` without a level on a chat with its
own level, after `resume`, `continue` or `--session`, keeps that level clamped
to the model, as Pi keeps a resumed session's level. The daemon reads
`[thinking]` again when each turn starts, so a saved change applies from the
next turn without a restart, and a running turn keeps its levels. A chat's
model state reports `default_thinking`, the level the chat gets on its current
model without its own, and `thinking_default`, the saved default as saved, or
the backend's default, which Pi's selector marks. Its `switch_thinking` gives
the level a switch to each other model with levels would leave the chat,
which `/model` shows. `GetDisplayProfile` reports the level a new chat gets on
the daemon's default model. Besides Ctrl+S in `/thinking`, save them in the
settings file or with `quip settings set thinking.default medium` and
`quip settings set thinking.models.ID LEVEL`, quoting an ID that contains a
dot, or choose a model's level under **Default thinking level per model** in
`/pi-settings`.

The launch flags choose a model and level before the chat's first turn, as
Pi's do. `--model PATTERN` takes an exact model ID, `provider/ID` or a pattern
that matches one of the daemon's models, with an optional `:LEVEL` suffix.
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
give a daemon, after any capacity receipt, without resolving a credential. If
the daemon refuses the request, a warning says so and the settings' models are
listed instead.

Each chat uses the daemon's effective context ceiling unless you choose a
smaller one. The slider offers powers of two up to the ceiling, labeled in the
footer's token format (66k for 65,536). It starts at the smallest size from
16,384 tokens whose compaction trigger, under the saved `[context]` reserve,
holds the base and custom prompts and the native and coordinated-agent tool
schemas with room for a retried summary, so a chat at any offered size can
compact. Quip's own prompt and tools take about 10,000 tokens, which leave a
16,384-token ceiling's 12,288-token trigger no room for its 4,096-token
retried summary, so the slider starts at 32,768 tokens. Project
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

A model request that fails shows as Pi shows a failed reply: whatever the model
sent before the failure, then a red `Error:` line with the provider's
diagnostic. A tool call the failed reply had started appears as a red tool box
whose result is that diagnostic, without a separate `Error:` line; the call
never runs, and no tool result pairs with its box. The box names the tool only:
unlike Pi, which also shows the arguments the call had received, Quip keeps
those partial arguments in saved history. Interrupted output that is not a
model failure, such as a reply cut off by Esc, keeps its "Interrupted assistant
output (not executed)" header. While the daemon waits to retry a failed
request, the row above the editor reads
`Retrying (1/2) in 2s... (escape to cancel)` in Pi's words, with the spinner in
the theme's warning color, and counts down from the delay the daemon scheduled.
A client that attaches during the wait shows the seconds that remain. Esc
cancels the wait as it interrupts any turn. When the retries end without an
answer, Pi's `Error: Retry failed after 2 attempts: …` line follows, or
`… Retry cancelled` after Esc, below the attempt the run saved last. Like Pi's,
that line is not saved, so only a client that watched the retry shows it. The
resume picker marks a chat that waits to retry `retrying`. The daemon does not
retry failed requests yet, so today only the `Error:` lines appear, and a
failed request blocks the turn as before.

Use `--tui-mode=regular`, or `[ui] tui_mode = "regular"` in settings, to keep
the chat on the main terminal screen. The flag wins over the setting. The
resume picker opens on that screen before entering the default fullscreen
chat. `quip resume` opens the All view
when another project has a running or waiting chat. Use Tab to switch scopes.
In-chat MCP server controls are in development.

### Terminal preferences

Chat terminals read the `[ui]` table of `~/.quip/settings.toml` when they
start. The keys and values are Pi's. `/pi-settings` changes them at once in
the terminal that runs it, as Pi's settings list does. `quip settings set`, as
in `quip settings set ui.quiet_startup true`, or an edit of the file changes
them for terminals started afterward; an open chat keeps the values it started
with. If the settings cannot be read, the terminal uses the defaults and says
why once a chat opens.

| Key | Values | Effect |
|---|---|---|
| `tui_mode` | `fullscreen` (default), `regular` | The screen chat uses. `--tui-mode` overrides it for one launch |
| `double_escape_action` | `tree` (default), `fork`, `none` | What two Esc presses less than 500 ms apart do on an idle chat with an empty draft. As in Pi, Esc during a turn still interrupts it, and Esc with a draft opens nothing |
| `tree_filter_mode` | `default` (default), `no-tools`, `user-only`, `labeled-only`, `all` | The filter `/tree` opens with. The filter keys still change it, and `/fork` lists every user message |
| `quiet_startup` | `false` (default), `"header"`, `true` | `"header"` keeps the logo, version and key hints but never lists the loaded `[Context]` and `[Prompts]`, even with Ctrl+O. `true` draws no header. Both show `[Resource diagnostics]` and `[Extension issues]` below the header, or at the top of the chat without one, whether or not Ctrl+O is pressed, as Pi does. With `false`, they still appear only when Ctrl+O expands the header |
| `editor_padding_x` | 0 (default) to 3 | Columns of space on each side of the draft and the completion menu, narrowed on a small terminal as Pi narrows them. As in Pi, a cursor at the end of a full row stands in the right padding, or without padding in the last column, instead of starting a new row |
| `autocomplete_max_visible` | 3 to 20, default 5 | Rows the completion menu shows. Page Up and Page Down move its selection by that many |

`/pi-settings` opens Pi's settings list in place of the editor, with the rows
Quip implements in Pi's order: **Auto-compact** (`[context] auto_compaction`),
**Block images** (`[images] block_images`), **Editor padding**,
**Autocomplete max items**, **Hide thinking** (`[appearance] hide_thinking`,
the switch on the Appearance page), **Quiet startup**, **Double-escape
action**, **Tree filter mode**, **Default thinking level per model**
(`[thinking.models]`) and **TUI mode**. Pi's other rows join at their
positions when Quip has what they change. Typing filters the rows. Up and Down
move and wrap, Page Up and Page Down move by ten, Enter, or Space with an empty
search, takes the row's next value, and Esc or Ctrl+C closes the list. In
fullscreen the wheel moves the selection and a click changes the row. Hide
thinking and TUI mode show what the terminal shows, as Pi's list does; the
other rows show the saved values, read again each time the list opens.

Each change applies at once and is saved at once, one save at a time, and a
newer change to a key replaces its save that has not started. Auto-compact
changes the footer's `(auto)` and the next turn's compaction, Block images the
next model request, Editor padding and Autocomplete max items the editor and
its menu, and Hide thinking the transcript. The double-Escape action and the
tree filter apply when they are next used, and Quiet startup when a terminal
next starts, as in Pi. TUI mode switches the layout and says `TUI mode:
regular` or `TUI mode: fullscreen`; while transcript search, the model panel,
`/settings`, `/tree` or a dialog is open, the row keeps its value and the
status says `Close active overlays before changing TUI mode`. Leaving
fullscreen returns to the regular screen as it was, and the chat continues
below it. Quitting from fullscreen after a switch prints the chat over that
regular screen, so the scrollback holds it once. Successful saves print
nothing else. A save goes through only while the file still holds the value
the list showed: if another client changed that key, the row and its effect
revert and the status says `Settings changed elsewhere. Reopen /pi-settings.`
Any other failure reverts them with `Could not save settings: <reason>`. Saves
still running when the list closes finish, and report a failure the same way.
Quitting waits up to five seconds for the saves not finished yet.

**Default thinking level per model** opens Pi's two-step submenu. Step 1
lists the chat's models as `<id> [<provider>]`, the chat's model first, then
the daemon's default model, then by provider, with a model's saved level as
its description; typing filters them. Step 2 lists the model's levels, or
`off` alone for a model without reasoning, with `✓` on the saved one, and
`(clear override)` when one is saved, which names the global default it
reverts to. Choosing a level saves `[thinking.models]` and returns to step 1;
Esc on step 2 returns to step 1, and Esc on step 1 returns to the list, whose
row reads `none` or `N configured`. A level chosen for the chat's model also
becomes the chat's level, and clearing it gives the chat the global default
clamped to the model's levels, as Pi does, without a status. When that save
is refused, the chat returns to the level it had, unless its level changed
again in the meantime. Clearing the last level removes the emptied
`[thinking.models]` and `[thinking]` tables unless a comment is attached to
them. Without models from the daemon, step 1 shows `No models available` and
says to start the daemon or run `quip setup`.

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
A run in a `run_changed` event or the `run_end` record carries `model_retry`
once a model request has failed transiently, even with retries off: the retry
`attempt`, the policy's `max_attempts`, the latest failure's `cause` when it was
transient, the sanitized `error`, and a `status` whose `state` is `scheduled`
(with `delay_ms`, `scheduled_at` and `eligible_at` in Unix milliseconds),
`requesting` (with `started_at`), `failed` (with `final_transient`),
`cancelled` or `interrupted`. An accepted response
clears it. A failed attempt in an `interrupted_assistant` node carries
`failure` with the diagnostic, its cause and the retry it scheduled.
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
| 8 | Unreachable: no daemon is running, or a provider endpoint did not answer |
| 9 | A provider rejected the credentials |
| 130 | This client received Ctrl-C |

`crates/quip-cli/src/exit.rs` defines the table. A command picks a code by
returning a `CliExit`; other errors exit 1. Every command that needs a running
daemon, print mode and the interactive chat included, exits 8 when no daemon
listens at the state directory's socket.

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
daemon starts, or at the first turn after saved settings turn the built-in
skills on, it writes the file to
`<state>/skills/builtin/<version>/conversation-transfer/SKILL.md`: the folders
owner-only (0700), the file 0644, through a temporary file and a rename, and
only when the bytes on disk differ. Discovery searches that root after every
other one, so a skill of your own named `conversation-transfer` replaces it
without a warning, and the frontmatter keeps to the Agent Skills fields Pi
accepts (`name`, `description`, `license`, `compatibility`, string
`metadata`). `builtin = false` stops both the writing and the offering, and
`disabled_skills = ["conversation-transfer"]` hides it alone. Like the other
roots, it is searched only for chats whose captured environment has `HOME`.
The key is written only while it is `false`. A build from before the built-in
skills refuses a file that has it, so turn it back on, or remove it, before
rolling back to one.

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

Pi's system prompt files work as user overrides. A global `SYSTEM.md`
replaces Quip's built-in instructions, and a global `APPEND_SYSTEM.md`
follows the custom system prompt. Quip reads each from `~/.quip`, or from
the Pi agent directory when `~/.quip` has none. Only the first file that
exists is used, so an empty `~/.quip/SYSTEM.md` keeps the built-in
instructions even when the Pi agent directory has a `SYSTEM.md`. A
delegated agent's assignment follows `SYSTEM.md` as it follows the built-in
instructions. In the directory where you launch the chat,
`.quip/APPEND_SYSTEM.md`, or `.pi/APPEND_SYSTEM.md` when there is no Quip
file, is read like an instruction file and comes before the other
instruction files. A project `SYSTEM.md` is not used, because it would
replace Quip's own instructions; the startup header reports it as a
diagnostic. Each file may be up to 64 KiB. Quip skips a larger, unreadable,
or non-UTF-8 file with a diagnostic and uses the next candidate.

Instructions therefore take precedence in this order: Quip's built-in
instructions or the global `SYSTEM.md`, the custom system prompt, the
global `APPEND_SYSTEM.md`, the project `APPEND_SYSTEM.md`, the instruction
files, and then the user's task. Pi uses a single `APPEND_SYSTEM.md`, the
project's in a trusted folder, where Quip applies both. Pi replaces its
prompt with a whitespace-only `SYSTEM.md` and adds a whitespace-only
`APPEND_SYSTEM.md` as an addendum; Quip ignores both, although `[Context]`
still lists them. Edits to these files take effect when the chat next
executes. Ctrl+O lists the selected system prompt files first under
`[Context]`, as Pi does.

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

`quip-external-config` has a `credentials` feature reserved for external
providers. The runtime client and TUI trees include the crate without that
feature, and CI checks both. Its tests run with the feature on and off, so the
credential canary passes either way:

```sh
cargo test -p quip-external-config --no-default-features --locked
```

`quip-agent` depends on `quip-external-session` for the transcript readers.
That crate stays a pure leaf: no regex, Tokio, clock or Quip server crate, so
the runtime client can keep using it. Secret redaction lives in
`quip-secrets`, whose only dependencies are `regex` and `aho-corasick`: the
runtime client redacts listings with it, and `quip-agent` re-exports it as
`quip_agent::secrets` for imports and exports.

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
