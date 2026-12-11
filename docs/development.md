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
`settings update --system-prompt-stdin` for just the custom prompt. `settings
set KEY VALUE` changes one setting and keeps the rest; it accepts
`execution.qwen4_ple_ssd_offload` (`true` or `false`, managed oMLX only) and
names that key when refusing any other. CLI edits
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
and sets the idle unload interval in seconds. Without a capacity measurement
for this Mac and profile, the instance picker offers the counts the RAM limit
allows; a changed count is saved as a pin, and saving an automatic count
unchanged keeps it automatic. With one, the row reads `Automatic (2)` or `2
(saved; recommended 2)`, and the picker lists **Automatic** and each count up
to the RAM limit with what the measurement's report says of it: `2: 1,048,576
measured`, `1: 1,048,576 predicted`, or `3: unavailable, …` with the reason,
which the picker refuses. The RAM limit stays the upper bound even when the
report predicts more. **Automatic** removes a saved count and runs the count
the measurement ran with until a full probe measures the recommended one, so
after a probe under the `instances = 1` that earlier releases saved, it reads
`Automatic (1 until a probe; recommended 2)`. Choosing a count other than
the measured one asks first: `Changing instances invalidates the capacity
measurement. Quip uses 262,144 until it is measured again (about 8 minutes,
usually under 20, at most 45).` Choosing **Automatic** while it would run
another count than the recommended one asks too: `Automatic runs 1
instance, the measured count, until a probe measures the recommended 2
(about 8 minutes, usually under 20, at most 45).` The duration is the one
`quip probe` plans for the backend. **Apply and
probe** saves and applies the draft through the settings transaction and
then asks the daemon that runs it for a probe that lets running turns finish
(`quip probe --status` follows it): a context-only probe at a saved count,
and a full probe, which chooses the count, for **Automatic**. A foreground
daemon, which applies settings only when restarted, is not probed, and the
message names the probe to run after the restart. **Apply** saves and
applies without a probe, and **Cancel** returns to the counts. Use `0` to
keep models loaded while the daemon runs. When you select a model whose weights are missing,
choose **Save and apply changes** to download and verify it. The panel shows
bytes, speed and ETA. Esc cancels the transfer and keeps the draft. Saving
again resumes a partial download when the source still matches.

Managed edits use the setup transaction. If active work prevents the service
from stopping, the draft stays open so you can retry. If the new service
fails to start, Quip restores the prior settings and service. Foreground
daemons apply saved changes on restart. External inference uses its own model
alias, instance count, and unload policy. Select a catalog entry for the
command to switch to managed oMLX.

With a managed engine, **Model memory** sets how the engine holds the Qwen4
per-layer embeddings, and **Hardware probe** shows the measurement, such as
`Hardware probe: measured 2026-12-09, 589,824 tokens · Re-run`, `stale:
measured for another host or profile` or `not measured`. Enter on it opens
the plan `/probe` shows, and nothing starts before Enter there. With unsaved
changes it asks for them to be saved or discarded first, since the probe
measures the saved settings. Model memory offers **Resident**,
the default, and **SSD-backed** embeddings with what each costs. A matching
report gives its numbers: `Resident: 58.4 GiB, 589,824 tokens measured` and
`SSD-backed: 36.9 GiB, 1,048,576 measured, ~10% slower` after a probe with
`--include-offload`. Without one, the row uses the benchmark below and says so:
`36.9 GiB, ~10% slower (benchmark)`. A mode reads as measured only while a
receipt or an unexpired candidate of that run applies to it; after the
candidate expires the row gives the report's footprint without a context,
such as `36.9 GiB measured, ~10% slower`. The instance picker lists the
counts the report gives for the chosen mode. Saving uses the settings
transaction of the instance picker. When the last probe validated the new
mode at the instance count that will run, saving applies that measurement
as a receipt without probing again, and the rows keep reading that run's
report. Otherwise choosing the mode asks first, as a count does:
`SSD-backed embeddings has no measurement at this instance count. Quip uses
262,144 until it is measured (about 8 minutes, usually under 20, at most
45).` with **Apply and probe**, **Apply** and **Cancel**, and a save that
leaves the new mode at the fallback says so: `SSD-backed embeddings has no
measurement that applies, so Quip uses 262,144 tokens until a probe measures
it.` The probe
never turns SSD-backed embeddings on by itself. On Linux the row reads
`SSD-backed embeddings (always on with llama.cpp)` and cannot be changed,
since llama.cpp maps the embeddings from the GGUF file. The row and the
instance picker edit the same draft, which may later give each instance its
own mode.

`quip doctor` checks local setup and prints the saved settings revision,
the revision loaded by the daemon, service and socket status, and the
readiness of the configured model and tools. Its read-only checks include
the cached verification receipt for managed model files and the startup
configuration for an external endpoint. `quip doctor --json` emits the same
report for scripts. Failed checks exit with status 1. Notices and warnings,
such as a fresh configuration, a stopped daemon or an engine `quip engine stop`
left stopped, exit with status 0 when all other checks pass. `quip doctor
--probe` runs `quip probe` with its defaults first and then the report; it
exits with the probe's status when the checks pass. With `--json`, the probe's
`probe:` lines go to standard error, so standard output holds only the report.

The doctor's first check, `version`, and `quip --version` name the build the
same way: `quip 0.1.0-alpha.1 (7a1ba8403e19)`, the release and the source
commit shortened to 12 characters. A packager can set `QUIP_BUILD_COMMIT`
when building; a build outside a Git checkout without it says `unknown`. The
JSON report carries the same value in `commit`. With a managed backend, the
`engine` check reads the `inference-engine` intent file with the parser the
daemon uses when it starts, so the two cannot disagree: `inhibited-v1`, which
`quip engine stop` writes, is a warning (`warn`) that names `quip engine
start`, and a file the daemon would refuse fails with the daemon's own error.
Only a value this build does not know comes with the advice to remove the
file. When the state directory or the file is not private to you, or cannot
be read, the check says to fix its ownership and permissions and to keep the
file, which may hold an inhibition that keeps a shared GPU released.

The doctor's `capacity` check, which replaces the earlier `context` check,
reports the context ceiling, where it comes from and the instance count, such
as `Context ceiling 589,824 tokens (measured 2026-12-09, probe v1); requested
automatic. 1 instance (recommended 1).` The effective ceiling is the smallest
of the model limit, the backend's launch limit, a context pin, and a capacity
measurement for this host. Without a matching measurement, an automatic
managed context uses the conservative fallback: 262,144 tokens on a Mac with
128 GiB of memory or more, 131,072 on a smaller Mac and 32,768 on Linux. The
check is then a notice that names `quip probe`, as it is for a stale
measurement, with the facts that changed, one below the minimum, an
unreadable one, or a last probe that was deferred, failed, cancelled or
interrupted. A context pin or an external endpoint uses its configured limit.
The check ends with the memory mode, such as `Model memory: Resident.` With
managed oMLX in resident mode, it suggests SSD-backed embeddings when memory
limits the resident ceiling, or when another instance fits only with them,
and gives the numbers the report measured or the benchmark's, labelled as
such. Offload numbers read as measured only while the probe's offload
candidate applies; otherwise they are predicted from the measured footprint:
`Memory limits the resident ceiling of 589,824 tokens; SSD-backed
embeddings keep 36.9 GiB per instance resident instead of 58.4 GiB and allow
1,048,576 tokens (measured), about 10% slower: choose Model memory in
/settings or run `quip settings set execution.qwen4_ple_ssd_offload true`.`
`--json` adds a `data` object to the check with the effective limits, the
receipt's state, size, date and method, the pins, the fallback and whether it
applies, the stale fields, the last run, and `health`, the limits the last
engine launch recorded in `applied.json` and whether it used this receipt.
GPU UUIDs in the check, in text and JSON, keep only their last four
characters, such as `…6789`, because doctor output gets pasted into bug
reports. `quip status` adds the same summary as `data.capacity`, such as
`Capacity: 589,824 tokens (measured 2026-12-09) · 1 instance · memory:
Resident · no probe running` or `Capacity: probe validating 589,824 tokens, step 5/5, ETA 1:42`,
and prints it at a terminal; it asks the daemon and reads the files when the
daemon does not answer. Measurements are receipts in the private state
directory under `capacity/`, one per backend and model. Each records the
largest stable context, its date, and the profile it applies to:

- the host: a digest of the platform, memory, and processor and GPU models,
  plus the macOS major version and `iogpu.wired_limit_mb` on a Mac, or each
  GPU's UUID and the NVIDIA driver version on Linux;
- the backend release, with a digest of the launch settings that change what
  the backend allocates, apart from the context and output sizes. For
  llama.cpp it also names the server binary and the CUDA runtime, and the
  digest covers the installed tier's files and the rules that judge a load
  fully on the GPU;
- the model weights and, for GGUF weights, the installed quantization tier;
- the instance count and PLE offload.

Quip reads these facts without running another program: on a Mac from
sysctl values, on Linux from `/proc`. On Linux, the GPU UUIDs come from the
driver's `/proc/driver/nvidia/gpus/*/information` files. Without a persistence
daemon, the driver lists a UUID only once something has opened the GPU since
boot. When one is missing, Quip opens that GPU's device file once, as
`nvidia-smi` does, and reads the file again, so the doctor and the daemon
digest the same facts. The daemon reads the facts again each time it starts
an engine, because some change without a reboot: after `sudo sysctl
iogpu.wired_limit_mb=…`, the next engine start treats a receipt measured
before the change as stale, as the doctor does. Each process opens a GPU's
device file at most once. A process's cgroup memory limits are not host facts:
the doctor runs in the terminal's cgroup and the daemon in its service's, so
the limits would make every receipt look stale from one of them. They are read
per process, as inputs to a memory budget. Inside a container with its own
cgroup namespace, such as `docker run --memory 64g`, the container's limit sits
at the root of the visible cgroup tree, and it counts as well.

The daemon ignores a receipt for a different host or profile, or one below
the 16,384-token minimum, and the doctor reports a notice that names the
changed fields, such as `host and backend revision`. Receipts written before
the macOS and driver facts joined the host digest are ignored the same way.
An automatic instance count accepts a receipt measured with any count this
host can run, and the launch then runs that count. The daemon reads settings
when it starts. It reads a managed engine's receipt each time it starts the
engine: at daemon start, `quip engine start` and `quip engine restart`. A new
measurement therefore applies at the next engine start without a daemon
restart, while an external endpoint's applies at the next daemon start. Chats,
`/model` and the display profile show the limits of the engine generation
that launched last, also while the engine is stopped. When the running engine
or daemon uses a different ceiling, the doctor reports a notice with both
values. It says the next engine start uses the saved settings' ceiling only
when the running daemon applied exactly those settings; after a deferred or
overridden settings change it names the next daemon start instead.
`quip probe --plan` does not ask the daemon, so it gives the ceiling of an
engine start with the settings it plans. Until `quip probe` writes a receipt,
the conservative fallback applies.

Capacity values in the settings file are pins, and a missing value is
automatic:

- Managed oMLX `instances`: without it, one instance runs until a matching
  receipt names another count. A launch stages one model alias per instance,
  each limited to one concurrent request, and Quip routes each request to an
  alias through its own slot. Earlier releases always saved this key, so an
  existing file keeps its count as a pin, which ignores a receipt measured
  with another count. Remove the line to make the count automatic; earlier
  builds read a missing count as one instance.
- Managed oMLX `context_tokens`: a context pin from 16,384 tokens to the
  model's limit. Without it, a matching receipt's ceiling applies, or else
  262,144 tokens with 128 GiB of unified memory or more and 131,072 below.
  Earlier builds launched an unmeasured Mac at the model's 1,048,576 tokens,
  which a 128 GiB Mac cannot hold; after this change a chat above the
  fallback compacts at its next turn until `quip probe` measures the Mac.
  `quip update` says so after it activates a build whose daemon runs such a
  context, and offers the probe at a terminal unless `quip engine stop`
  stopped the engine. The automatic update that a terminal chat starts runs
  in the background and says nothing, and an update from an earlier build
  runs that build's update code, so the terminal chat says it instead: once
  for each such ceiling, when it attaches a chat or finds the relaunched
  daemon at its next refresh, it names the ceiling, the compaction of longer
  chats and `quip probe`. Other clients, such as print mode, do not. A pin
  keeps the old limit. Each launch writes the ceiling as every alias's
  `max_context_window` and the sampling default, with an output limit of an
  eighth of it, at most the model's 32,768 tokens; chat requests use the
  same limit for the chat's ceiling. The 131,072-token fallback below 128 GiB
  therefore allows 16,384 output tokens rather than 32,768, as any ceiling
  below 262,144 does. Builds before this one refuse a managed oMLX file that
  sets it, so remove the line before rolling back to one.
- Managed llama.cpp `context_tokens`: without it, a matching receipt sets the
  router's `ctx-size`, up to the model limit, and without one the shipped
  default of 32,768 tokens applies.
- Managed llama.cpp `output_tokens`: without it, `predict` is an eighth of the
  launched context, at most 32,768 tokens, so 4,096 at the default context,
  and each request asks for at most an eighth of the chat's ceiling. A pin
  sets `predict` when it is below the launched context, and otherwise the
  derived value does. It also caps every request at the pin or an eighth of
  the chat's ceiling, whichever is smaller; the pinned llama.cpp lets a
  request's `max_tokens` override `predict`. Earlier builds used 1,024, and
  setup releases before the 32,768-token default saved `output_tokens = 1024`
  explicitly, next to `context_tokens = 8192`. Setup keeps such lines, since
  it cannot tell whether you chose them, and setup and `quip doctor` explain
  how to remove them.

- Managed llama.cpp `allow_unqualified_gpu`: `quip setup --linux-candidate
  --allow-unqualified-gpu` saves `allow_unqualified_gpu = true`, and later
  setups keep it. Setup's requirement check, the engine, the probe's routers,
  `quip probe --plan` and doctor then accept an NVIDIA GPU that meets every
  requirement but is not a qualified model, and choose the same GPU. A
  measurement on such a GPU says so in its receipt's method (`llama Q3_K_M on
  an unqualified GPU`). The key is written only when set. Builds before this
  one refuse a file that sets it, so remove the line before rolling back to
  one.

An explicit value stays in the file as a pin, even when it equals the default.
Earlier builds read the other llama.cpp keys the same way, so a rollback needs
no edit for them.

`quip probe --plan` shows what the automatic probe would choose on this host.
It starts no daemon or engine and writes no file. It prints the host facts,
whether the host meets the managed backend's requirements, the capacity
receipt with the reason it is missing or stale, the pins, and the predicted
quantization tier, context and instance count with the reasons. It also prints
the fallback for an automatic profile without a matching receipt and how long
a probe would stop the model: on a Mac about 8 minutes, usually under 20 and
at most 45, and on Linux about 2 minutes per quantization and at most 20.
`--json` prints the same plan as one `quip-probe-plan-v1` object. Both forms
show each host fact as people read it, with GPU UUIDs and the host fingerprint
cut to their first 8 hexadecimal digits, so a pasted plan carries no whole
hardware ID. The receipt lookup uses the facts the plan shows. Without a saved managed backend, it plans the
profile `quip setup` would install: managed oMLX on a Mac, managed llama.cpp on
Linux. An external endpoint keeps its configured context and is not probed.

`quip probe` without `--plan` measures through the running daemon, which runs
the probe as an engine transition (below). It shows the start, follows the
run until it ends and prints the context and instances before and after:

- Scope. The default measures the context and, for an automatic count, the
  instances. `--context-only` keeps the instance count. `--instances-only`
  measures nothing on Linux and reports the one-instance bound; on a Mac it
  compares the plan's recommendation with the running count, reports a
  pinned count with `quip probe --unpin`, and runs a full probe only when an
  automatic count would change. `--include-offload` also validates PLE SSD
  offload on a Mac. The report then lists SSD-backed embeddings at every
  instance count, the measured one validated and the others planned from
  its measured footprint, each with the reason it fits or does not. A
  validated offload alternative is kept as candidate `RUN-ssd-ple`, which
  applies once the settings switch to SSD-backed embeddings, through
  `/settings` or `quip probe --apply RUN-ssd-ple`. The run's own measurement
  is kept beside it as `RUN-resident`, so switching back to resident
  embeddings within 7 days applies it again without a probe.
- Start. `--at-turn-boundary` is the default; `--when-idle` and
  `--at-request-boundary` choose the other policies, and `--wait 90s`, `10m`
  or `1h` bounds the drain (10 minutes by default, at most an hour).
- `--dry-run` measures and keeps a candidate receipt under
  `capacity/candidates/`, applying nothing, and names `quip probe --apply
  RUN`. `--apply RUN` installs that candidate without measuring while it is
  under 7 days old and matches the host and profile; it still drains, stops
  and relaunches production, and a failed launch restores the previous
  receipt.
- `--resume` checks before the start that the last run kept a load and
  calibration of this profile from the last 7 days, and fails without them;
  any run reuses them anyway, so the flag sends nothing to the daemon.
- `--status` prints the capacity in use and the latest run. `--cancel`
  cancels the running probe, follows it to its end and exits 0; with no run
  it says so. A second `quip probe` while one runs follows that run instead
  of starting another, with or without a start policy or `--wait`. With
  `--apply`, `--dry-run`, `--context-only` or `--include-offload`, which the
  running probe would not honor, it starts nothing and exits 3, naming the
  run, including when another client's probe starts between its status
  request and its start.
- `--unpin` removes pins earlier setups wrote, through the settings
  transaction (`ServiceManager::activate_settings`), so the service daemon
  restarts with the change and rolls back if the new one fails: managed
  llama.cpp's explicit `context_tokens` of 8,192 or 32,768, or one equal to
  the matching measurement, and a Mac's `instances = 1`, which earlier
  releases always saved. It names each line first and asks at a terminal.
  Elsewhere it needs `--yes`; without it, it names the lines and the command
  and changes nothing. A daemon that refuses to stop for running work leaves
  everything as it was, and so does a running capacity probe, which the
  transaction's stop would cancel: `--unpin` asks the daemon for its probe
  run first and sends no stop while one runs. It retries after 2 seconds,
  then twice as long each time up to 30, for `--wait` (10 minutes by
  default). Still busy then, it says nothing changed and exits 3; Ctrl-C
  while it waits to retry stops it with nothing changed and exits 130.
  Without a service daemon only the file changes, and the settings apply
  when the daemon starts. A run whose result conflicts with a pin prints the
  proposal. When an earlier setup wrote that pin, it offers the removal at a
  terminal, where Ctrl-C answers no, or applies it with `--yes`; without a
  terminal it names `quip probe --unpin --yes`. A pin you chose stays for
  `quip settings edit`.
- Output. At a terminal a spinner shows the step and ETA and keeps each step
  the run moved on from as a line. The progress does not say how a step
  ended, so the line has no outcome: a size the backend rejected is followed
  by a smaller one, and a failed load by the failure. Elsewhere each step
  prints a `probe:` line when it starts and again every 30 seconds while it
  runs with an ETA. `--json` prints one `{"event":"run","run":…}` line each
  time the run changes and the final `CapacityStatus` as the last line.
  Ctrl-C cancels the probe and waits for production to come back; a second
  Ctrl-C, or the first after `--cancel`, stops waiting while the daemon
  finishes the cancel. A run in a phase this quip does not know, from a
  newer daemon, may have ended, so it is not followed: the command says so
  and exits 1.
- Exit status: 0 for an applied run, a dry run or a proposal left alone, 3
  for a deferred run (busy, GPU busy, memory pressure) or a request another
  client's running probe would not honor, 4 for a cancelled run, 130 when a
  second Ctrl-C stops the wait, and 1 for a failure, an interrupted run, an
  unknown phase, a missing daemon or a refused request.
- `--allow-partial-offload`, on managed llama.cpp only, measures one more
  context after the ceiling: a third more than the ceiling, rounded up to a
  multiple of 65,536 tokens and at most the model limit, so 262,144 above
  184,320. That load runs with llama.cpp's fit, which may put part of the
  model on the CPU, and is validated as the ceiling was. The receipt keeps
  the ceiling measured entirely on the GPU; the larger context is reported
  as an alternative that writes no candidate, such as `Partial offload:
  with CPU spill: 262,144 passed, recall exact, decode 76 tokens/s at depth
  (−38%).`, with the commands that use it: `quip settings set
  capacity.allow_partial_offload true` and a `context_tokens` pin. Another
  GPU job or a failure during that step is said in the alternative and
  leaves the ceiling's result in place. On a Mac the flag is refused before
  the daemon is asked, and a daemon from before it measures without it.

Capacity settings live in a `[capacity]` table, written only when a value
differs from its default; builds before it refuse a file that has the table,
so remove it before rolling back. `quip daemon rollback` says so after it
restores the registration, naming the `quip settings set` commands that
return each key to its default, which removes the table. `quip settings set`
changes both keys:

- `auto_probe = "prompt" | "idle" | "off"`, default `"prompt"`. Under
  `prompt` a missing or stale receipt is said in doctor, `quip status`, the
  update notice and a TUI banner once per daemon generation, and nothing
  runs without you. Under `idle` the daemon also starts a full probe with
  the `--when-idle` policy by itself once no turn, summary or model request
  has run for 10 minutes, while the receipt is missing, stale or unreadable,
  the engine is not stopped by `quip engine stop`, no probe was deferred in
  the last 24 hours and no automatic probe started in the last 24 hours,
  however it ended. The probe's start gate then runs as for any probe, and
  an automatic probe also needs the weights in the page cache, so it never
  causes a cold load; a gate that fails defers the run, which holds the next
  automatic one for a day. `capacity/auto-probe.json` names the last
  automatic run, so the hold survives a daemon restart and status marks the
  run `automatic`. The TUI banner reports the outcome while the daemon that
  ran it is running, until it is dismissed in any terminal; after a restart
  the unmeasured host's offer, if any, takes its place. On a shared GPU
  host this mode still yields to other GPU jobs. Under `off` only doctor
  mentions an unmeasured host.
- `allow_partial_offload = true`, managed llama.cpp only: production loads
  with llama.cpp's fit instead of full offload, so a load that does not fit
  the free GPU memory spills part of the model to the CPU and is kept, with
  a notice in status and the TUI that replies at that context may be
  slower, instead of being unloaded while the request waits for GPU memory.
  The next load after an idle unload tries the GPU again. A
  `context_tokens` pin may then exceed the measurement. Every probe measures
  the ceiling entirely on the GPU whatever the setting says, so the preset
  digest that names a receipt's backend build leaves it out, and changing it
  keeps the receipt.

The daemon keeps the engine's capacity health in
`capacity/health-<backend>-<model>.json`, for the receipt the engine runs
with; a new receipt starts it again. It holds sizes, kinds and times only,
never prompts or replies:

- Capacity errors model requests meet (the memory guard's refusal, a context
  overflow such as llama.cpp's `exceed_context_size_error`, a llama.cpp
  allocation failure). Each model turn counts once, however often its retry
  after a compaction or its token count fails, and each run once, so one
  long request cannot set the cap by itself. Two within 24 hours at prompt
  sizes at or below 90% of the generation's ceiling hold the ceiling at 90%
  of the smallest failing prompt, never below the 32,768-token minimum
  ceiling, with the notice
  `Capacity errors at 430,000 tokens (2 in 24 h); the measured ceiling may
  be too high for current memory use. Run /probe or choose a lower ceiling
  in /model.` The cap lives in memory and only lowers the ceiling; the next
  engine launch, a daemon restart or a new receipt clears it, because what
  the Mac's guard admits depends on what else runs. Within the 24 hours one
  more error sets it again.
- llama.cpp loads that were Spilled or Unknown. Three within 24 hours with
  no other compute process on the GPU mark the receipt suspect until a new
  receipt, and status and the TUI suggest `/probe` unless `auto_probe =
  "off"`. A load `allow_partial_offload` keeps at a context above the
  receipt's measurement, or with no measurement, spills by design: it is
  recorded once with its notice but never counts toward a suspect receipt.

`quip status` adds `held to 387,000 tokens after capacity errors`, `partly on
the CPU` and `re-probe suggested` to its capacity line, and doctor's
`capacity` check names the cap the running daemon holds, read from its
capacity status, and the suspect receipt whatever `auto_probe` says; with no
daemon running there is no cap. Its JSON adds `capacity_errors_24h`,
`cap_tokens` (the running daemon's), `recorded_cap_tokens` (what the
recorded errors call for, which a relaunch may have cleared),
`degraded_loads_24h` and `suspect` under `health`, and `auto_probe`. Older
builds ignore the health and automatic-probe files.

The prediction comes from planning estimates, not measurements, and changes no
limit:

- On a Mac, one instance is estimated at 58.4 GiB resident plus 45 KiB per
  context token, and the memory budget is total memory less 16 GiB and 5%.
  Each instance's context is what the budget holds with every instance running
  a request, up to the model limit. The instance count is the largest, within
  the existing bound of one instance per 64 GiB above a 16 GiB reserve, at
  which each instance still holds 262,144 tokens and half the context of one
  instance. On a 128 GiB Mac that is one instance at up to 1,048,576 tokens.
  The probe's budget also keeps 12% of memory free beside what other
  applications use when it starts, which the plan cannot know, so the
  measured ceiling is lower on a busy desktop. At the model limit or a
  measured cost per token the plan's context is therefore an upper bound: the
  text says `at most`, and the JSON sets `prediction.upper_bound`.
- On Linux, the plan predicts the worker's GPU memory with every layer on the
  GPU and picks the best quantization tier that has download pins and fits
  ([capacity planning](linux-feasibility.md#capacity-planning)). Memory held
  by Quip's own loaded worker counts as free, because a probe stops it first;
  other compute processes' memory does not. It always plans one instance with
  one inference slot and says why.
- The conservative fallback is 262,144 tokens on a Mac with 128 GiB or more,
  131,072 on a smaller Mac, 32,768 on Linux and the configured value for an
  external endpoint. An automatic profile without a matching receipt
  launches with it, and the plan says which ceiling it sets now.

The runtime library has a capacity probe and the parts it measures with, and
the daemon runs it when a client asks through the protocol's `capacity`
action (below), as `quip probe` and `quip setup` do:

- Probe engines. A probe takes the managed engine's lease, so it can run only
  while the production engine is stopped, and stages each engine generation
  in `managed-omlx/probe-<run>/generation-*` or
  `managed-llama/probe-<run>/generation-*` under the state directory. A
  probe runs one engine at a time: a second probe engine is refused until
  the first has exited. Pruning production generations never enters a probe
  directory. The probe removes its directory when it ends, and the next
  probe or production start removes one an interrupted probe left.
- A probe oMLX generation has no idle timeout and stages the instance count
  it measures, as production does with that count; a count the Mac's memory
  does not allow is refused before anything is staged. It keeps production's
  SSD cache settings, so it allocates the prefix cache and recurrent-state
  snapshots production does, but caches in `ssd-cache` inside the probe
  generation. It keeps production's prefill memory guard at the `aggressive`
  tier, and listens on its own ephemeral port with its own key, even when the
  settings pin a port.
- A probe llama.cpp router runs the production preset and placement keys at
  the candidate context, adds `--models-memory-margin 1024` so
  `GET /v1/models` reports llama.cpp's own memory estimate (`memory.min`) and
  the loaded worker's allocation (`memory.effective`), has no idle release,
  and discards its output like production. The margin is the router's own
  option, so a probe worker's VRAM record has production's key. Its process
  group runs at nice 19, so under the BFQ and CFQ I/O schedulers a cold
  load's reads also drop to the lowest best-effort level. The router does not
  start, and a load is refused, when another process computes on the GPU,
  available system memory is under 16 GiB, or free VRAM is under the weights
  and projector it places on the GPU plus 1,536 MiB. Stopping it kills its whole process group, so
  a worker a crashed router left dies too, and returns once no process of
  the group runs.
- Nothing routes chats to a probe engine.
- The fill-and-recall request, a port of the qualification's
  `context_probe.py`. It sends Quip's system prompt and tool schemas, then
  seeded filler words with four random `XXXX-XXXX` markers at the start, a
  third, two thirds and the end, one synthetic PNG at the backend's largest
  image size (2,048 pixels a side and 4,098 tokens on oMLX, 1,472 pixels and
  2,118 tokens on llama.cpp, counting the image delimiters), and an
  instruction to list the markers and then count. Reasoning is off,
  temperature 0, and the output limit 256 tokens; llama.cpp also gets
  `ignore_eos`, so every decode sample is 256 tokens long. The prompt is sized
  with the backend's own token count: a calibration counts the request
  without filler and with a 32,768-token sample, and each prompt then takes
  one to three counts to land within 64 tokens below its target. A prompt
  passes when the response completes, its first non-empty line lists the four
  markers in order whatever whitespace separates them, and the backend's
  reported prompt tokens equal the counted size. Neither the prompt nor the
  response is stored or logged; a probe keeps only numbers.
- Oracles that load a probe engine and send it the request. The oMLX oracle
  loads the model with a short request and reads oMLX's accounting of the
  model's memory and the guard's dynamic ceiling, recording no ceiling when
  `/health` reports one in another shape. A guard refusal becomes the
  guard's estimate and limit in bytes, with the current, KV, ceiling and
  margin figures of its message, and a model unloaded by the end of a
  response fails the step as an eviction. The llama.cpp oracle loads the
  model explicitly, reports a failed worker's exit code, checks the load's
  placement as every production load is checked and unloads a load that is
  not entirely on the GPU, and reads the router's memory figures. A worker
  that exits during a request reports its exit code. A dropped connection is
  a disconnect on both.
- Samplers that read the host while a probe measures. A Mac sample, every
  250 ms, has the free level (`kern.memorystatus_level`), swap use, the
  probe engine's footprint and lifetime peak from `proc_pid_rusage`, and the
  status of another local oMLX backend such as qwen-pi's, through a reader
  the probe supplies. A Linux sample, every second, has the selected GPU's
  free memory, utilization and compute processes from `nvidia-smi`, split
  into the probe router's process group and every other process,
  `MemAvailable`, memory pressure, the swap-in and swap-out counters, and
  the probe worker's resident memory and `/proc/<pid>/io` `read_bytes`. The
  Mac engine, the worker and the router's group leader are known by the
  start time they had when the sampler was told about them, so a reused PID
  is never taken for one, and one that had already exited is never read. A
  value that cannot be read is left out of the sample. Samples hold numbers,
  PIDs and command names only.
- Start gates over at least three samples spanning 10 seconds. A Mac probe
  needs at least 50% of memory free with the model unloaded, the other
  backend idle or absent, and swap grown by at most 64 MiB. A Linux probe
  needs no other compute process on the GPU, utilization under 10%, at least
  16 GiB of `MemAvailable` and memory pressure `some avg10` under 5 in every
  sample; a kernel without pressure information skips that condition. An
  automatic probe also needs `fincore` to find at least 90% of the weights
  in the page cache, and unknown residency, including no weight files at
  all, counts as cold. A refusal lists every unmet condition once, with its
  worst value.
- Abort rules for each new sample. A Mac step stops when the free level
  falls under 12%, the footprint peak passes the budget `B`, swap grows by
  more than 1 GiB, or the other backend loads a model. `B` is the smaller of
  total memory less 16 GiB and 5%, and 88% of total memory less what other
  processes used when the probe started. The peak is the kernel's lifetime
  maximum when it rose during the step, which also catches a spike between
  two samples, and otherwise the largest sampled footprint. A Linux step
  stops when another compute process appears, free GPU memory falls under
  the 1,024 MiB reserve, `MemAvailable` falls under 8 GiB, memory pressure
  `full avg10` rises over 5, or swap-in stays above 2,048 pages a second
  for 10 seconds. Swap-out alone never stops a step, since cold loads in the
  qualification swapped out up to 5 GiB while over 37 GiB stayed available.
  A value unreadable in two samples in a row stops a step; one failed read
  does not, and a sample that could not read the GPU at all lacks its free
  memory too. Another compute process stops the probe engine at once; every
  other abort cancels the request. From 2 seconds after the cancel, the
  engine is stopped when the latest sample is still under 12% free or over
  `B` with its current footprint on a Mac, or under the GPU reserve or
  8 GiB available on Linux, when one of those values stays unreadable, or
  once the probe's memory rises more than 64 MiB past the most it reached in
  those 2 seconds: the footprint on a Mac, and the probe's VRAM, the GPU
  memory in use and the worker's resident memory on Linux. The bar is that
  most, not a steady rise, because a prefill that frees buffers after each
  chunk grows in a sawtooth, and whether a backend abandons a cancelled
  prefill is unverified.
- Load costs. Before a Linux load, `fincore` predicts it warm, with at least
  90% of the files in the page cache, cold, or unknown. After it, the
  worker's `read_bytes` decides: a load that read at least 10% of the files
  from storage was cold. The report's load step keeps both, with the load's
  duration and swap traffic. A probe plans 90 seconds for a cold or unknown
  load and 5 for a warm one until it measures one of that kind. Before a
  load that may be cold, it says how much the load may read and how much
  swap the last cold load caused. Its time budget runs on a clock that tests
  control: 20 minutes soft and 45 hard on a Mac, and 8 and 20 per
  quantization tier on Linux.
- The Mac search. After the start gate, the probe launches its engine,
  reads the engine's footprint before the load and takes the budget `B`
  from total memory, the lowest free level during the gate and that
  footprint. The load gives `R`, and calibrations at 32,768 and 131,072
  tokens give `s`, with a third at 65,536 and a least-squares fit when the
  slope is not positive or above four times the planning estimate. The first
  candidate is `(B - R) / s`, capped at the model limit and, for `k`
  instances, the context each keeps with all of them busy. A validation
  sends `C - 1,024` tokens. A guard refusal retries at 97% of the context
  the guard's own numbers allow. A contract abort, a recall miss after one
  retry with new markers, or decode under 5 tokens a second steps down to
  seven eighths. A pass whose peak stayed within 85% of `B` steps up 6.25%
  once if the soft budget allows. After three validations without a pass,
  the largest calibration that passed stands, 131,072 tokens when both
  did. Calibrations reused from an earlier run are asked again first,
  largest first, and the first that passes in this run stands; when none
  does, the run fails. When another backend loads a model,
  or free memory falls under 12% while the probe's own peak stayed within
  `B`, the probe stops its engine, waits 30 seconds and retries the step
  once if the start gate passes over the last 10 seconds; otherwise the run
  is deferred for memory pressure. An automatic instance count is planned
  again with the measured `R` and `s`, and a new count relaunches the
  engine. Every engine runs with the profile's PLE SSD offload, off unless
  pinned. Without the pin, offload is validated as an alternative only when
  the run asks for it; with it, the resident profile is listed unmeasured.
- The Linux search. `A` comes from the lowest `memory.free` during the
  gate, and the first load is at the VRAM model's ceiling for `A`, each load
  in a router of its own. A load passes when its placement was verified
  entirely on the GPU and its short request left at least 1,056 MiB free,
  the reserve and the creep allowance. A spilled, unknown or unreported
  placement fails the load, and the report keeps its placement with the
  VRAM the search predicted. Each measured load corrects the model: a line
  through two measured points, else the planning model moved by the error
  of the largest one, or 3% higher when a load failed before anything was
  measured. A failed load after a measurement that missed the planning
  prediction by more than 3% adds a load at 65,536 tokens for the second
  point, and the next load goes to the corrected ceiling below the failure.
  A first pass with room for at least one more 4,096-token step steps up
  once, by as many steps as the free memory past the reserve holds. At most
  four loads search. The validation sends `C - 1,024` tokens on the same
  load and needs the markers back, deep decode at least 75% of the load's short
  request, and the reserve kept throughout; a failure steps down 4,096
  tokens once.
- The probe controller. It refuses a run while `probe-run.json` holds an
  unfinished one, and records each phase there before it changes and the
  probe engine's identity once it starts. Each request carries its own
  cancel, which the daemon keeps a clone of. It waits for the drain barrier
  (10 minutes by default, then `Deferred: busy`), stops production,
  measures, writes the report, and in `Applying` writes the receipt with
  the previous one kept in the run record before launching production. A
  cancel, deferral or failure after production stopped passes through
  `Restoring`, which relaunches production with the receipt in place, and so
  does a stop that failed; in `Applying`, a cancel before the launch or a
  failed launch restores the previous receipt first. However a run ends, it
  reopens the dispatch the drain barrier closed, last. Details are cleaned
  of control characters and cut short before they are recorded, and a
  backend's error keeps only its kind and HTTP status, since its own words
  can echo the request. A dry run writes a candidate and ends `Proposed`.
  At the hard time budget a validated result applies, and with nothing
  validated the previous limits stay. Calibrations and VRAM points stay in
  the run record, and a later run of the same profile within 7 days reuses
  them and starts at the prediction.
- Decisions. The receipt names the measured profile with the chosen
  instance count, and its method reads `quip-probe v1 omlx resident k=1:
  validated <C> (recall 4/4, peak <X> GiB of B <B> GiB, min free <F>%);
  quip <version> (<commit>); run <id>`, with `omlx offload` for a pinned
  offload, or `calibrated <C> after failed validations`,
  cut to 1,024 bytes without control characters. Output tokens are 32,768
  on a Mac and `min(32,768, C / 8)` on Linux. The report records the instance count, one slot, the reasons for
  both, which on Linux name the one-router and one-slot bounds, every
  alternative count, the memory model or the measured VRAM points, and each
  step. A pinned context or instance count that differs from the
  measurement is returned as a proposal; the probe never changes settings.
- Crash recovery decisions. From `probe-run.json` and `applied.json`, an
  unfinished run is marked `Interrupted`, and its recorded probe engine is
  stopped when the run had stopped production. An applying run is marked
  `Applied` instead when `applied.json` names its candidate from a launch at
  or after the run's last record; otherwise its previous receipt is
  restored, or its own removed when there was none. No other phase has
  replaced the receipt.

The daemon runs a probe as an engine transition, which owns the engine
controller until production is back (design sections 2.3 and 8). A client
sends `ClientAction::Capacity` with `start`, `status`, `cancel` or `apply`.
An apply names a dry run's ID, with the start policy and wait; it is refused
as not found without that candidate and as a conflict when the candidate
expired or no longer matches, and otherwise runs as a probe that measures
nothing, from the production stop straight to `Applying`. A start
carries the scope (`full`, or `context_only`, which keeps the instance
count), the start policy, a dry-run flag, the pending wait in seconds (10
minutes by default, at most an hour, since new turns wait as long), whether
to validate PLE SSD offload, and the trigger (`explicit`, `setup` or
`automatic`); every field has a default, so `{}` is an explicit full probe
at the turn boundary. Each answer is a `CapacityStatus`: the backend, the
limits production uses, and the running or last run with its phase,
progress, deferral reason, the limits before and after it, and any proposal.
A second start or an apply while a probe runs is refused as `Busy` with a
message that names the running run, which a status reports; the earlier
answer, that run's status, let a client take another probe for its own. A
run whose record still holds a running phase while no probe runs, because
its end could not be written, is reported as `interrupted`. A daemon without a
managed engine refuses a start as an invalid request, and an engine stopped
by `quip engine stop` refuses setup's and automatic probes with a conflict.

- Start policies. `turn_boundary`, the default, closes dispatch at once: the
  supervisor starts no new turn, goal continuation, agent turn or summary.
  Running turns go on, their later model requests included.
  When no turn or summary runs and no local inference is active or queued,
  the probe takes the engine's transition lock. `idle` waits for that state
  first, then closes dispatch and checks it again. `request_boundary` takes
  the lock at once: requests already sent finish before production stops,
  and a running turn's next model request waits in `route_model` on the lock
  as `WaitingForModel`, then runs against the new limit with its tool
  results. Cancelling a waiting turn pauses it. A run that has not drained
  within its wait ends `Deferred` for `busy`, with nothing changed.
- Holding, not revoking. Dispatch stays closed and route requests wait until
  production is back; then the lock is released, dispatch reopens and the
  goal and agent schedulers wake. While a probe holds the engine, a goal is
  not parked as if the engine were disabled, and a held continuation is not
  charged as an attempt without progress.
- Held turns. While dispatch is closed, `StartTurn`, `ResumeTurn` and a
  summary start answer `Busy` with what the probe is doing and "retry the
  same command ID", such as "a hardware probe is waiting for running work to
  finish" during the drain and "a hardware probe is measuring the engine
  (step 2 of 5, about 4 minutes left)" while it measures; nothing is
  accepted. `quip_types::is_probe_hold` recognizes the refusal. The TUI
  keeps a held prompt pending, sends the same command again and shows
  `Waiting: <what the probe is doing>; retrying…`. Print mode, `quip
  session prompt` and `quip run resume` send it again after 1, 2 and 4
  seconds and then every 5 seconds, printing what the probe is doing
  whenever that changes. The design has new turns wait in the daemon's
  queue instead; a client asks again because print mode gives each request
  30 seconds, and a probe runs for minutes.
- Engine and lifecycle commands. While a probe runs, `quip engine status`
  answers from the probe's progress: the engine as it was when the probe
  started, without its process once production has stopped, and the run in
  the new `probe` field. `quip engine stop` cancels the probe and waits for
  it to end, however long its engine takes to stop, then stops and inhibits
  the engine. A production engine the probe stopped stays stopped and is
  inhibited when the probe ends, so it stays stopped across a daemon
  restart even when the daemon stops before the held command runs. Other
  engine commands answer `Busy` naming the run. A lifecycle stop or
  restart cancels the probe first and waits up to 30 seconds for it; when
  the daemon will stop, because the stop is forced or no work can refuse
  it, the probe skips the production relaunch. If the stop is refused or
  aborted after all, production is started once more; a launch that fails
  leaves it stopped, and the run's detail ends with "Run `quip engine start`
  to retry". Daemon shutdown cancels a probe the same way, and one that
  does not end within 30 seconds is recovered at the next start.
- Applying. Production launches with the new receipt, publishes the new
  generation's capacity, so chats see the new limit without a daemon
  restart, and stages `k` aliases for a new automatic instance count. Every
  production launch now writes `applied.json`: at daemon start, at `quip
  engine start` and when a probe brings production back. A failed launch
  restores the previous receipt and launches with it. An applied run
  appends a `capacity_applied` record with the run ID, backend, model and
  the context, instance count and reason before and after to
  `capacity/history.json`, which keeps the latest 32 records within 64 KiB.
  The journal is not used, because its event rows belong to a chat.
- An inhibited engine. An explicit probe runs only probe engines and leaves
  production stopped and the intent `inhibited-v1`. The receipt is written,
  chats are shown the limit the next launch resolves, the run says
  `Applied at next engine start (engine stopped by quip engine stop).` with
  `applies_at_next_start` set, and `quip engine start` launches with it and
  writes `applied.json`.
- Crash recovery. Before production launches, the daemon reads
  `probe-run.json` and applies the decisions above. It stops a recorded
  probe engine only when the process with that PID started at the recorded
  time and runs the recorded executable (`/proc/<pid>/stat` and `exe` on
  Linux, `proc_pid_rusage` and `proc_pidpath` on macOS): SIGTERM to its
  process group when it leads one, SIGKILL after 10 seconds. It then removes
  the engine's directory when that lies inside a `probe-*` directory, and
  reports the recovered run as the last one.
- Protocol. `PROTOCOL_VERSION` stays 3. An older daemon answers the new
  action with a decodable invalid-request error that names `quip restart`,
  and older clients ignore the new `probe` field of `EngineStatus`; a version
  bump would refuse every request between a new client and an older daemon.
  A run phase this client does not know, from a later daemon, reads as
  `unknown`, so engine status still decodes during that daemon's probes.

`tests/capacity_probe.rs` runs the recall request and the oMLX oracle
against an in-process fake oMLX server that applies the guard's estimate and
refusal body, and the Mac search through the controller with that oracle and
fake, and the llama.cpp oracle's tests use the fake router. Its `daemon`
module checks a daemon without a managed engine and an undecodable capacity
request over the socket. The controller's tests run whole probes against
simulated oMLX engines and llama.cpp routers whose memory follows a script,
with simulated samplers on a manual clock and a fake production engine. The
samplers' tests read a fake `/proc` tree, a scripted GPU inventory and a
scripted Mac reader on a manual clock, and also this host's own files on
Linux and macOS. The daemon's probe tests, in
`engine/controller/probe/tests.rs`, run on Apple silicon Macs: a daemon in
directories with spaces in their paths runs the mock oMLX, which forwards
chats to an in-test model server, and a scripted measurement whose probe
engine is a real process holding the engine lease. They cover each start
policy with running turns and goals and the refusal a held turn gets while
the probe drains and measures, a deferral, cancels in every phase, a failed
and then an applied change of the instance count from one to two and a
failed change back to one, engine and daemon stops, an engine stop that
outlasts a slow probe end with and without a daemon stop, a daemon stop
aborted after the probe gave way to it with every later launch failing, a
crash in `Measuring` and in `Applying`, an inhibited engine, and a dry run
whose candidate `apply` installs later without measuring. On Linux,
`engine/controller/probe/llama_tests.rs` runs a daemon on managed llama.cpp
whose production routers are the fixture router, with a scripted
measurement: the applied receipt's `ctx-size` reaches the relaunched
router's preset, `applied.json` and the history record it, a failed launch
restores the previous receipt and relaunches with it, and once the engine
stops nothing holds the lease. On Linux and macOS, the orphan stop's tests
stop a process group by its leader's identity and leave alone a process
whose start time or executable differs. `quip-types`'
`tests/capacity_wire.rs` fixes the wire forms.

`quip start`, `quip stop`, and `quip restart` use the same service controls as
their `quip daemon` counterparts. Stop and restart refuse while work is active.
Use `--force` to record a pause and wait for owned work to wind down. Restart
preserves those paused runs for explicit resume. `quip daemon rollback` restores
the previous registration after stop, or removes it after a first install.
The settings file keeps schema 1 while new tables are added to it, and a build
refuses a file with a table it does not know. Before rolling back to a build
without native extensions, remove every `[extensions.NAME]` table, even a
disabled one, or that build's daemon will not start. Builds from this one on
name the unknown table in the error.

`quip engine stop` stops the managed inference backend while the daemon stays
running. The stop inhibits automatic loading across daemon restarts.
`quip engine start` clears the inhibitor and starts the backend. Engine stop
and restart refuse while inference requests are active or queued, or while a
model is loading. Pass `--force` to interrupt Quip's inference for the operation.
A turn waiting for the GPU counts as active and does not end on its own, so the
refusals from engine and daemon stop or restart, and a deferred settings
application, name the wait; cancel that turn or pass `--force`.
While a capacity probe runs, `quip engine status` reports it, `quip engine
stop` ends it before stopping the engine, and a daemon stop or restart ends it
within 30 seconds (see the capacity probe above).

With managed llama.cpp, Quip loads the model before it sends a request, with
every layer on the GPU. Before the load, it checks that no other compute
process uses the GPU and that the GPU has the free memory the load needs: the
GPU memory the worker held after the last full load of the same launch settings
and context, plus a 1,024 MiB reserve. Without such a load it is the capacity
planner's estimate of the worker at the launched context, plus the reserve
and 32 MiB for growth after new request shapes: 20,081 MiB at 32,768 tokens for
Q3_K_M. An estimate above the GPU's total memory blocks the run, since waiting
cannot help. Until both hold, the turn waits for the model and Quip reads the
GPU every 5 seconds. The wait names each compute process by PID, name and
memory, or reports non-compute GPU memory use, such as a display. A loaded
model also waits while another compute process runs. A waiting turn does not
hold the model: the idle unload still runs, so after the idle timeout the model
is unloaded and loaded again once the GPU is free. Cancel the turn to stop
waiting; the run pauses as for any cancel.

If a load puts part of the model on the CPU, or its worker exits, Quip unloads
it. The turn waits when the same load fit before or another compute process was
running. It loads again only after free GPU memory rose above its level after
the failure or the GPU's compute processes changed, and at most once every 5
minutes, because each load may read the weights from disk. Later turns wait for
the same change until a load succeeds. Otherwise the launched context does
not fit, and the run is blocked with the reason, such as the worker's exit code
and the GPU's free memory: free GPU memory or lower `context_tokens`, then
retry the turn with `/run-resume`.
If Quip cannot confirm where the model went, it unloads the model and blocks
the run. Quip checks placement from the router's memory report, the worker's
file-backed memory, and the worker's GPU memory against the last full load of
the same weights, projector, launch settings and context. A worker below that
load by more than 0.5% or 128 MiB, whichever is larger, counts as part of the
model on the CPU. When the memory report and the file-backed memory both show
a full load, they outrank an older record, which the new load replaces. Less
than 16 GiB of available system memory, or a GPU Quip cannot read, blocks the
run when the dispatch first checks. A turn already waiting waits out a dip in
system memory, and an unreadable GPU for up to 12 readings in a row, one
minute. llama.cpp never loads the model on its own: if its process stops
during a turn, the next request is refused and the run is blocked until you
resume it, when Quip loads and checks the model again. Each engine start
removes the previous generation directories under `managed-llama/` once the
new router is healthy. The record of full loads, `managed-llama/vram-loads.json`,
stays. A managed oMLX start keeps the three newest previous generation
directories under `managed-omlx/`, whose `omlx.log` files help after a crash,
and removes older ones once the new server is healthy.

The idle unload counts requests other clients send to the router directly:
when its token, time or decode counters change, or a load Quip did not
request appears, the idle period starts again.

`quip engine status` reports the inference backend, automatic loading status,
and available activity. For managed llama.cpp, `loaded_models` counts a model
with weights in memory and `sleeping_models` counts a resident model process
without weights. Both are zero when the model process has exited, as it does
after an idle unload. While a turn waits for the GPU, `gpu_wait` holds the
reason. External endpoints support inspection through this command. `quip
daemon status` reports the service registration and lifecycle. `quip status`
reports the daemon and its durable event cursor, with the engine's `gpu_wait`
while a turn waits for the GPU and the capacity line in `data.capacity`. The
terminal chat shows the same reason in its footer.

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

When the activated daemon runs an automatic context without a measurement,
`quip update` prints the conservative ceiling and the compaction it causes on
standard error after the JSON status. At a terminal it then offers `quip
probe`, whose lines go to standard error unless standard output is a
terminal, so a redirected status stays JSON. The update's exit status stays
0 whatever the probe does. While `quip engine stop` keeps the engine stopped,
it offers no probe and says why. Automatic updates print nothing; the
terminal chat names the ceiling instead.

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
daemon. It installs Lightpanda when enabled. It ends with `Quip is ready`
only when the engine can start with the daemon. When `quip engine stop` left
the intent at `inhibited-v1`, the engine stays stopped, setup runs no probe,
and it ends with ``Quip is installed. The inference engine is stopped (quip
engine stop). Run `quip engine start` to use it, then `quip probe` to measure
this hardware.`` An intent file it cannot read ends setup with the error and
`quip doctor`.

Once the daemon it activated runs, setup measures the hardware unless a
capacity measurement of this host and profile already applies. Then it prints
``Context: 589,824 tokens (measured 2026-12-09, probe v1). Run `quip probe` to
measure again.`` and asks the daemon for nothing, so an identical rerun keeps
the daemon and its process. Otherwise it asks the daemon for a full probe
that starts once no turn runs and no inference is active, and shows its
progress on standard error as `quip probe` does. Ctrl-C cancels the probe
alone: setup still ends normally, with the conservative limit and `quip probe`
to measure later; a second Ctrl-C stops waiting while the daemon finishes
the cancel. A press while setup still connects starts no probe, and one
while it asks the daemon to start cancels the probe as soon as it runs.
A probe the daemon refuses or that fails leaves setup successful
with the same advice. `--skip-probe` starts no probe and says which limit
applies until one runs, and `--reprobe` measures even when a measurement
applies. When a measurement applies and the saved settings keep a pin an
earlier setup wrote (a managed llama.cpp `context_tokens` of 8,192 or 32,768
or one equal to the measurement, or a Mac's `instances = 1` when the
measurement recommends more), setup names it and asks at a terminal whether
to remove it through the settings transaction, retrying a busy daemon as
`quip probe --unpin --yes` does. Ctrl-C at the question answers no, and
Ctrl-C during the retry stops it with nothing changed; setup still ends
normally. Elsewhere it prints `quip probe --unpin` at a terminal, or `quip
probe --unpin --yes`.
`quip setup --model qwen4-standard` chooses that model for activation. A rerun
uses the saved model and verifies existing files. If the default model
directory is absent, setup looks for the same pinned model in qwen-pi and can
reuse it from its original location.

Before it downloads anything, setup checks every requirement and names each
one the machine misses with the required and found values, for example:

```
Quip's managed inference cannot run on this Mac:
  - Unified memory: need at least 96 GiB for the resident 8-bit profile; found 64 GiB
To use another inference server instead, set mode = "external_qwen" with `quip settings edit`.
```

An x86_64 build of Quip running under Rosetta is refused with a request to
install the arm64 build. `quip doctor` prints the same requirements on one
line, on a Mac and on x86_64 Linux. On Linux, facts that do not refuse the
host, such as a GPU that drives a display, appear as notices in setup, in the
doctor's `managed_backend_host` line and in the daemon's log.

On Linux the check also plans the quantization tier from the selected GPU's
free memory, counting Quip's own loaded worker as free, and then checks the
disk space the chosen tier's weights still need where setup puts them, so a
refusal lists the disk with the rest:

```
Quip's managed inference cannot run on this machine:
  - NVIDIA GPU: need an RTX 4090 (compute 8.9, at least 24,000 MiB, driver 570.124.06 or newer); found NVIDIA GeForce RTX 3080 (compute 8.6, 10,240 MiB, driver 560.35.03)
  - Disk: Q3_K_M weights need 30,615,031,392 bytes in /home/u/.quip/models/qwen4-abliterated; 12,884,901,888 free
```

An eligible host gets the plan and the disk line before the downloads start,
such as `Plan: Q3_K_M, predicted ceiling 184,320 tokens; Q4_K_M needs 24,880
MiB …` and `Disk: Q3_K_M weights need 30,615,031,392 bytes in …; … free`, or
`Disk: verified Q3_K_M weights in …; nothing to download`. A GPU that is
eligible but too busy to hold the model now is a notice, not a refusal: setup
continues and the probe waits for the memory. Only Q3_K_M has download pins,
so it is the tier the plan chooses. `--allow-unqualified-gpu` (with
`--linux-candidate`) accepts an NVIDIA GPU that meets every requirement but is
not a qualified model, and saves that choice (see the settings above). When
setup refuses such a GPU, the refusal ends with `To use the NVIDIA RTX 6000
Ada Generation anyway, pass --allow-unqualified-gpu; its measurements will
say the GPU is unqualified.`

On Linux, setup also reads the header of each verified GGUF weights file, after
hashing it and again when a rerun reuses it. It refuses weights whose
GPU-resident bytes, under the placement rules of the pinned llama.cpp build,
differ from the pinned value, because the file or those rules changed. The
header read is bounded: at most 64 MiB, 65,536 tensors and 4,096 metadata
entries ([capacity planning](linux-feasibility.md#capacity-planning)).

To reduce unified memory use with managed oMLX, choose **SSD-backed** in
the **Model memory** row of `/settings`, or run `quip settings set
execution.qwen4_ple_ssd_offload true`, which saves the setting for the next
daemon start and names a measured candidate to apply with `quip probe
--apply`, if there is one. oMLX then reads the Qwen4 PLE embedding rows from
the existing model files. This keeps the 8-bit weights and can slow
generation. The memory guard still checks each request.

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
Available commands also include `/settings`, `/model`, `/effort`, `/probe`, `/goal`, `/tree`,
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

Each chat uses the backend's effective context ceiling unless you choose a
smaller one. The slider offers powers of two up to the ceiling, labeled in the
footer's token format (66k for 65,536). It starts at 16,384 tokens or at the
smallest size whose compaction trigger holds the base and custom prompts, the
native and coordinated-agent tool schemas, and the output reserve. Project
instructions, skills, browser and MCP tools add to that cost per chat. When a
chosen ceiling cannot hold them, the turn stops before calling the model, and
`/compact` fails before summarizing. Both name the smallest ceiling that fits.
Choose it in `/model`, then use `/run-resume`. When even the backend's ceiling
cannot hold them, as a long AGENTS.md can at Linux's unmeasured 32,768 tokens,
they say so instead and ask for a shorter prompt or a larger backend limit from
a capacity measurement or `context_tokens`. The last position, max, follows
the backend ceiling when it changes. A smaller ceiling starts automatic
compaction sooner in that chat and also bounds `/compact`. If the backend's
ceiling later falls below a saved choice, the chat uses the ceiling until it
rises again. The footer shows the chat's ceiling. `/session` adds the
effective backend ceiling and why it has that value. The panel says what would
raise the backend ceiling: a larger `context_tokens` in the backend settings, a
new capacity measurement, either one for an automatic limit that was never
measured, or nothing when it is the model's own limit. A managed engine applies
a new measurement when it next starts, such as after `quip engine restart`. A
settings change, or an external endpoint's measurement, applies when the
daemon restarts. With the slider focused, the hint reads `←/→ ceiling · Home
automatic · p re-probe hardware`, and `p` opens the plan `/probe` shows
over the panel: Enter starts the probe, and Esc returns to the panel as it
was. While a probe runs `p` does nothing, and with a search typed it types. An
unmeasured backend ceiling is marked `(not measured)` after the slider, and a
stale one `(stale: host changed)` with the facts that changed. While a probe
runs, the row reads `probing…` and cannot change; once the probe applies, the
panel reads the new limits. The panel also shows the memory mode, such as
`Model memory: Resident. Change it in /settings.`

`/probe` measures this host through the daemon, as `quip probe` does. It opens
a dialog built from the settings components: what the probe measures and how
long it takes, how it interrupts work, the capacity now, and the chats running
and waiting, followed by **Start probe**, a **Start at the next request
boundary** checkbox (`r` toggles it), on a Mac an **Include SSD-backed
embeddings** checkbox, and **Cancel**. Running turns finish first by default.
During the probe it shows the step, percentage, ETA and phase, and `c`
cancels. Esc hides the dialog while the footer keeps `probe 50%`, and
`/probe status` brings it back. The result shows the context and instances
before and after, the reason, and whether this chat compacts at its next
turn: it does once its context passes the compaction point of the new
ceiling, or of its own lower ceiling, which is the window less a reserve of
a quarter of it, at most 65,536 tokens, such as 524,288 tokens of 589,824.
Otherwise the result names that point. `/probe context` and `/probe dry-run`
start `quip probe --context-only` and `--dry-run`, and **Start probe** runs
the default full probe. `/probe instances` decides as `quip probe
--instances-only` does: for a pinned, unchanged or Linux count it says why
and starts nothing, and when the automatic count would change it starts the
full probe that measures it. `/probe status` and `/probe cancel` match
`--status` and `--cancel`. The terminal also reads the daemon's capacity in
the background once a chat opens, when `/model` opens, after a settings save
and on a new connection, so a restarted daemon or a probe started elsewhere
shows, and asks a running probe for its progress once a second however the
daemon answers. A daemon that refuses a background read, such as an older
one, is said once on the status line, not in the transcript. Once
per daemon start, a chat on a managed engine whose
automatic context is not measured shows `This host's capacity is not measured: chats use a conservative
262,144-token context. /probe measures it (about 8 minutes, usually under 20,
at most 45).` above the editor. Esc on an empty editor dismisses it for that
daemon, also in terminals opened later.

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
`quip-cli` from the registry, checks that `quip --version` names the release
and the commit as `unknown`, or as the `QUIP_BUILD_COMMIT` a packager set,
since a crate from the registry has no Git checkout, and verifies that `quip
path` reports the supplied state and config directories. The script removes
the temporary directory on exit.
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
