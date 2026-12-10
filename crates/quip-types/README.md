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
authorize tool execution. A failed model attempt carries an optional
`AttemptFailure`, and a run's optional `ModelRetry` describes an automatic retry
of its failed model request: the attempt, the policy ceiling, the
`TransientCause`, the bounded diagnostic, and whether the retry is scheduled,
requesting, failed, cancelled, or interrupted. Clients render a backoff's
countdown from its `eligible_at` timestamp. Unknown causes and statuses from a
newer Quip decode as `Unknown`, and older records without these fields load
unchanged.

`TurnPreview` and `PreviewCursor` describe bounded, temporary model progress for
a particular run lease. A preview is a snapshot; its partial tool arguments are
never executable. Durable events have their own cursor. Blob upload and range
read messages carry full-text storage independently of journal record limits.

`GetActiveRun` requests a session's authoritative unfinished run. Paginated
session queries use update time and ID as their cursor; paginated run queries
order opaque IDs and do not establish creation chronology.

Part of the [Quip workspace](https://github.com/sam0x17/quip). The protocol
and product are under development; see the
[implementation plan](https://github.com/sam0x17/quip/blob/main/docs/implementation-plan.md)
and [progress record](https://github.com/sam0x17/quip/blob/main/docs/progress.md).
Publication is disabled.
