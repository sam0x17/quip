# strapon-runtime

Daemon and local client transport for strapon.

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

Live previews carry bounded text, reasoning, and partial tool arguments for one
execution lease. They are temporary display data; durable journal events remain
authoritative. Full text and tool artifacts use content-addressed blob storage.
The client protocol supports UTF-8 text uploads up to 4 MiB and verified blob
reads in chunks up to 64 KiB.

The `client` feature builds without the store, agent, model, or native-tool
dependencies. The `server` feature supplies journal ownership and execution.
This layer does not yet install user services, manage engine loading/unloading,
or automatically continue goals after restart. Global settings and MCP service
management are also pending.

Part of the [strapon workspace](https://github.com/sam0x17/strapon). See the
[development guide](https://github.com/sam0x17/strapon/blob/main/docs/development.md)
and [progress record](https://github.com/sam0x17/strapon/blob/main/docs/progress.md).
Publication is disabled.
