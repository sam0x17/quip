# quip-store

> Part of [Quip](https://github.com/sam0x17/quip), a local coding agent. To install Quip, run
> `cargo install --locked quip-cli`. This crate serves Quip's own crates, and
> its API may change in any 0.x release.

The SQLite journal for [Quip](https://github.com/sam0x17/quip). It stores
sessions, immutable conversation trees, run ownership, tool outcomes, and mail
between sessions.

`Store` is synchronous. The runtime owns it on a blocking worker and acquires the
daemon directory lock before opening the database or recovering interrupted runs.
The store does not launch models, tools, or background agents.

Every successful command commits its projections, audit events, and receipt in
one `BEGIN IMMEDIATE` transaction. Repeating a command ID with the same body
returns its saved result before checking current revisions or leases. Reusing that
ID with a different body fails. JSON object key order does not affect this check;
array order does. Failed commands roll back and leave no receipt.

A saved receipt acknowledges past work. It does not authorize a runtime to launch
a tool again. `execute_with_disposition` returns `Applied` or `Replayed`, decided
within the same transaction; tool dispatch requires `Applied`. The `execute`
wrapper returns only the original command outcome for protocol compatibility.
Publish wake notifications only after a successful commit.

`replay_command` reads the same validated historical receipt before runtime
admission checks. It does not claim an executor or authorize new effects.
`BeginTurn` appends the user message and creates its selected-branch run in one
transaction. `SettleToolAndAppend` commits a tool outcome with its derived
conversation message and records `result_node_id`; retrying with a different
command ID cannot append another result. An identical standalone settled outcome
can acquire its missing result node without dispatching the tool again.
`MarkToolUncertain` blocks and fences the run while marking its started tools
unknown. Interrupted assistant nodes retain visible partial text and opaque
diagnostics, require their run lease, and cannot contain executable tool calls.

`RequestRunPause` durably records pause intent without changing the current epoch,
so an executor can finish recording cleanup. Further tool preparation, dispatch,
or first process binding is rejected. A racing completion becomes `Paused`, and
restart recovery preserves that state even when tool effects need reconciliation.
`ResumeRun` acquires a new epoch and clears the pause request.

`RecordModelRetry` is the executor's record of an automatic retry of a failed
model request, kept on the run as `model_retry`. `Schedule` moves a running run
to `Waiting` in the same epoch with reason `model_retry`, numbers retries in
order (at most 10, each delay at most ten minutes, diagnostics at most 1 KiB),
and stamps `eligible_at` from the journal clock. It is refused while any tool
of the run is unsettled, so a retry never follows accepted tool calls. `Begin` returns it to `Running`
without comparing clocks. Neither is accepted while a pause or stop request is
pending, so the executor pauses instead. `Succeeded` clears the record. `Fail` records the final
failure and blocks the run in the same transaction, with the usual pause and
stop overrides. Any other move out of `Running` or `Waiting` stamps a live record
by its target: paused or cancelled becomes `cancelled`, interrupted becomes
`interrupted`, blocked becomes a non-transient `failed` with the block reason,
and completion clears it. Restart recovery applies the same rule, so a scheduled
retry becomes an interrupted run and is never requested at startup. `ResumeRun`
clears the record, which starts a fresh retry budget. The record lives in the
existing run JSON, so no schema change is needed. Failed attempts are
`InterruptedAssistant` nodes whose optional `failure` holds the bounded
diagnostic, its transient cause, and the retry it scheduled.

The store enforces these boundaries:

- Session metadata revisions, branch context revisions, audit event sequences,
  and recipient mail sequences advance independently.
- Conversation nodes and audit events are append-only. Branch selection and forks
  preserve existing paths. Context edits must target conversational nodes on the
  current path; compaction records require the expected context revision.
- Each session has at most one nonterminal run, including paused and blocked runs.
  Actor writes require its current epoch and selected branch. Interrupting or
  resuming a run fences old workers by changing the epoch.
- Tool dispatch is recorded as `Started` before launching a process. Recovery
  marks these invocations `OutcomeUnknown`, including invocations with no process
  identity yet. `Prepared` invocations remain prepared. Unknown outcomes prevent
  a session from resuming or starting a replacement run until reconciled.
- Mail stays within one root session tree. Acceptance, delivery, and consumption
  use separate cursors. A node append can consume an explicit captured prefix
  atomically, leaving later arrivals unread. Duplicate mail IDs preserve the
  accepted sequence when their contents match.

The caller must restrict tool reconciliation to explicit recovery decisions.
Pausing a run interrupts execution and marks started tools unknown; a future goal
pause that lets a tool group finish must use separate goal state.

On disk, schema version 1 uses WAL, `synchronous=FULL`, foreign keys, and format
markers. Existing nonempty files are checked read-only before configuration
changes. Foreign and unsupported schema versions are rejected. On Unix, database
files use mode `0600`, newly created directories use `0700`, and database symlinks
or files owned by another user are rejected. Existing parent directories remain
the runtime's responsibility.

Queries accept at most `MAX_QUERY_ITEMS` items. Serialized records are limited to
1 MiB and returned pages to approximately 2 MiB of serialized payload
(`MAX_PAGE_BYTES`, which `quip-types` defines for clients as well). A byte
limit can shorten a page. Continue branch history from the last returned node
(newest first, exclusive cursor), and events or mail from the last returned
sequence. `list_sessions` currently returns a bounded recent window without a
pagination cursor.

`read_session_events` pages one session's events through the
`events_session` index, and `session_head` gives the sequence of its newest
event. `session_heads_since(after)` names each session with events after a
sequence and its newest one, reading only the rows after the cursor. A caller
that keeps the `last_event_sequence` it read after each transaction learns
which sessions later commits touched. Only committed rows are reported; the
next commit can reuse the sequence numbers of a transaction that rolled back.
`read_session_nodes` pages all of one session's nodes, on every branch, in the
order they were appended through the `nodes_session` index, continuing from the
last returned node. `session_node_times` reads when up to a page's worth of one
session's nodes were appended, without decoding them.

`list_runs` and `list_run_tools` page in ascending ID order with exclusive cursors.
Their indexes avoid sorting record payloads before the byte limit is applied.
IDs do not establish chronology, and pages are not a snapshot: a concurrent insert
below an already returned cursor can be omitted. Recovery enumeration requires
the runtime to stop admitting new work. `validate_record_size` can check complete
encoded records without allocating their JSON; callers checking only a payload
must reserve room for the surrounding event, receipt, or invocation.

`BlobStore::open(blob_directory)` creates an owner-only directory beneath an
existing private parent. `put(reader, media_type, max_bytes)` streams raw bytes
through a bounded buffer and computes SHA256 itself. A same-directory temporary
file is synced, renamed without replacing an existing digest, and followed by a
directory sync before returning `BlobRef`. Reuse verifies the existing file's
length and complete digest. A corrupt existing file is left untouched and causes
an error. Invalid UTF-8 is preserved byte for byte.

`put_with_cancel` checks a callback between reads and before activation; callers
must interrupt a blocking reader themselves. Read errors, limit overflow, and
cancellation remove the temporary file without publishing a new blob. Abrupt
process death can leave an inactive `.partial-` file. Blob publication and journal
commits are separate, so a later failed journal transaction can leave an
unreferenced blob. No automatic deletion or garbage collection runs yet.

`open_reader` verifies the complete file using bounded memory and returns a
seekable `BlobReader` at offset zero. `read_range` returns at most 1 MiB and verifies the
whole blob first. Reuse a reader and seek when making repeated range reads. Files
are immutable by convention; verification cannot prevent another process running
as the same user from changing a returned file later. Digests must be exactly 64
lowercase hexadecimal characters. Storage uses pinned directory descriptors and
rejects symlink entries, foreign owners, hardlinked blob files, and permissions
that grant group or other access.

`Store::in_memory()` keeps the database, journal, and temporary tables in RAM.
`BlobStore::in_memory()` accepts up to 128 MiB across 16,384 distinct blobs.
Its readers share immutable bytes. Both stores live for the duration of an
ephemeral chat.

Before dispatching an ephemeral tool that might have external effects, the daemon
records the harness-generated run and invocation IDs in the durable journal.
The first such intent activates schema 5. Settlement adds a success or failure
flag. On restart, `recover_interrupted` marks outstanding intents unknown.
`uncertain_ephemeral_effects` lists these IDs for manual reconciliation.

`RefreshSessionEnvironment` binds a chat to a new environment snapshot.
`SetSessionCwdOverride` records a directory for execution to use while the
stored one is missing: turns, `!` commands, goals and extension processes run
in the override, and clients clear it once the stored directory exists again.
Both refuse deleted chats and stale metadata revisions. With `descendants`, a
refresh also rebinds the agent chats that still share the previous snapshot.
With a new directory it moves the agent chats that work in the chat's own
directory, and an override reaches the same chats. A research or shared agent
spawned while its parent runs under an override gets the same override.
Worktree children keep their directory.

The first such change takes the environment-binding schema step, 17, after a
backup, with any earlier step the journal lacks, so older builds refuse the
journal instead of dropping the binding.
The change takes the step itself, after its checks, so a refused change writes
no backup and a change applied in a goal operation takes the step too. Once
the step is taken, `bind_imported_environment` records an offline binding as a
refresh into the new directory.

`ForkSession` can name the copy's directory and snapshot. Without them the copy
takes the source's effective directory, override included, and its snapshot.
Naming a snapshot lets an imported chat that was never bound be copied. A fork
writes no binding and takes no schema step. A deleted chat can be copied too,
as it can be exported: the copy is a new chat, and the deleted one stays as it
is.

`resolve_session` finds the chat a command line names by its ID or the start
of it, ignoring case: the chat with that ID, deleted or not, else the most
recently updated chat that is not deleted and whose ID starts with it, a root
chat before a sub-agent's, then one stored in the given directory. A root and
the chats it spawns within about a minute share the start of their IDs, so the
start of the user's own chat never names a newer sub-agent chat. A reference
with a character no ID has names none.

`SetChatTools` saves a chat's tool flags (`ToolFlags`: the reference CLI's `--tools`,
`--exclude-tools`, `--no-tools`, `--no-builtin-tools` and `--no-mcp`) under
the revision of its tool flag record, which starts at 0 and is separate from
the metadata revision. It refuses deleted chats, invalid flags and a stale
revision. Unchanged flags are returned without a write or an event. Changed
flags advance the revision and record `ChatToolsChanged`, also when they are
cleared, so the revision never goes back. A saved record this build cannot
decode, as a later build or a hand edit can leave, makes every read of the
chat and of the chats below it fail; default flags clear it whatever revision
is expected, with a revision past the one the record names, while other flags
are refused as the read is. `CreateSession` can carry flags,
saved at revision 0 in the same transaction; without them its request keeps
its earlier shape and hash. A fork or clone copies the source's own flags at
revision 0 but not its ancestors', since the copy is a root chat.
`tool_flag_chain` reads the flags of a chat and of each of its ancestors, the
chat first, in one recursive query of at most 17 levels; a level without
saved flags is `None`, and every level is listed even on a journal that never
saved any. Agent trees stop at that depth, and creating any other chat that
would sit more than 17 levels deep, root included, is refused, so the bound
holds. `chat_tools` reads, in the same query, a chat's own record with its
revision and the flags of each ancestor, the parent first; it reads a deleted
chat too, which only a change refuses.

The first non-default flags take the tool flag schema step, 18, after a
backup, with any earlier step the journal lacks, so older builds refuse the
journal instead of ignoring the flags. Refused, unchanged and default flags
take no step.

`environment_references` counts the live and deleted chats that name each
snapshot, and the root chats among the live ones. Runs, tools and goals hold no
snapshot ID, so a snapshot that no chat names is referenced by nothing the
journal keeps. The query is read-only. `read_environment_references` runs it on
a journal file opened read-only, for an offline purge, and returns `None` for a
missing or empty file rather than claiming that no chat names a snapshot.

`environment_holders` names, for each of some snapshots, the live chats to
refresh so that every live chat naming it is bound again: those with no live
ancestor that names it too, since a refresh with descendants rebinds the agent
chats below that ancestor. A snapshot listing uses it for snapshots whose file
is gone. `read_environment_holders` runs it on a journal file opened read-only.
`read_environment_roots` lists, from a journal file opened read-only, the live
root chats that name each snapshot, which `quip doctor` names when their
snapshots lack an MCP server's credential.

`sessions_under` lists the chats whose stored directory, override or agent
worktree lies in a directory, and whether each has a live run or an unfinished
agent. It opens the journal file read-only, so an offline rebind can find agent
worktrees under a moved state directory without taking a schema step.

`rewrite_cwd_prefix` moves the chats that `sessions_under` lists to the same
place under another directory, with their agents' worktree assignments, in one
transaction, so a rebind plans exactly what it moves. An offline rebind uses it
for finished agents in a moved state directory's worktrees. It refuses while
any of those chats has a live run or an unfinished agent, and it backs up the
journal first, taking the environment-binding step if needed, because each
chat whose directory moved gets a `SessionDirectoryChanged` event.

Importing existing chats, projecting model context, and managing goal state remain
outside this crate's current scope.

Run the focused checks with:

```sh
cargo test -p quip-store
cargo clippy -p quip-store --all-targets -- -D warnings
```

The integration tests cover transactional rollback after injected failure, CAS
races between connections, receipt replay, branch history, lease fencing, recovery
of uncertain tool outcomes, mail consumption, query size limits, and refusal to
modify foreign or newer databases. Blob tests cover interrupted writes, byte
preservation, deduplication, corruption, range bounds, and private file handling.
