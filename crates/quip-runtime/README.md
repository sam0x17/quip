# quip-runtime

> Part of [Quip](https://github.com/sam0x17/quip), a local coding agent. To install Quip, run
> `cargo install --locked quip-cli`. This crate serves Quip's own crates, and
> its API may change in any 0.x release.

Daemon and local client transport for Quip.

`serve` exposes the persistent journal without enabling inference.
`serve_with_executor` supervises turns using an explicit `ExecutionConfig`.
Its `retry` policy, off unless set, retries a model request that failed
transiently; a daemon started with a `SettingsBaseline` reads `[retry]` from
the saved settings at each failure instead. Such a daemon also reads
`steering_mode` and `follow_up_mode` whenever a run takes queued input.
Both default to `all`. At the end of a turn, pending steering and follow-ups
can share a batch. The model sees each as a separate user message.
Terminal, print, and RPC clients use the same private Unix-socket protocol.
Accepted work belongs to the daemon and continues after its client disconnects.

Tools use the session's captured environment and working directory, or its
directory override when one is set. A missing directory or an unusable snapshot
refuses the work with a typed `ErrorDetail` before anything commits; the daemon
never substitutes its own environment. Skill discovery derives its global
directories from that same environment and provides metadata first, with
instruction bodies loaded through `load_skill`. Inference,
token counting, and compaction share admission. Run leases fence writes from
retired executors.

Starting, resuming, and requesting a pause use durable command IDs. Pause intent
is persisted before signaling the worker; retrying an old cancellation cannot
stop a resumed epoch. Interrupted runs and uncertain effects remain inspectable
after restart. `GetActiveRun` identifies a session's unfinished run directly;
run IDs are not a substitute for chronological ordering.

Coordinated agents use the same run leases, execution slots, and journal.
Each coding child gets a Git worktree by default. Its parent must explicitly
integrate a committed result. The journal retains the child's commit, checks,
changed paths, and committed diff when available. Explicit `research` mode
gives the child read access without shell or file writes.

Parent and child agents exchange typed mail at safe turn boundaries. A wait
releases the inference slot while the daemon tracks its dependency. A child
can finish and wake its parent after both clients detach. User pause and
cancellation survive restart as journaled decisions. The first registered
child activates journal schema 4.

The `[agents]` section of `~/.quip/settings.toml` sets `max_fan_out`,
`max_depth`, and `default_workspace`. Defaults are four active children per
parent, a depth of two, and `worktree`. `[agents.permissions]` sets `files`
(`none`, `read`, or `read_write`), `shell`, `browser`, and `spawn`. The daemon
reads these settings each time it uses them, so a saved change applies without
a restart. A child may request narrower permissions.

Live previews carry bounded text, reasoning, and partial tool arguments for one
execution lease. They are temporary display data; durable journal events remain
authoritative. After every journal job, the daemon tells in-process watchers
which chats the job committed events for; each ephemeral chat's journal does
the same for its own events. `WaitEvents` long-polls one chat's events and a
run's preview on those watches and on stored snapshots, for up to 25 s, without
holding a journal job while it waits. `ReadContext` pages a chat's model
context as the executor projects it, reading the journal between other
clients' jobs, and `ReadSessionNodes` pages its nodes in the order they were
appended. A running `!` command's output is decoded as UTF-8 as it arrives,
and its newest 16 KiB carry the number of decoded bytes dropped before them.
Full text and tool artifacts use content-addressed blob storage. The client
protocol supports UTF-8 text uploads up to 4 MiB and verified blob reads in
chunks up to 64 KiB.

Each chat's model, thinking level, context ceiling and model scope are
preferences with a revision. A batch applies up to eight changes as one
revision, checking a thinking level against the model chosen earlier in it.
A scope can carry a thinking level per model, such as `a:high`, whose
models must be in the scope that results from the change; narrowing the scope
drops the levels of the models it removes. These are the seven levels of
`quip-types`' `ThinkingLevel`, kept as requested and clamped to the model where
they apply, also when cycling, so a level such as `max` can reach a model that offers efforts. `ListChatModels` returns the
daemon's models without a chat, each with the effective context ceiling, the
request output limit and image support, and the model a chat without a saved
model uses. A daemon without an inference backend returns an empty catalog.

`GetChatTools` reads a chat's saved tool selection, with the revision that
`SetChatTools` expects, and the selections of the ancestors that cap it. It is
a journal read, like `GetSession`: a daemon without an inference backend
answers it, and a connection bound to an ephemeral chat reads that chat's
journal. `ResolveSession` finds the chat that `--session` or `--fork` names by
its ID or the start of it. It always searches the persistent journal. An
ephemeral chat cannot be found, and a client bound to one keeps that binding
after the lookup.

Clients resolve model flags with `model_select` over the daemon's catalog: an
exact id or external label without case, then a `provider/id` or
`provider/label` hint for a known provider, longest first, then a substring of
an id or name preferring aliases and the greatest id, with a strict
`:<level>` suffix. A model the catalog lacks is not found even under a known
provider, since the daemon routes only the models it configured, and an empty
catalog points to `quip setup`. `locale_compare`
orders ids as JavaScript's `localeCompare` does, exactly for ASCII. Tests
compare both with captured reference outputs. `chat_setup` resolves
`--provider`, `--model` and `--thinking` once per process, before any chat
exists, then gives each chat one change for what differs from its saved
preferences, with the level clamped to the resulting model, and names the
first chat. A write that loses to another client's change is reread and
retried once. `EnvironmentStore::create_session_with` creates a chat with a
reserved ID or a name in the creating command.
`chat_setup::catalog` reads the daemon's catalog for the flags. With the
`server` feature, `providers::ClaudeReport` resolves Claude in the invoking
process from Claude Code's files, the environment and the saved
`[providers]` settings, as a chat's resolution does, and reports it by label
for `quip provider` and `quip doctor`: the verdict and code, the endpoint
host, credential slots, models and notices, plus the explicit `claude
--version` and `claude auth status --json` checks and an endpoint probe.
`providers::CodexReport` does the same for Codex from `CODEX_HOME`: the
provider and its source, the endpoint, credential slot, header and query
names, billing, the catalog source, models and the ones not yet drivable,
plus `codex --version`, the explicit `codex login status` cross-check, which
can narrow `codex.needs_codex_login`, and a `GET <base_url>/models` probe.
`providers::claude_checks` and `codex_checks` turn either report into
`quip provider check`'s lines, and `provenance` gives `quip provider show`'s
fields. `CheckProvider` runs them in the daemon for `/login`'s Recheck: the
daemon drops the chat's cached resolutions and Claude Code login answers,
resolves the provider again from the chat's snapshot and working directory,
runs the explicit cross-check and the probe on a blocking thread, two checks
at a time, with credential commands on the daemon's own cache, and returns a
`ProviderCheckReport` of labels. It keeps the cross-check's answer for the
chat's environment until the next Recheck, and the chat's resolution narrows
`claude.no_usable_credential` or `codex.needs_codex_login` with it, as
`quip provider check` narrows them. A disabled
provider's status code says whether it is off in settings
(`claude.disabled`, `codex.disabled`) or what `auto` found missing.

`session_reference` holds the steps behind `--session` and `--fork`. A value
with a path separator, or ending with `.jsonl`, names a session file, which
`import` imports as `quip session import` does, without asking, or finds
when the same file was imported before; that import stands in for the file.
Any other value resolves through `ResolveSession`. `fork` copies a chat's
active path into the current directory, bound to a new snapshot of this
process's environment: a chat changed meanwhile is read again once, a chat
with nothing to copy becomes a new empty chat with its name, model and tool
selection, and a definite refusal removes the snapshot.

The `client` feature builds without the store, agent, model, or native-tool
dependencies. The `server` feature supplies journal ownership, execution,
settings persistence, and launchd and systemd user-service adapters. The service
controller coordinates shutdown with the daemon before unloading a registration.
Ordinary stops refuse active work. Forced stops record pause intent before
cancelling workers and wait for a durable shutdown receipt.

The first daemon on a state directory records the canonical state and config
directories in `binding.json`, and later daemons refuse other ones with the
command that changes them. `binding::check` reads that record without the
lock, for clients. `StateGuard::rebind` changes the pair offline after a move,
a copy or a new config home. It refuses while a daemon holds the lock, and
whenever the change would strand the previous config's settings, the previous
binding's user service, a service directory installed for another binding, or
chats working under the previous state directory. When asked, it unloads and
removes the previous binding's service registration through the platform
service manager, once it has verified the file as one Quip wrote for that
binding, and sets that binding's service directory aside. It also moves the
finished and deleted chats under a moved state directory, with their agents'
worktree assignments, after a journal backup.

The settings store uses a revision and content digest to detect concurrent
edits. The applied record identifies the daemon instance that loaded the saved
configuration. The current execution profile connects to an external endpoint.
`settings::apply` holds one table that assigns every settings path an apply
class: `client`, `immediate` (the agent permissions, the Lightpanda switch,
`default_project_trust` and `[security]`, read at every check), `next_use`,
`next_turn`, `next_daemon_start` or `unused`.
Receipts, `settings show --json`, the settings editor and the daemon's restart
report all read it. Readers that run on every use read the file only when it
may have changed: while its inode, size and timestamps are those of the last
read, and that read began over two seconds after the file was modified, they
reuse the last parse. `SettingsStore::load_cached` does this for the whole
file. `load_agents`, `load_mcp`, `load_extensions` and `load_tools`, which the
permission checks, the agent policies and mail views, the MCP and extension
tools and each chat's tool selection call, do it for their own tables. A file
this build cannot read whole never widens `[tools]`, as it never widens the
agent tables, and a `[tools]` table that cannot be read holds turns, as
unreadable agent tables do. Given a `SettingsBaseline` in
`ServeOptions`, the daemon's `LiveSettings` gives each run it prepares,
including a child run, the saved custom prompt and skill settings, and
`[security]` before each of the run's model requests and tool calls. It keeps
the last valid values when the file is invalid, and reports both applied
revisions in lifecycle inspections, which read the file on a blocking thread.

Part of the [Quip workspace](https://github.com/sam0x17/quip). See the
[development guide](https://github.com/sam0x17/quip/blob/main/docs/development.md)
and [progress record](https://github.com/sam0x17/quip/blob/main/docs/progress.md).
