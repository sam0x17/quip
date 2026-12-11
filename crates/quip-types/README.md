# quip-types

> Part of [Quip](https://github.com/sam0x17/quip), a local coding agent. To install Quip, run
> `cargo install --locked quip-cli`. This crate serves Quip's own crates, and
> its API may change in any 0.x release.

Shared protocol and journal types for Quip.

This crate defines session, branch, run, and tool identities; fenced run leases;
immutable conversation nodes; durable commands and receipts; mailbox records;
and the versioned client protocol. Separate metadata, context, and mail revisions
allow callers to reject stale changes without conflating unrelated updates.

Content blocks distinguish text, reasoning, tool calls, images, blob-backed text,
resources, and loaded skills with source provenance. `TextBlobKind` keeps full
assistant text separate from reasoning when clients retrieve saved output.
A thinking block, or a reasoning blob, may carry a `ReasoningSeal`: the opaque
signature or encrypted reasoning a hosted provider returned with it, with the
provider family, endpoint key and model that produced it. Seals are never
shown and are left out of HTML exports; Quip's own JSONL export copies them
with the rest of the journal. They are omitted from stored JSON when absent,
so older records and their digests are unchanged. An older Quip ignores
the field. A seal this build cannot decode loads as `ReasoningSeal::unreadable`
instead of failing its message; its block stays sealed, so no model receives
it, and its text is still shown.
An assistant text block, text blob or tool call may carry an `ItemTag`: the id
and, for a message, the `phase` (`commentary`, `final_answer`) of the OpenAI
Responses output item it came from, so a later request can send the item back
as it came. Like a seal, a tag is omitted from stored JSON when absent, ignored
by an older Quip, and loads as none when this build cannot decode it.
Interrupted assistant output remains visible diagnostic history and cannot
authorize tool execution. A failed model attempt carries an optional
`AttemptFailure`, whose provider code the journal keeps only when
`is_provider_code` accepts it, and a run's optional `ModelRetry` describes an automatic retry
of its failed model request: the attempt, the policy ceiling, the
`TransientCause`, the bounded diagnostic, and whether the retry is scheduled,
requesting, failed, cancelled, or interrupted. Clients render a backoff's
countdown from its `eligible_at` timestamp. Unknown causes and statuses from a
newer Quip decode as `Unknown`, and older records without these fields load
unchanged.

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

The global settings file's preference tables are shared with clients:
`ContextPreferences` (`[context]`), `ThinkingPreferences` (`[thinking]`),
`GoalPreferences` (`[goals]`), `UiPreferences` (`[ui]`, with Pi's
`kebab-case` values and `quiet_startup` as `false`, `"header"` or `true`) and
`ImagePreferences` (`[images]`). Each table rejects unknown keys, fills missing
keys with defaults and omits defaults when written. Validation returns static
messages that never quote a value. `[thinking.models]` values are strings, so
external providers' effort names fit. `SettingsRevision` carries a saved
revision and its document digest across the protocol.

A lifecycle inspection reply carries `LiveSettingsStatus` in the optional
`settings` field of `LifecycleStatus`: the revision the daemon started from
(`structural`), the newest saved revision whose turn and per-use settings are
in effect (`hot`), the saved paths that wait for a restart and any error
reading the file. The field is omitted when absent, so older clients ignore it
and replies from older daemons decode with `None`.

A `ChatModel` also carries its context ceiling, output limit and image support.
These fields are optional on the wire: older clients ignore them, and models
from older daemons decode with zero limits and no images. `ListChatModels`
returns a `ChatModelCatalog`, the daemon's models and its default model, with
no chat. `ChatModelPreferences.scoped_thinking` holds Pi's requested
thinking level per scoped model, in Pi's spelling, and is omitted when empty,
so older binaries ignore it; one that rewrites the record drops it.
`ChatModelChange::ScopedThinking` replaces it inside a `Batch` or alone.
Protocol 4 added the request and the change.

`ProviderStatus::auth` names how a provider authenticates for `/login`'s
tags (`API key`, `account` or `subscription`), from a ready provider's slot
sources or an unusable one's reason code, and `off_in_settings` tells a
provider that is off apart from one `auto` hides. `ClientAction::CheckProvider`
asks the daemon to resolve one provider again for a chat and run its explicit
checks; the reply is a `ProviderCheckReport` of provenance fields and check
lines, all labels. Protocol 9 added the action, along with
`ChatModelChange::Effort`, the effort choice of a Claude or Codex model, so a
daemon from before them answers both with a version mismatch, as it answers
every request from a protocol 9 client.

`fuzzy` is a port of Pi 1.8's fuzzy matcher (`fuzzy_match` and
`fuzzy_filter`). It scores lowercase UTF-16 code units in `f64` with Pi's
operation order, so scores, ties and orderings equal Pi's. `PiThinkingLevel`
names Pi's seven thinking levels and parses only Pi's spellings. `clamp` picks
the nearest level a model offers: the requested level, else the first offered
level above it, else the nearest below, as pi-ai's `clampThinkingLevel`. A
model that offers no levels gets `None`. `clamp_by` does the same over any
settings that name Pi levels, such as an external model's efforts. The tests
compare the matcher and both clamps with outputs captured from Pi 1.8; the
generators under `tests/fixtures` record the source files and hashes they ran.

`skill_block` recognizes the text that a `/skill:name` command sends, so
clients and exports can show it as a skill block. It follows version 1.8.0
of the reference agent, whose license is retained in
[src/UPSTREAM-LICENSE](src/UPSTREAM-LICENSE). It trims with
`fuzzy::is_js_whitespace`, the whitespace JavaScript's `trim` removes, which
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
Clients send the two commands inside `ClientAction::SessionEnvironment`, which
the daemon checks before they commit. None of these types holds environment
names or values.

A `ProtocolError` can carry an `ErrorDetail` that a client acts on beyond the
message: `MissingWorkingDirectory` names the chat and the stored directory and
override, and `EnvironmentUnavailable` names the chat, its snapshot ID and an
`EnvironmentProblem`. Details hold IDs, paths and kinds only. The field is
omitted when absent, so older clients ignore it, and a kind or problem from a
newer daemon decodes as `Unknown`. Build errors with `ProtocolError::new` and
`with_detail`.

`ClientAction::Environments` addresses the snapshot files as a whole.
`EnvironmentAction::Purge` deletes those that no chat names once they are
older than a grace period of at least `MIN_PURGE_GRACE_MS`, and its
`PurgeReport` lists the deleted snapshot IDs and counts what was kept,
skipped or could not be deleted, never a file's contents or an unexpected
file's name. `EnvironmentAction::List` pages the snapshots by ID, at most
`MAX_ENVIRONMENT_PAGE` at a time. Its `EnvironmentPage` gives each snapshot
file's size and modification time and how many live, root and deleted chats
name it, and, for each snapshot that chats name but whose file is gone
(`missing`) or is not a private regular file of this user (`unreadable`), the
chats to refresh as `SnapshotHolder` pairs.

Part of the [Quip workspace](https://github.com/sam0x17/quip). The protocol
and product are under development; see the
[implementation plan](https://github.com/sam0x17/quip/blob/main/docs/implementation-plan.md)
and [progress record](https://github.com/sam0x17/quip/blob/main/docs/progress.md).
