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

A `SystemPatch` section is `SectionText`: text, which serializes as a plain
string as before, or `{"blob": ...}`, a reference to a blob that holds a
section longer than `MAX_INLINE_SECTION_BYTES` (64 KiB) as
`SECTION_MEDIA_TYPE` text of at most `MAX_SECTION_BLOB_BYTES` (4 MiB). Records
without such a section keep their bytes. Session pages carry the new form, so
it is part of local protocol 12.

The public `image` module's `read_image_dimensions` reads an image's stored
width and height from its PNG, JPEG, GIF or WebP header without decoding it,
as `ImageDimensions`. Vision token estimates in `quip-models` and the terminal
client's image lines share this one parser.

The public `rpc` module defines version 1 of `quip-rpc`, a session-level JSONL
protocol: the command envelope, `response` records with their keys plus
Quip's error codes and event ranges, `hello`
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
`GoalPreferences` (`[goals]`), `UiPreferences` (`[ui]`, with
`kebab-case` values and `quiet_startup` as `false`, `"header"` or `true`) and
`ImagePreferences` (`[images]`). Each table rejects unknown keys, fills missing
keys with defaults and omits defaults when written. Validation returns static
messages that never quote a value. `[thinking].default` is a `ThinkingLevel`,
any of the seven levels, stored as requested; Quip's four levels have the
same spelling as `ReasoningLevel`, so older files load unchanged.
`[thinking.models]` values are strings, so external providers' effort names
fit. `SettingsRevision` carries a saved revision and its document digest
across the protocol.

A lifecycle inspection reply carries `LiveSettingsStatus` in the optional
`settings` field of `LifecycleStatus`: the revision the daemon started from
(`structural`), the newest saved revision whose turn and per-use settings are
in effect (`hot`), the saved paths that wait for a restart and any error
reading the file. The field is omitted when absent, so older clients ignore it
and replies from older daemons decode with `None`. `goals_paused_at_startup`
counts the goals the daemon paused when it started because
`goals.resume_after_restart` is false. It is omitted at zero, so older clients
ignore it and replies from older daemons decode with 0.

A `ChatModel` also carries its context ceiling, output limit and image support.
These fields are optional on the wire: older clients ignore them, and models
from older daemons decode with zero limits and no images. `ListChatModels`
returns a `ChatModelCatalog`, the daemon's models and its default model, with
no chat. `ChatModelPreferences.scoped_thinking` holds the requested
thinking level per scoped model, spelled as in `ThinkingLevel`, and is omitted
when empty,
so older binaries ignore it; one that rewrites the record drops it.
`ChatModelChange::ScopedThinking` replaces it inside a `Batch` or alone.
Protocol 4 added the request and the change. `ChatModelState.default_thinking`
is the level a chat gets on its current model without a level of its own: the
saved level for that model, else the saved default, else the daemon's
default, clamped with `clamp`. The optional `thinking_default` is the
global default that the thinking selector marks, as saved and spelled as in
`ThinkingLevel`. The optional `switch_thinking` maps other local models to
the levels the chat would get on switching. For other external models,
`switch_effort` maps model IDs to saved efforts that would apply when the
chat has no supported effort of its own. Older clients ignore these fields.
Absent maps decode as empty and empty maps are omitted.

A chat's model state and the `GetDisplayProfile` reply carry a
`DisplayProfile`. Its optional `context_policy` is the `ContextPolicyView` a
turn starting now gets under the `[context]` settings: whether compaction is
automatic, the trigger, and a `ContextBudget` each for the reserve and the
recent tail with the tokens in effect, the configured value (`None` when sized
automatically) and a `ContextClamp` naming why the two differ. Its
`fixed_tokens` are the system prompt and tool-schema tokens every request
carries, and `fixed_counted` says whether the backend's tokenizer counted them
rather than estimating them from their bytes. The field is omitted when
absent, so older clients ignore it and profiles from older daemons decode with
`None`; within it, `fixed_tokens` is omitted when absent and `fixed_counted`
when false, and views from older daemons decode with `None` and `false`. A
clamp reason from a newer Quip decodes as `Unknown`.

`ProviderStatus::auth` names how a provider authenticates for `/login`'s
tags (`API key`, `account` or `subscription`), from a ready provider's slot
sources or an unusable one's reason code, and `off_in_settings` tells a
provider that is off apart from one `auto` hides. `ClientAction::CheckProvider`
asks the daemon to resolve one provider again for a chat and run its explicit
checks; the reply is a `ProviderCheckReport` of provenance fields and check
lines, all labels. Protocol 9 added the action, along with
`ChatModelChange::Effort`, the effort choice of a Claude or Codex model, so a
daemon from before them answers both with a version mismatch, as it answers
every request from a protocol 9 or later client. Protocol 10 added
`TurnPreview::notices`, the one-time notices of the Claude and Codex
transports, which the daemon counts as shown once it has written an answer
that hands a client the preview; `ClientAction::GetTurnPhase`, a run's phase
for a client that shows no preview, which leaves the notices due; and
`ProviderStatus::transport`. Protocol 11 added saved tool selections
(`SetChatTools`, `CreateSession.tools` and `GetChatTools`),
`ResolveSession`, the `Environment` pause cause and `BeginTurn.supersede`, so
a daemon from before them answers with a version mismatch. Protocol 12,
which also carries the blob form of a `SystemPatch` section described above,
added `ClientAction::ReadBranchAfter`, the nodes after one a client already
shows on a branch's current path, newest first and bounded as `ReadBranch`
pages are, or `Conflict` when that node is no longer on the path; a terminal
reads the page again with `ReadBranch` then. It also added
`ClientAction::ListSessionCards`, the cards of up to `MAX_SESSION_CARDS`
(100) chats in one request, each as `GetSessionCard` reads it, in the order
asked, within `MAX_PAGE_BYTES` of JSON and a quarter of a second of reading:
`ServerResult::SessionCards` names the chats left out after either bound in
`more`, and leaves out chats the journal does not hold. The daemon reads
each card in a journal job of its own, so other requests run between them.
And it added `ClientAction::LatestSessionAt`, the chat `quip continue` opens:
the most recently updated chat stored in a directory that is neither deleted
nor a sub-agent's, in `ServerResult::SessionMatch`, with directories compared
by their components.

Protocol 13 distinguishes `ChatModelChange::Context(Some(1_048_576))` on a
local model from `Context(None)`. The first pins 1M even when the automatic
window is also 1M. The second follows `ModelContext.default`, which can be
smaller than the largest choice. A protocol 12 daemon can clear the pin,
and a protocol 12 terminal can mistake the largest choice for the default.
Mixed versions get a version mismatch. The lifecycle protocol stays at 1
so `quip restart` still works.

`fuzzy` is the fuzzy matcher (`fuzzy_match` and `fuzzy_filter`). It scores
lowercase UTF-16 code units in `f64` in a fixed operation order, so scores,
ties and orderings match the captured reference outputs exactly. `ThinkingLevel` names the seven thinking
levels, `off`, `minimal`, `low`, `medium`, `high`, `xhigh` and `max`, and
parses only those spellings. `clamp` picks
the nearest level a model offers: the requested level, else the first offered
level above it, else the nearest below. A
model that offers no levels gets `None`. `clamp_by` does the same over any
settings that name these levels, such as an external model's efforts. The tests
compare the matcher and both clamps with captured reference outputs; the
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

`ToolFlags` holds the `--tools`, `--exclude-tools`, `--no-tools`,
`--no-builtin-tools` and `--no-mcp` choices for one chat, and `ToolSettings`
the global `[tools]` settings table. `ToolFilter` resolves them for a chat and
its ancestors. Each ancestor's selection is a ceiling for its descendants, and
settings exclusions apply to every chat. A child always keeps the agent tools
that reach its parent, and `load_skill` follows `read` and `bash`. Names match
as follows: an entry is an exact name, or a pattern in which `*` matches any run
of characters. `ClientAction::GetChatTools` answers with a `ChatToolsState`:
the chat's own `ToolFlagRecord`, whose revision `SetChatTools` expects, and the
saved flags of each ancestor, the parent first and `None` for one without a
selection. `ClientAction::ResolveSession` names a persistent chat by its ID or
the start of it, as a command line does, and answers with
`ServerResult::SessionMatch`, `None` when no chat matches.

`Session::binding` records the revision, time and source of a chat's
environment snapshot. After "Continue in", it also holds a `cwd_override`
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
