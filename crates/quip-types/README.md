# quip-types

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

`TurnPreview` and `PreviewCursor` describe bounded, temporary model progress for
a particular run lease. A preview is a snapshot; its partial tool arguments are
never executable. Durable events have their own cursor. Blob upload and range
read messages carry full-text storage independently of journal record limits.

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
lines, all labels. The action is new within protocol 4, so an older daemon
refuses it as a request it cannot read.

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

`GetActiveRun` requests a session's authoritative unfinished run. Paginated
session queries use update time and ID as their cursor; paginated run queries
order opaque IDs and do not establish creation chronology.

Part of the [Quip workspace](https://github.com/sam0x17/quip). The protocol
and product are under development; see the
[implementation plan](https://github.com/sam0x17/quip/blob/main/docs/implementation-plan.md)
and [progress record](https://github.com/sam0x17/quip/blob/main/docs/progress.md).
Publication is disabled.
