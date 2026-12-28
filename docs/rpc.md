# Session RPC

Run `quip rpc` or `quip --mode rpc` to control one chat over stdin and
stdout. This document specifies `quip-rpc` version 1. The daemon has its
own local protocol and version. Only trusted programs should control the
client. A host can start tools, run shell commands, import and export files
and change saved preferences.

## First turn

Start the daemon as usual. Launch `quip rpc --name "Review"` in the project
directory with a pipe for each stream. Read stdout continuously, and keep
stdin open until the turn settles. Diagnostics and trust notices go to stderr.

1. Wait for `rpc_ready`. Check `protocol` equals `quip-rpc` and `version` is 1.
   Save `session.id` and `eventCursor`. The record also contains `minVersion`,
   `quipVersion`, `limits`, `capabilities` and the session's `cwd`, `name` and
   `ephemeral` flag.
2. Write each command below on its own line, flushing after each write.
   Wait for a successful reply to `h` before relying on those capabilities.

```jsonl
{"id":"h","type":"hello","protocol":"quip-rpc","versions":[1],"capabilities":["subscribe","get_events","cancel"]}
{"id":"p","type":"prompt","message":"Summarize the changes in this directory."}
```

3. A successful response to `p` with `data.disposition` equal to `started`
   identifies the turn in `data.runId`. Its first events can arrive before
   this response. Display previews as they arrive and replace them with
   the committed messages on `message_end`. Wait for `agent_settled` before
   treating the turn as finished. Inspect `aborted` and `get_state` for a
   paused or blocked turn.
4. Send more commands or close stdin to detach. Reopen a saved chat with
   `quip rpc --session ID`. Save the cursor with its session ID.

For a single prompt, `quip --mode json "Summarize these changes"` also
accepts print-mode input. After acceptance it writes a `session` record
with `version` 3, `id`, `timestamp` and `cwd`, then session events through
`agent_settled`. It uses print-mode exit codes. For Quip's native one-turn
journal and preview records use `quip --json`. Programs using the old raw
daemon proxy can opt in with `quip rpc --raw-ipc`, without chat flags.

### Chat selection and trust

By default RPC creates a saved chat. `--continue` opens the newest saved
chat here or creates one. Use `--session ID` for a specific chat, `--fork`
with a source, or `--no-session` for an ephemeral chat. A saved chat uses
its recorded directory, which must exist. The interactive picker is
unavailable. Send prompts as commands. Positional prompts, `@file`,
`--print` and `--json` are invalid in RPC mode.

Use `quip rpc --session-id review-1` to create or reopen the chat with
that label in the current directory. The `rpc_ready` record reports its
UUID. You can also give a UUID directly. With `--fork` or `--no-session`,
the ID must be unused. It applies only to the launch chat. A later
`new_session` gets a new ID.

Chat flags can precede or follow `rpc`. Model choices apply on each binding.
`--name` applies to the first chat. A trust choice with `--approve` or
`--no-approve` applies each time the process binds a chat. Without a choice,
check stderr for the project's trust notice. Tool processes marked with
`QUIP_TOOL_PROCESS` cannot use these flags or make trust choices through the
raw proxy. The daemon checks current permissions as work proceeds.

Resource flags apply to each root chat bound by this process. For
example, `quip rpc -np --prompt-template ./review.md` exposes only
that template. The `get_commands` response uses the `temporary` scope
for explicit templates and skills. Command discovery can start an approved
extension. Each connection, including a replacement after a disconnect,
requires confirmation of the selection from the daemon.

## Records and ordering

Use UTF-8 JSON objects separated by LF. A single CR before LF is removed.
A final line at EOF is accepted. Invalid UTF-8 becomes U+FFFD. A line break
inside a JSON string must be escaped. Field names use camel case except
inside native journal data. Ignore unknown fields, record types and enum
values. Adding them is compatible within version 1.

Each command has a string `type` and an optional string `id` of at most 256
UTF-8 bytes. Use distinct IDs for outstanding commands. Responses have
`type` equal to `response`, the same `id` when valid, a `command` when known
and a boolean `success`. A successful response can omit `data`. An explicit
`null` result has meaning. A failure carries `error`, `code` and `retryable`.
Malformed JSON and oversized input get a `parse` response without an ID.
The reserved input `extension_ui_response` is ignored without a reply.

```jsonl
{"type":"response","id":"h","command":"hello","success":true,"data":{"version":1,"capabilities":["subscribe","get_events","cancel"]}}
{"type":"response","id":"x","command":"get_state","success":false,"error":"Request cancelled","code":"cancelled","retryable":false}
```

- Match replies by ID. Chat changes are serialized in input order. A read
  waits for preceding changes and can finish after a later read. Shell,
  compaction and extension jobs release their place once started.
- A journaled change can include `commandId` and an `events` range with
  `first` and `last`. The corresponding event records for the bound chat
  precede the response unless the 10-second wait expires and
  `eventsPending` is true. Read through that range before relying on a
  local mirror. A client request ID provides correlation only. Resending a
  command after losing its reply can repeat a side effect.
- The input limit is 72 MiB per line and the output limit is 64 MiB per
  record, excluding LF. The process discards oversized input through the
  next LF and keeps serving. At most 32 ordinary requests can be active.
  The seven control commands below remain available. Bounded queues
  eventually stop stdin reads when the host stops reading stdout.

## Commands

Fields listed below are in the command object. Optional fields can be
omitted. The [wire fixtures](../fixtures/rpc/v1) pair example input with
selected output fields. Their `dir` and `record` wrappers are test data.

### Control

| Command | Fields and result |
| --- | --- |
| `hello` | Optional negotiation. Send `protocol`, `versions` and optionally `capabilities`. The answer gives the chosen version and accepted names. Use only capabilities the process advertises. |
| `ping` | Returns `daemonPid` and `eventCursor`. |
| `subscribe` | Set any of `sessionEvents`, `journal`, `previews` (booleans), `images` (`ref` or `inline`) and `after` (journal cursor). Omitted options keep their values. |
| `cancel` | Supply `targetId`. The result's `state` is `cancelled`, `too_late`, `completed` or `not_found`. The target gets its own reply. |
| `abort` | Stops pending turn input and requests a pause for the active turn. Returns its `runId` and `state` after it stops, or an empty object if idle. |
| `abort_retry` | Requests a pause during scheduled retry backoff. Leaves ordinary waits and active requests alone. |
| `abort_bash` | Cancels this process's shells and the running user shell on the active branch. Succeeds when idle. |

### Turns, tools and preferences

| Command | Fields and result |
| --- | --- |
| `prompt` | Send `message` and optional `images`. For an active turn set `streamingBehavior` to `steer` or `followUp` to enqueue. Without it an active turn returns `conflict`. The disposition is `started`, `queued` or `handled`. |
| `steer`, `follow_up` | Send `message` and optional `images`. Steering interrupts at a delivery point. Follow-ups wait for the turn's reply. A queued message gets a `queuedId`. |
| `get_queue`, `clear_queue` | Inspect or remove pending messages on the active branch. Clearing returns their texts grouped by `steering` and `followUp`. |
| `resume_run` | Continue an unfinished turn after resolving its blocker. Returns `runId`. |
| `get_commands` | List available slash commands including extensions and `skill:` entries. |
| `compact` | Optional `customInstructions` up to 8,192 bytes. Returns the checkpoint summary and first retained entry. |
| `bash` | Run `command` in the chat directory. Set `excludeFromContext` to true to keep it out of model input. Returns output, cancellation and truncation status, exit code when available and a `fullOutput` blob when needed. |
| `set_auto_retry`, `set_auto_compaction` | Save the boolean `enabled`. |
| `set_steering_mode`, `set_follow_up_mode` | Save `mode` as `one-at-a-time` or `all` for the corresponding queue. |

The four preference changes affect the saved configuration. Read
`autoRetryEnabled`, `autoCompactionEnabled`, `steeringMode` and `followUpMode`
from `get_state`. A concurrent conflicting edit can return `conflict`.
If the connected daemon uses a different state or configuration directory,
the edit returns `conflict` and leaves both configurations alone.
An embedded runtime without a settings writer can reject these changes.

An image block contains `type` equal to `image`, base64 `data` and `mimeType`.
The limit is 16 images, 4 MiB each and 32 MiB total. Each queued image adds
a label such as `[image 1]` to the end of the text, even for an image alone.
Prompt templates and skills expand once. Send extension commands with
`prompt` and a slash message. They cannot be queued. They can emit
`extension_ui_request` notifications and widgets or `extension_error`.
Version 1 has no interactive extension dialogs.

### Chat and model changes

| Command | Fields and result |
| --- | --- |
| `new_session` | Start a chat in the working directory using the process's original persistence choice. |
| `switch_session` | Supply `sessionId` or `sessionPath`. A file path is relative to the working directory and triggers import. |
| `fork`, `clone` | Fork before the user message identified by `entryId`, returning its text, or clone the entire active path. Both bind the new chat. |
| `set_session_name`, `delete_session` | Rename with `name`, or archive the bound chat. An archived chat stays readable. |
| `export_html`, `export_jsonl` | Export to optional `outputPath` or a file named for the session in the working directory. |
| `set_model`, `cycle_model` | Choose `provider` and `modelId`, or cycle within the model scope. |
| `set_thinking_level`, `cycle_thinking_level` | Set `level` or cycle the available levels. Check the returned effective level. |
| `set_context_tokens` | Set `tokens` to an offered size or JSON `null` for automatic sizing. |

Use `expectedRevision` with the current `sessionRevision` for rename or
archive, or `modelRevision` for model, thinking and context changes. A stale
revision returns `conflict`. An ephemeral chat cannot be forked, cloned or
exported.

### Reads

| Command | Fields and result |
| --- | --- |
| `get_state` | Session and branch IDs, directory, model, revisions, preferences, streaming, compaction, queue counts, run and cursor. `sessionFile` is null. |
| `get_session_stats` | Chat statistics including usage. |
| `get_available_models`, `get_available_thinking_levels` | List model or thinking choices. |
| `get_messages` | Active context messages, optionally paged by `offset` and `limit`. |
| `get_entries` | Entries in write order, optionally after entry ID `since`, with optional `limit`. |
| `get_tree` | Entry tree and leaf ID. |
| `get_fork_messages`, `get_last_assistant_text` | List user messages across branches or retrieve the last assistant text. |
| `read_blob` | Supply `blob` with `sha256`, `bytes` and `mimeType`, optional byte `offset` and `length` of 1 to 65,536. Decode `base64` and advance by the decoded size. |
| `get_events` | Native journal events after required `after`, oldest first, and the chat's `head`. Optional `limit` up to 256. |

`get_session_stats` counts `tokens` across the whole chat, including earlier
branches and compacted history. When the context window is known,
`contextUsage` reports the latest measured assistant reply on the active
branch. Its `tokens` include the prompt and output, and `percent` gives
their share of `contextWindow`. After a compaction checkpoint, `tokens` and
`percent` inside `contextUsage` are JSON `null` until a new reply records a
prompt count. A new chat starts at zero.

For `get_messages`, `get_entries` and `get_tree`, request `blobs` equal to
`ref` to avoid inlining large bodies. Page a large result after `too_large`.
When a system section is missing or corrupt, `get_entries` and `get_tree`
keep its blob reference alongside the readable sections. A missing message
body still fails an inline read, even if a section uses the same blob.

## Events and recovery

Session events and previews are initially enabled. Journal events are off
and event images use references. Events from a journal commit share its
`seq`. Several records can have the same sequence number.

- `agent_start` begins an attempt. `turn_start` and `turn_end` enclose
  messages and tools. A message has `message_start`, zero or more
  `message_update` previews and `message_end`. Use the committed message
  even when intermediate deltas were coalesced.
- `tool_execution_start` and `tool_execution_end` describe model tools.
  `bash_execution_update` carries a user shell request's `id` and `delta`.
  A `gap` means to consult the final output. `queue_update` reports pending
  inputs. During a tool call, `queue_update` and `get_queue` can also include
  `toolDialogue`, an ordered list of delivered messages with `id`, `preview`
  and `reply`. An empty reply shares the next answer. These messages do
  not count toward `pendingMessageCount`. They move to history after the
  tool results arrive. Match the user message by ID to avoid duplicates.
  `compaction_start` and `compaction_end` report checkpoint work.
- `run_wait` names the current delay before a model request in `wait.kind`.
  It can be `queued` (with `ahead`), `engine`, `model` or `codex_calibration`.
  A null `wait` clears it. Ignore unfamiliar kinds.
- `run_state` describes a wait. `agent_end` can indicate `willRetry` or
  `goalContinues`. A retry emits `auto_retry_start` with `attempt`,
  `maxAttempts`, `delayMs` and `errorMessage`, then `auto_retry_end` with
  the result. A retry or continuing goal can span multiple attempts.
  `agent_settled` ends the sequence.
- Use `notice` for diagnostics. Refresh cached state on `session_info_changed`,
  `session_archived`, `session_unarchived`, `model_changed`,
  `thinking_level_changed`, `branch_changed` and `goal_changed`.
- `connection_state` reports a lost or restored daemon connection. A
  `resync` can signal replay, a changed branch or chat, a preview gap,
  reconnection, a lost session or an omitted record. Drop provisional
  content and reload state and messages. After `session_bound`, use the
  new session's cursor. A lost ephemeral session requires `new_session` or
  `switch_session`.

For reliable replay, save the last fully applied journal cursor per chat.
Request `subscribe` with `journal` true and `after` set to that cursor.
Apply `journal_event` records idempotently or page with `get_events`.
Session events after a rewind resume at the next run start. A cursor ahead
of the chat's head is invalid. An oversized event can contain an `omitted`
marker followed by `resync` with reason `record_omitted`.

### Cancellation and failures

`cancel` can stop a read or an unsubmitted change. A submitted durable
change normally completes and cancellation reports `too_late`. Cancelling
a running shell can produce a successful shell reply with `cancelled` true.
Cancelling an `abort` after the pause was submitted stops the wait and
returns a failure with `applied` true. Check the run before doing more work.
An abort preserves queued messages. Use `clear_queue` to discard them.

A tool cut short by an abort can leave a blocked run with an unknown effect.
Check what the tool did. In a saved chat, record the result with
`/reconcile` or `quip run reconcile-effect RUN TOOL succeeded|failed` for
each affected call, then send `resume_run`. In an ephemeral chat, inspect
the effects and continue in a new chat with `new_session`. Version 1 has
no command to reconcile an effect.

| Failure code | Client action |
| --- | --- |
| `parse_error`, `invalid_request`, `unknown_command`, `duplicate_id`, `too_large` | Correct the input, use distinct IDs or request less data. |
| `not_found`, `conflict`, `not_running`, `cancelled` | Check current state and the specific diagnostic. |
| `busy`, `daemon_unavailable`, `daemon_timeout` | Retry later only when `retryable` is true. Check for effects before resending a job. |
| `unsupported`, `version_mismatch`, `daemon_incompatible` | Check capabilities and versions. Restart the daemon if the client requests it. |
| `session_unavailable`, `internal` | Rebind a lost chat or investigate the reported failure. |

### Exit status

A startup failure leaves stdout empty. Status 1 covers argument and general
startup errors, 3 a blocked or incompatible operation, 7 a missing session
and 8 an unreachable daemon. EOF and a closed output pipe detach with
status 0. SIGHUP and SIGTERM detach with 129 and 143. SIGINT during work
requests an abort and keeps serving. An idle SIGINT or a second within two
seconds exits 130. Detaching can leave a saved chat's work running.

The [reference captures](../fixtures/rpc/reference) record compatible
event shapes and intentional differences. See the
[development guide](development.md) for implementation and test details.
