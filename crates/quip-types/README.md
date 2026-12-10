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

`skill_block` recognizes the text that Pi's `/skill:name` command sends, so
clients and exports can show it as a skill block. It follows Pi 1.8.0, whose
license is retained in [src/PI-LICENSE](src/PI-LICENSE). Its
`is_js_whitespace` is the whitespace JavaScript's `trim` removes, which
`quip-tools` also trims skill bodies and prompt templates with.

Project trust messages describe the executables a chat's folder defines, its
MCP servers and extensions, and the decision that lets the daemon start them.
`GetProjectTrust` reads a `ProjectTrustView`; `SetProjectTrust` sends the
user's choice with the folder and the manifest digest the user reviewed, so a
choice made on a folder or resources that changed since can be refused. The
daemon evaluates and enforces trust; clients only show and record decisions. MCP and extension status rows
say whether they come from global settings or a project folder.

`GetActiveRun` requests a session's authoritative unfinished run. Paginated
session queries use update time and ID as their cursor; paginated run queries
order opaque IDs and do not establish creation chronology.

Part of the [Quip workspace](https://github.com/sam0x17/quip). The protocol
and product are under development; see the
[implementation plan](https://github.com/sam0x17/quip/blob/main/docs/implementation-plan.md)
and [progress record](https://github.com/sam0x17/quip/blob/main/docs/progress.md).
Publication is disabled.
