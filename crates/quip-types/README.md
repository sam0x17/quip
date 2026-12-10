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

The public `image` module's `read_image_dimensions` reads an image's stored
width and height from its PNG, JPEG, GIF or WebP header without decoding it,
as `ImageDimensions`. Vision token estimates in `quip-models` and the terminal
client's image lines share this one parser.

The public `rpc` module defines version 1 of `quip-rpc`, a session-level JSONL
protocol modeled on Pi 1.8's `--mode rpc`: the command envelope, `response`
records with Pi's keys plus Quip's error codes and event ranges, `hello`
negotiation, the `rpc_ready` record with its limits, and the records only Quip
writes, such as `resync` and `session_bound`. Its version is separate from the
daemon's local protocol version.

`TurnPreview` and `PreviewCursor` describe bounded, temporary model progress for
a particular run lease. A preview is a snapshot; its partial tool arguments are
never executable. Its text, reasoning and tool-argument tails each carry the
number of bytes dropped from their front since the stream began, so a client
can tell new output from a gap. A running `!` command's `UserShellRecord`
does the same for its decoded output. Durable events have their own cursor.
Blob upload and range read messages carry full-text storage independently of
journal record limits.

`GetActiveRun` requests a session's authoritative unfinished run. Paginated
session queries use update time and ID as their cursor; paginated run queries
order opaque IDs and do not establish creation chronology.

Part of the [Quip workspace](https://github.com/sam0x17/quip). The protocol
and product are under development; see the
[implementation plan](https://github.com/sam0x17/quip/blob/main/docs/implementation-plan.md)
and [progress record](https://github.com/sam0x17/quip/blob/main/docs/progress.md).
Publication is disabled.
