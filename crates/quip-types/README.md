# quip-types

Shared protocol and journal types for Quip.

This crate defines session, branch, run, and tool identities; fenced run leases;
immutable conversation nodes; durable commands and receipts; mailbox records;
and the versioned client protocol. Separate metadata, context, and mail revisions
allow callers to reject stale changes without conflating unrelated updates.

Content blocks distinguish text, reasoning, tool calls, images, blob-backed text,
resources, and loaded skills with source provenance. `TextBlobKind` keeps full
assistant text separate from reasoning when clients retrieve saved output.
Interrupted assistant output remains visible diagnostic history and cannot
authorize tool execution.

`TurnPreview` and `PreviewCursor` describe bounded, temporary model progress for
a particular run lease. A preview is a snapshot; its partial tool arguments are
never executable. Durable events have their own cursor. Blob upload and range
read messages carry full-text storage independently of journal record limits.

`GetActiveRun` requests a session's authoritative unfinished run. Paginated
session queries use update time and ID as their cursor; paginated run queries
order opaque IDs and do not establish creation chronology.

`ToolFlags` holds Pi's `--tools`, `--exclude-tools`, `--no-tools`,
`--no-builtin-tools` and `--no-mcp` choices for one chat, and `ToolSettings`
the global `[tools]` settings table. `ToolFilter` resolves them for a chat and
its ancestors. Each ancestor's selection is a ceiling for its descendants, and
settings exclusions apply to every chat. A child always keeps the agent tools
that reach its parent, and `load_skill` follows `read` and `bash`. Names match
as in Pi: an entry is an exact name, or a pattern in which `*` matches any run
of characters.

`Session::binding` records the revision, time and source of a chat's
environment snapshot. After Pi's "Continue in", it also holds a `cwd_override`
for execution to use while the stored `cwd` stays the chat's identity. A chat
without a binding is at revision 1, with a source derived from its parent.
`RefreshSessionEnvironment` and `SetSessionCwdOverride` change the binding, and
`SessionEnvironmentBound` and `SessionDirectoryChanged` record each change.
None of these types holds environment names or values.

Part of the [Quip workspace](https://github.com/sam0x17/quip). The protocol
and product are under development; see the
[implementation plan](https://github.com/sam0x17/quip/blob/main/docs/implementation-plan.md)
and [progress record](https://github.com/sam0x17/quip/blob/main/docs/progress.md).
Publication is disabled.
