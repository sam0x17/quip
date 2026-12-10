# quip-runtime

Daemon and local client transport for Quip.

`serve` exposes the persistent journal without enabling inference.
`serve_with_executor` supervises turns using an explicit `ExecutionConfig`.
Terminal, print, and RPC clients use the same private Unix-socket protocol.
Accepted work belongs to the daemon and continues after its client disconnects.

Tools use the session's captured environment and working directory. Skill
discovery derives its global directories from that same environment and provides
metadata first, with instruction bodies loaded through `load_skill`. Inference,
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
applies these settings at startup. A child may request narrower permissions.

Live previews carry bounded text, reasoning, and partial tool arguments for one
execution lease. They are temporary display data; durable journal events remain
authoritative. Full text and tool artifacts use content-addressed blob storage.
The client protocol supports UTF-8 text uploads up to 4 MiB and verified blob
reads in chunks up to 64 KiB.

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

Part of the [Quip workspace](https://github.com/sam0x17/quip). See the
[development guide](https://github.com/sam0x17/quip/blob/main/docs/development.md)
and [progress record](https://github.com/sam0x17/quip/blob/main/docs/progress.md).
Publication is disabled.
