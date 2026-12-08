# strapon implementation plan

Status: draft for Claude Fable review. This document plans the rewrite; implementation has not started.

## 1. Product and agreed scope

Build an independent Rust coding-agent harness with a Pi-inspired terminal interface. Preserve the useful workflows exposed by qwen-pi, replace its TypeScript/Python/shell harness code, and add persistent goal loops and coordinated subagents. The repository is `~/workspace/strapon`, published as `sam0x17/strapon`, MIT licensed, with `sam0x17` as the crate author. No crates.io publication is authorized.

Decisions supplied by the user:

- All harness logic is Rust. Retain oMLX and Lightpanda as external engines. Retain the narrowly scoped Python Qwen4 cache fix as a pinned backend patch until upstream fixes it.
- Support Apple Silicon macOS and x86_64 Linux with NVIDIA CUDA in the first complete release. Linux includes managed local inference; selecting its backend and model artifacts is an early feasibility gate. The user permits lower-bit quantization and a smaller measured context on the 24 GiB RTX 4090 host, retaining both Qwen variants. The Mac keeps its current 8-bit/1M profile.
- Preserve current workflows; TypeScript extension compatibility is unnecessary. Provide a native Rust extension path.
- Runs belong to a daemon and continue when a terminal closes. Goals continue until complete, blocked, paused, or cancelled. Restart recovery resumes eligible work.
- `strapon resume` opens a cross-project picker with running chats first, including detached runs and their child agents.
- Coordinated subagents are in the first release. Coding children use isolated Git worktrees by default, with explicit integration. Parent and child communicate in both directions during work.
- Full tool access is the default and is configurable through settings. Executable project resources have a separate trust decision.
- There is no default work budget. Local token usage is not a spending concern. Context limits remain a resource constraint; token counts are diagnostics, not a reason to stop a goal.
- The agent verifies stated acceptance criteria and runs applicable tests before marking a goal complete. A separate reviewer is optional.
- Import existing qwen-pi settings and chats without modifying originals. Reuse weights and preserve the old installation for rollback.

“Full parity” means the installed coding-agent workflows in section 3, including features supplied by Pi itself. It excludes Pi's hosted sharing/bug-report services, npm/git package installer, TypeScript extension ABI, JavaScript codemode, and unconfigured cloud-provider login integrations. Local HTML/JSONL export, generic model endpoints, MCP, skills, themes, and prompt templates remain in scope. Commands that belonged only to the excluded Pi services should explain their replacement or absence, rather than silently run something else.

The complete release requires all gates below. Intermediate milestones are usable previews and must not be advertised as full replacements.

## 2. Baseline and constraints

The baseline is qwen-pi 0.1.1, commit `f9beada9cbe403ad7bb28870234dcd97a2280c49`, with Pi 1.8.0, oMLX 0.8.5, and Lightpanda 1.0.7. Inventory sources are the [qwen-pi README](https://github.com/sam0x17/qwen-pi/blob/f9beada9cbe403ad7bb28870234dcd97a2280c49/README.md), its `config/`, `scripts/`, `pi/`, and `tests/` directories, and the installed Pi 1.8.0 documentation under `docs/{usage,cli,session-format,sessions,rpc,configuration,security}.md`. Source-derived requirements are acceptance targets; prior measurements are not new strapon results.

Current Mac profile:

| Item | Baseline |
| --- | --- |
| Host | M5 Max, 128 GiB unified memory |
| Default model | `zviratko/Qwen4-35B-A3B-Uncensored-oQ8e-mtp` at `8bc9462d38ad77ac86149115145712cccc5f51d3` |
| Standard model | `mlx-community/Qwen4-35B-A3B-oQ8e-mtp` at `a6ecad024f2202ba0f0969d5f98d2e4498494619` |
| Context / output | 1,048,576 / 32,768 tokens, output includes reasoning |
| Compaction | Start near 983,040; reserve 65,536; recent tail 16,384 |
| Reasoning | `off`, `low`, `high`, `xhigh`; default `high` |
| Storage / memory | About 62.1 GB downloaded per variant; about 58 GiB loaded idle |
| Prior large request | 1,014,927 input tokens, about six minutes uncached, about 103 GiB peak footprint |
| Lifetime | Lazy load; unload after 900 idle seconds; 0 disables idle unloading |

The current backend permits one simultaneous inference request. Multiple resident model engines are separate weight allocations in memory, sharing files on disk. The existing capacity heuristic is 64 GiB per engine plus 16 GiB OS reserve: one engine on 128 GiB, three on 256 GiB. It does not establish that several million-token requests fit simultaneously.

The oMLX patch evaluates derived Qwen4 pooled-indexer buffers at prefill boundaries. Removing it revives a measured memory leak. Keep its version guard and real-MLX regression. MTP stays disabled. A Rust HTTP client cannot replace this internal MLX hook. Package the exception explicitly under backend compatibility assets; do not retain Python orchestration around it.

## 3. Parity contract

Every row needs a scripted fixture or a recorded manual/live qualification before the complete release.

| Area | Required behavior | Acceptance evidence |
| --- | --- | --- |
| Installation | Cargo install plus setup, pinned engines/artifacts, no checkout required, rerunnable setup, resumable aggregate byte/speed/ETA progress, plain redirected output | Clean-machine install; interrupt and resume; corrupt/truncated file; spaces in paths; concurrent setup |
| Lifecycle | Start/stop/restart/status/doctor/path; login service; lazy load; idle unload; activity protection; explicit forced stop | Load/unload/reload with stable service ownership; active, queued, and loading requests block teardown |
| Models | Two baked-in variants, uncensored default, correct reasoning and sampling, streaming text/thinking/tool calls, images, usage, model selection | Same prompt/tool/image fixtures against pinned backend; exact request payload checks |
| Settings | Global TOML; model/instances/idle/browser/prompt/skills; appearance and keybindings; requested versus applied revision; safe edits | Concurrent edit conflict; invalid TOML untouched; long prompt through stdin; failed apply preserves prior working generation |
| Built-in tools | `read`, `write`, `edit`, `bash`, `grep`, `find`, `ls`; bounded output with retrieval; image reads | Unicode and spaced paths; exact multi-edit semantics; failed edit unchanged; ignores; binary files; timeout/nonzero/cancel |
| Browser | All 13 Lightpanda MCP tools, keyless search, per-session browser state, limits and toggle | Discover every tool; representative navigation/search/interaction; disabled state prevents stale-session calls |
| Skills | Global Codex/Claude/enabled Claude plugin skills, extra dirs, metadata first, bodies on demand | Deduplication/cycles/disabled plugin fixtures; real `fix-slop` selection and load |
| Context | Manual/automatic compaction, bounded summaries, overflow and memory recovery, raw history preserved | HTTP/stream failures; giant tail; cancelled/empty/truncated/tool-calling summary; receipt retained across compaction and resume |
| Sessions | Save/resume/continue/explicit session/name; `/rename`; branches/tree/fork/clone/new; cross-project picker | Restart and resume; branch-relative projections; rename never enters model context; missing cwd handled explicitly |
| Interaction | Streaming transcript, collapsible tools/reasoning, usage/context footer, multiline editor/history/external editor, slash/path completion, files/images | PTY scenarios, Unicode/paste, resize, long transcript, editor round trip |
| Input control | Steering versus follow-up queues; retrieve queued text; abort; `!` context shell and `!!` excluded shell | Deterministic delayed tool/model fixture proves ordering and context inclusion |
| Resources | Project/global instructions, prompt templates, themes, keybindings, reload, resource paths and tool selection | Precedence/trust fixtures; malformed resource error; no execution of imported TS |
| Interchange | Print/piped input, JSONL events, JSONL RPC, local HTML/JSONL export/import, copy, ephemeral sessions | Stdout contains records only; request correlation; cancellation/backpressure; no secret expansion in exports |
| MCP | Lightpanda and configured local/remote MCP servers; list/enable/disable/status; capability discovery | Initialization, notifications, cancellation, timeout, reconnect, authentication failure |

Do not copy upstream implementation by assumption. Inspect API behavior and licenses when porting; retain required notices for any derived code. Test behavior against the pinned baseline, not an evolving latest Pi release.

## 4. One Cargo workspace

Start with the boundaries below. Each crate has a focused public API, examples where useful, its own README/license metadata, and path dependencies paired with versions. Keep smaller features as modules until an independent consumer justifies another crate.

| Crate | Responsibility | Workspace dependencies |
| --- | --- | --- |
| `strapon-types` | Versioned messages, content blocks, session events, tool schemas, IDs, goal/agent states, IPC frames | None |
| `strapon-store` | SQLite event journal, transactions, projections, attachments, imports/exports | types |
| `strapon-models` | Streaming provider client, capabilities, catalog, tokenizer interface, download and backend adapters | types |
| `strapon-tools` | Native tools, MCP client, Lightpanda session ownership, skill discovery, extension SDK/protocol | types |
| `strapon-agent` | Turn execution, context construction/compaction, goals, scheduling, subagent coordination | types, store, models, tools |
| `strapon-runtime` | Settings, setup/update/migration, daemon, service integration, IPC server/client | types, store, models, tools, agent |
| `strapon-tui` | Pi-inspired terminal UI driven by the IPC client; no inference or tool ownership | types, runtime client feature only |
| `strapon` | Thin CLI binary and entry points | runtime, tui |

`strapon-runtime` has separate `client` and `server` Cargo features. Its client module cannot import server modules or require the agent/backend dependencies. CI checks the client-only build to enforce the dependency boundary. If feature isolation becomes awkward, split a client crate before widening the dependency graph. A nonpublished `strapon-test-support` package owns fake servers, failure injection, and shared fixtures.

Use Rust 2024, a pinned minimum supported compiler established in milestone 0, workspace dependency/lint configuration, a checked-in lockfile, and `publish = false` on every package until publication is explicitly authorized. Candidate libraries: Tokio, Serde, clap, Ratatui/crossterm, reqwest/rustls, rusqlite, toml_edit, tracing, indicatif, ignore/grep crates, and a maintained Rust MCP implementation. Validate versions, licenses, cancellation behavior, and portability before committing to them.

No shell, Node, or Python runs agent, settings, setup, or service control logic. Launch external engines and user shell commands with typed process arguments. Install Python/uv only as needed for an external inference backend. Generated launchd plists and systemd units invoke a stable installed Rust executable directly.

External Rust extensions use versioned stdio messages and a Rust SDK. They may add tools, commands, and declarative UI panels within advertised capabilities. The SDK is a `strapon-tools` feature used with default features disabled; it must build without the native-tool or MCP-client dependencies, and CI checks that configuration. Split a dedicated SDK crate if feature isolation stops holding. In-process traits serve built-ins and embedders; promise no stable Rust dynamic-library ABI. MCP remains the tool-only integration path. Port themes/templates as data, not executable TypeScript.

## 5. Daemon, persistence, and recovery

One daemon per canonical state directory owns session execution, the database, model admission, browser processes, and child agents. TUI, print mode, and RPC are clients of the same runtime. Closing a client detaches it. `/quit` detaches. Escape or Ctrl-C aborts the current turn and, when that chat has an active goal, pauses its continuation until `/goal resume`; a one-off turn ends interrupted. `/goal pause` stops new goal turns while allowing the current tool group to settle unless an abort is also requested. Show the resulting goal state in the UI. An aborted child reports interruption to its parent.

Use a private Unix socket under the canonical state directory on both target platforms, a process lock keyed to that canonical directory, and socket ownership checks. Reject a second daemon pointing at the same state through another config home or symlink; record the state/config binding and require an explicit offline rebind to change it. Protocol negotiation rejects incompatible major versions with an upgrade/restart explanation. The same binary provides `strapon daemon run`; launchd or a systemd user unit supervises it. On Linux, explain when user lingering is necessary for logout survival and install it only through the available OS authorization flow. Without a service manager, `strapon daemon run` is supported explicitly; persistence across logout is conditional on its supervisor.

Boot recovery means work resumes when the configured user service starts. On macOS this normally follows login, not execution while the user account is logged out after reboot. Document that distinction. Reattaching never starts a second executor.

Session creation captures the launching client's environment into a versioned, owner-only local environment store, separate from transcript data. Shell tools, `!`/`!!`, stdio MCP servers, and native extensions launch with a cleared environment plus this snapshot and documented per-tool overrides; children inherit the parent's snapshot. The configured shell is non-login so the service manager's environment or login profiles do not silently replace the snapshot. Cwd/PWD are set for the actual session/worktree, and the Lightpanda credential filter still applies. Restart reuses the same environment revision. Refreshing it from a newly attached client is explicit, takes effect at a turn boundary, and is visible in session metadata. Imported Pi sessions require an initial environment binding because Pi does not record that snapshot. Engine installation/service processes use their own curated environment instead of a chat's snapshot.

Environment snapshots may contain credentials. Store them only in the protected local environment store, reference them by opaque ID, and exclude their values from logs, IPC diagnostics, model context, exports, and ordinary session backups. Runtime access to the private socket can supply a snapshot but must never echo it in an event. Export/import across machines requires a new local environment binding. A missing snapshot or unavailable required credential blocks the dependent dispatch with a recovery action; never fall back silently to the daemon environment. This protects automatic environment handling; a user-commanded tool that prints a secret still produces sensitive transcript content. Explicit purge removes snapshots only after no retained session, active child, or recovery record references them.

Print mode waits for its requested turn and returns an exit status. RPC is a long-lived client. Their disconnects detach persistent runs just as the TUI does; an explicit abort request or Ctrl-C cancels the current turn. Completed output remains in the session if a pipe closes early. `--ephemeral` is an explicit exception to transcript/restart persistence: it remains visible with an ephemeral badge in the picker while active, continues in daemon memory after detach, and disappears after completion. It cannot host a persistent goal and never resumes execution after a daemon crash. Minimal tool intent/outcome metadata still uses the recovery journal, without prompts or result bodies, so an unknown external effect can be reconciled rather than replayed.

Store state under `~/.local/share/strapon`, settings under `~/.strapon/settings.toml`, and logs under the state directory. Provide `STRAPON_HOME` and `STRAPON_CONFIG_HOME` overrides. Use owner-only directories/files. A versioned SQLite database in WAL mode holds append-only session/run/tool/message events and transactional indexes; blobs hold attachments and large tool results. SQLite is the authoritative journal. JSONL is an interchange format, avoiding two authoritative journals that could disagree.

Each command has a client-generated idempotency ID. Persist acknowledgement, state transition, and associated outbound events together. Clients reconnect from a durable event cursor. Bound live subscriber queues; slow clients catch up from storage or receive a resync instruction, rather than retaining unlimited RAM. Transcript paging never loads a million-token history merely to draw the screen.

Only one executor owns a session branch at a time. Multiple attached clients may observe; mutations require the current session revision and return a conflict when stale. Steering messages and mail append through the daemon. Branch/fork operations cannot move an active executor's head invisibly; they pause or create a new session.

Tool execution is journaled as `prepared -> started -> settled` with durable invocation IDs and process ownership metadata. Flush the start record before dispatch; flush the settled result before consuming it in the next model request. File replacement uses same-filesystem temporary files and atomic rename where possible. This provides crash recovery, not exactly-once shell/network effects.

After a daemon crash, completed results replay without rerunning tools. An invocation recorded as started without a result becomes `outcome_unknown`. Reconcile owned processes using PID plus start identity, outputs, and tool-specific checks. Do not automatically replay an unknown mutating operation. Preserve the goal as blocked with a concrete reconciliation action. Read-only operations may retry under a bounded policy. Partial model output remains visible as interrupted; tool execution requires a complete validated tool-call message.

Use process groups and cancellation tokens for shell/MCP children. A forced stop records uncertainty for any effect whose outcome cannot be established. Session deletion is archival by default and cannot erase an active run; actual purging is a separate operation. Database migrations have a backup and version checks; old binaries reject unsupported schemas without altering them.

## 6. Model engines, memory, and Linux

Keep four controls separate: active chats/agents, resident engine count, backend request concurrency, and context/memory admission. Many agents can make progress through one resident engine. A queued or blocked agent must not hold an inference permit. Admission accounts for compaction requests too; the single-engine case must support a parent waiting for a child without deadlock.

Use fair scheduling across root chats, with children charged to their root's share. Interactive steering/cancellation gets prompt control-plane handling; background goals cannot monopolize the request queue. Start with one in-flight inference request for the pinned Mac backend. Per-backend capability probes and measured memory determine whether higher concurrency is allowed. Measure prefix-cache retention and repeated prefill cost when alternating agents; cache-aware scheduling may improve throughput but must retain a bounded fairness policy.

The configured instance count is an upper bound. Preserve independent engine allocations with shared weights on disk. Validate resident memory plus request headroom against available memory. A backend cannot advertise a million-token window merely because the model's metadata names it. Context capacity is the minimum of the model limit, backend limit, and tested hardware profile, with a conservative fallback when measurement is unavailable. Report requested and effective limits and why they differ.

The Rust backend controller owns start/health/stop/reconfigure decisions. Retain oMLX's native idle unloading and memory guard; do not run a competing timer that races it. Adapter contracts distinguish active, queued, loading, and idle states. Queued work prevents teardown; long shell work without an inference request may allow model unloading. Runtime service identity is checked before any stop. Unknown activity fails closed for ordinary stop; `--force` is explicit.

Milestone 0 selects Linux inference. The user has supplied a shared x86_64 Linux qualification host; a read-only probe found Ubuntu 26.04.1 LTS, an RTX 4090 with 24 GiB VRAM, and about 64 GiB system RAM. SSH details stay in ignored local task configuration. Other training jobs were active during the probe. This is access evidence, not inference qualification. If available resources cannot satisfy a candidate's tested admission requirements, defer that test while independent portable/Mac work proceeds; do not mark the gate passed or rent larger hardware without authorization.

Qualification must yield to existing training jobs. Use isolated per-task runtime/model paths and ports, bounded disk/download/CPU usage, and a documented VRAM headroom requirement. Run GPU qualification only in an idle or explicitly coordinated resource window, recheck admission immediately before loading, and abort our own work if its resource contract is lost. Never stop other jobs, change GPU drivers, alter existing training environments, or register an unbounded background workload. Remove only task-owned processes and temporary resources. Current free VRAM does not by itself authorize competing with an active training job.

Compare a current llama.cpp CUDA build and a current vLLM build only if each actually supports the selected Qwen4 architecture, tool calls, reasoning, images, and both model variants. Verify primary sources and run a small real inference/tool-call fixture; a provider claiming OpenAI compatibility is insufficient. Choose one backend and a minimum driver/GPU/RAM profile. Pin release/build, model revisions, quantization, tokenizer/chat-template identity, licenses, and tested context limit. Validate Lightpanda Linux x86_64 artifact and digest separately. The 4090 host cannot be assumed to fit the Mac's roughly 62 GB 8-bit preset or its 1M-context workload. The user has authorized selecting the best validated Linux profile that fits, including lower-bit quantization and a smaller context. Preserve both Qwen variants, measure tool/agent quality as well as throughput, and leave the Mac profile unchanged. No particular Linux quantization or context size is qualified yet.

MLX weights are not assumed portable to either candidate. Establish whether an equivalent existing artifact is available or a reproducible licensed conversion is necessary. Report any model-quality/quantization difference; do not call it the same preset without qualification. If neither candidate can meet the agreed model/features, record a release blocker and present the concrete alternatives to the user. Remote-only Linux does not satisfy the agreed complete-release scope.

The Mac retains its current pinned profile while Linux work proceeds. Keep backend-specific settings out of the agent core; expose capabilities rather than names that imply unsupported behavior. Generic configured endpoints are useful for testing and user-managed inference, but do not replace managed Linux acceptance.

## 7. Agent loop and context management

Provider streams normalize into text, reasoning, tool-call fragments, usage, finish, and error events. Assemble fragmented UTF-8/SSE/JSON safely; require complete valid tool arguments before dispatch. Use typed error categories for context overflow, memory admission, transient transport, invalid request, authentication, cancellation, and uncertain response. Preserve backend diagnostics without logging credentials or signed download URLs.

For the current Qwen profile, preserve high-reasoning sampling (temperature 1, top_p 0.95, top_k 20) and off sampling (temperature 0.7, top_p 0.8); use the backend's supported reasoning parameters. Preserve `max_tokens`, no developer-role/store requirement, and the verified chat-template behavior. Do not invent a `max` reasoning setting for this model.

Build context from the active branch, prompt/tool checkpoints, branch summaries, loaded skills, retained turns, and the current goal. Exact tokenization with the backend's matching tokenizer/template is preferred. If exact counting is unavailable, use conservative estimates with a margin, then reconcile against provider usage. Never mix character counts with token limits. Count tool schemas, images, reasoning where applicable, system instructions, and output reserve.

Keep the current Mac defaults: 1,048,576 context, 65,536 reserve, 16,384 recent tail, 32,768 output. Lower-capacity profiles scale thresholds to leave enough room for an output and compaction control instructions. No configured context floor may exceed actual provider capacity.

Compaction is a transaction over a stable branch revision. Serialize history lazily into bounded chunks; retain complete tool-call/result groups. Produce a rolling summary that preserves objectives, corrections, paths, facts, completed tests, unresolved work, and goal/child references. Summaries use reasoning off, no tools, initially 4,096 output tokens, then 8,192 on truncation. Bound chunks by tokens and bytes; initial legacy byte-equivalent ceiling is 262,144 characters, with capacity-driven bisection down to a tested minimum. Implement UTF-8-safe chunking.

Reject empty, aborted, error, truncated-after-retry, or tool-calling summaries. Commit a checkpoint only after all chunks succeed and the source revision still matches. Cancellation or failure leaves the old projection and raw journal intact. Oversized newest tool output can be summarized or represented by a bounded excerpt with a blob reference; a user attachment is retained intact in storage even when the model sees a bounded projection.

On a capacity error, compact once and retry the pending inference once with a changed projection. Summary chunk retries are bounded independently. Persistent failure enters a blocked state with a recovery action and retained history; it must not repeat an identical failed request indefinitely. A backend outage or insufficient free memory cannot be solved by promising unconditional compaction success. Allow memory recovery or a smaller supported profile without losing the conversation.

Goal state and mailbox state are durable records, not facts recoverable only from a lossy summary. Never summarize away a pending tool result or message acknowledgement needed for execution.

## 8. Goals and coordinated agents

Expose `/goal <objective>`, `/goal status`, `/goal edit`, `/goal replace`, `/goal queue`, `/goal reopen`, `/goal pause`, `/goal resume`, `/goal cancel`, and equivalent `strapon goal` commands. A chat has at most one active goal. Replace/queue is explicit and preserves the earlier record. Ordinary conversation does not automatically create a goal. The user's stated objective and explicit acceptance criteria form revision 1; only the user can revise that root record. An agent may propose clarifications or derived checks, but cannot weaken criteria or edit its own goal to pass completion. A parent sets and revises a child's delegated criteria within the root objective and permissions, with changes journaled and visible to the user.

Goal states are `running`, `waiting`, `paused`, `blocked`, `complete`, and `cancelled`. `waiting` names a recoverable dependency, such as a child or model queue; it resumes on a durable event. User pause/cancel never resumes automatically. A missing permission, required user answer, uncertain tool effect, or repeated failure without progress produces `blocked` with the exact reason and possible next action. Repeated retryable failures use bounded backoff; three unchanged failures trigger blockage. The goal controller owns the state transition. Before accepting a model's blocked proposal, it checks the structured remaining-work report, dependency states, unread mail, and recorded runnable actions. It rejects the proposal if useful recorded independent work remains; an agent's assessment supplies semantic judgment, and the controller enforces the observable conditions. Repeated unchanged output is not progress.

After a turn, the goal controller persists the result and checks acceptance criteria and outstanding children. If work remains, enqueue a continuation from durable state. The controller makes no inference permit reservation while waiting. Completion records evidence against each criterion, applicable verification results, and remaining limitations. An assistant's polite closing sentence alone is not completion. The user can change criteria or reopen a completed goal.

Completion proposals name the current criteria revision, evidence per criterion, and references to required verification outcomes. The controller rejects proposals with missing/failing checks, stale criteria, unresolved required children, or uncertain tool effects. Verification refers to the relevant artifact/workspace revision; later changes invalidate affected results. For non-code tasks, evidence can be inspected artifacts or an explicit agent assessment when no executable check applies. Deterministic fake-provider gates must prove that a closing message alone continues the goal, missing/failing verification prevents completion, a valid proposal completes, three unchanged failures with no runnable independent work block, runnable independent work defeats a blocked proposal, user pause survives restart, and a turn abort pauses goal continuation until explicit resume. Also reject an agent-originated attempt to weaken the root criteria.

There is no default token, cost, iteration, or elapsed-time work budget. Tokens inform context sizing and diagnostics. Per-request output limits, tool timeouts, bounded retries, fair scheduling, and concurrency limits still apply. A user-requested deadline or stop condition can be attached explicitly. Absence of a work budget does not authorize a tight failure loop.

Each subagent has a stable ID, parent/root IDs, its own session and branch, objective, status, permission snapshot, model choice, and workspace assignment. Use the configured model by default; spawning a child does not allocate another model copy. Start with configurable maximum fan-out 4 and depth 2. Children cannot expand permissions beyond the root. Their inference and tools use the same scheduler and recovery machinery as the parent.

Provide agent tools/commands for spawn, list, send, wait, interrupt, follow-up, and result retrieval. Parent-to-child and child-to-parent messages contain an ID, sender/recipient, correlation/reply ID, kind (`update`, `question`, `answer`, `redirect`, `result`), and bounded body/attachment references. Persist before acknowledging delivery. De-duplicate by ID; record delivered and consumed positions independently, advancing the consumed cursor with the durable turn record that incorporates the message. Results, questions, answers to an awaited question, and authorized redirects wake an eligible idle/waiting recipient. Informational updates alone do not schedule a model turn unless the recipient subscribed to that condition. Child success, failure, cancellation, or loss of execution produces a durable terminal/status event that wakes a waiting parent even if no result text was generated. No message bypasses a user pause or cancellation. During inference, queue messages until a safe boundary; an explicit interrupt cancels the current request or tool group under the configured cancellation rules.

Messages appear in the parent chat's agent activity view, with expand-to-read transcripts. Keep agent-authored content distinct from user instructions. A child question may be answered by the parent; questions requiring a human block only the dependent work and surface in `strapon resume`. Do not repeatedly inject already consumed mail into model context. Limits on mailbox size lead to backpressure or blob references, never silent loss. Detect parent/child wait cycles; prompt the responsible parent with the cycle instead of leaving all agents waiting forever.

Coding children default to dedicated Git worktrees/branches from a recorded commit. If the parent's tree is dirty, create a documented task snapshot or require an explicit shared-directory choice; never silently omit the parent's uncommitted changes. For non-Git projects, use an explicit shared mode with serialized conflicting edits or a user-selected isolated copy. A task's mode is visible before dispatch.

A child's result contains commit/diff references, tests, changed paths, and unresolved issues. Add structured `git_worktree` and `git_integrate` tools in `strapon-tools`, implemented in Rust using the Git executable with typed arguments. The parent explicitly invokes integration, rechecks its own current branch, and resolves conflicts. These tools journal mutations, preserve the user's configured Git identity, and expose conflicts without resetting user changes. Git is a checked setup prerequisite for coding-agent worktrees. No child auto-merges into the parent. Preserve dirty worktrees on failure/cancel, and expose cleanup after integration. Parent cancellation propagates to descendants; a paused parent pauses new descendant work and allows an explicit choice to stop in-flight tools. Independent research children need no worktree.

## 9. Interface, settings, and tools

Primary commands: `strapon`, `strapon resume [session]`, `strapon continue`, `strapon setup`, `strapon status`, `strapon doctor`, service controls, settings controls, and goal/agent controls. Keep compatible `--resume`, `--continue`, and `--session` aliases. `strapon resume` lists running, waiting, blocked, paused, and recent completed chats with project, name, goal, last activity, child count, and model/queue status. Roots expand to selectable child rows, and search can find either. Selecting a running chat or child attaches to its existing executor; direct child guidance is journaled and surfaced to the parent. Selecting an idle chat opens it without generating a new turn.

`strapon start/stop/restart/status` controls the managed runtime: daemon plus owned local engines. Ordinary stop/restart closes admission and refuses while runs, tools, or inference remain active; a refusal restores prior admission, and paused goals are retained. `--force` first records user-paused runs, cancels task-owned work, and records unknown effects before stopping. Deliberate stop disables service-manager auto-restart; start re-enables the service but does not resume user-paused goals. `strapon engine start/stop/restart/status` addresses only the owned inference backend. A deliberate engine stop persists an auto-load inhibition flag; dependent goals enter `waiting: engine_disabled`, without accruing model-failure retries. Engine start clears the flag and wakes eligible waiters. Status shows both layers, inhibitors, and affected runs. Externally managed endpoints support inspection, not ownership-changing controls. Exercise these mappings and the admission race in milestone-1/3 service fixtures.

Preserve `/settings`, `/rename`, `/resume`, `/new`, `/tree`, `/fork`, `/clone`, `/compact`, `/thinking`, `/model`, `/session`, `/copy`, `/reload`, and `/quit`. `/pi-settings` can alias the appearance/session portion during migration. Steering applies after the current response/tool group; follow-up waits until the current task reaches its turn boundary. Show pending queues and allow retrieval/editing. Goals consume follow-up inputs without losing the overarching objective.

Global settings preserve `model`, `instances`, `idle_timeout_seconds`, `lightpanda`, `system_prompt`, and `[skills]` fields. Add schema version, backend/profile, full-access default permissions, goal behavior, subagent fan-out/depth/workspace mode, context policy, UI preferences, and MCP/extension configuration. The custom prompt continues to append to the base prompt. Settings can be changed through the TUI or CLI; direct TOML edits remain supported.

Use a settings lock plus revision compare-and-swap. Write a private temporary file, fsync, rename, and fsync its directory. Preserve comments where practical. Desired settings and applied generation are separate. Download/validate required assets before disturbing the active service. Structural changes wait for a drain barrier covering active, queued, and loading work, then switch generations. A goal queue cannot starve application forever: close admission briefly and expose the pending apply. Failed activation rolls back the prior generation or enters a truthful recoverable degraded state.

Browser disable and restrictive permission changes apply before the next relevant tool dispatch, even for old attached clients. Active tool cancellation follows the displayed apply policy. Model/prompt/skill changes take effect at a turn boundary and record a new prompt/config checkpoint, preserving reproducibility. No partial prompt update enters a running request.

Implement built-in file/search tools in Rust, removing the harness's fd/ripgrep dependency. Preserve ignore behavior, working directory, image handling, bounded output, and exact-edit failure semantics. Shell tools launch the user's configured shell with explicit cwd, process groups, timeout, and bounded captured output. Save full output in a blob when the model/UI receives a truncated view. Raw bytes remain available even for invalid UTF-8 display.

Discover skills with deterministic ordering, bounded symlink-aware traversal, and enabled-plugin filtering. Only names/descriptions/paths are initially advertised; this small index does consume context. Full bodies enter context when explicitly or model-selectively loaded. Keep instruction precedence documented: product policy, global custom prompt, applicable project instructions, user task, then loaded skill/tool content subject to that policy. Imported executable resources are disabled until trusted; imported textual instructions remain visible.

MCP supports stdio and the selected standard HTTP transport. Each session owns its Lightpanda process and browser state; a child gets a separate browser. Detaching preserves a running session's browser. Destroy it when its run becomes idle for the configured browser timeout or the session ends; resume then starts fresh, with no persistent cookies. Keep telemetry/core dumps disabled, inherited paid search credentials removed, 512 MiB V8 heap, 32 MiB response limit, and 60-second tool timeout. Global disable blocks calls immediately. Retain all 13 baseline tools: search, goto, markdown, links, tree, extract, evaluate, click, fill, press, scroll, waitForSelector, waitForState.

## 10. Setup, downloads, updates, and migration

The intended development-install command is:

```sh
cargo install --locked --git https://github.com/sam0x17/strapon strapon && strapon setup
```

This becomes an advertised working command only after the install gate passes. A future crates.io command requires separate publication authorization. Setup probes the host, chooses a supported backend profile, validates disk/memory/driver prerequisites, installs pinned external dependencies, downloads the selected model, installs the user service, and performs a health/tool smoke check. Default to the abliterated model and enabled Lightpanda. Unsupported hardware gets an exact requirement/error, not a doomed multi-hour download.

Downloads use a pinned manifest and bounded workers. Validate artifact names against path traversal, bind partials to revision/URL identity, use ranges only with matching validators, handle servers ignoring Range, and verify lengths plus available trusted hashes before activation. Cache hits and resumed bytes count once. Aggregate progress shows bytes/percent/speed/ETA; non-TTY output emits bounded periodic lines. Cancellation retains useful partials. Token-bearing URLs and headers are redacted.

Stage dependencies and configuration into versioned generations. Keep the old generation and a transaction record through health checks. Setup/update uses a cross-process lock, a service ownership check, and an activity drain. Do not overwrite a working environment in place before the replacement is validated. Keep credentials in protected credential/environment stores or explicit credential references, never in public manifests. Background model downloads cannot silently change the active model.

Migration is an explicit `strapon setup --import-qwen-pi` flow, also offered when setup detects an installation. Produce an import inventory before activation. Copy settings/session data into new storage; reference existing canonical model paths. Preserve the old symlink/virtualenv layout, because the current qwen-pi runtime may point at `qwen4-abliterated-harness` and contains absolute Python paths. Do not copy 62 GB of weights or move them without an explicit storage operation.

Pi v3 sessions are trees. Import IDs/parent IDs, active branches, cwd, names, labels, fork provenance, reasoning/model changes, usage, images, branch summaries, system/tool patches, compaction checkpoints with `firstKeptEntryId`, and branch-relative `context_edit` semantics. Distinguish context-bearing `custom_message` from metadata-only `custom`. Preserve unknown entries opaquely; if an unknown entry can affect context, mark the session read-only until its semantics are resolved instead of guessing. Empty sessions and missing cwd have explicit handling.

Import is idempotent by source identity plus content digest and format version. Incremental source changes produce new import revisions, not duplicated messages or replacement of diverged strapon history. Synthetic fixtures compare the imported active model projection with the baseline. JSONL exports preserve original imported payloads; native strapon exports carry a versioned envelope. Do not promise arbitrary round-trip execution in Pi without a tested exporter.

Only one service may manage the shared oMLX backend/port. Initial inspection can connect read-only to qwen-pi's service. Cutover validates ownership and quiescence, disables the old service, activates the new controller, and records how to restore the former registration. A failed cutover restores the old service where possible without claiming success. New strapon chats stay in strapon storage; rollback does not overwrite them or pretend they have been converted back into Pi. Keep a documented `strapon migration rollback` path until the replacement is accepted.

## 11. Delivery sequence and release gates

| Milestone | Deliverable | Gate |
| --- | --- | --- |
| 0: evidence and decisions | Baseline fixtures, Linux backend/artifact selection, compiler/dependency choices, schemas, performance baselines | Linux real tool-call/image/reasoning fixture; known hardware requirements; confirmed pins and licenses; no unresolved feasibility claim disguised as implementation |
| 1: persistent runtime | Workspace, typed events, SQLite store, IPC, daemon/service adapters, crash-safe commands, import foundation | Fake-provider lifecycle, duplicate command, disconnect/reconnect, event replay, schema migration, unknown tool outcome tests on macOS/Linux |
| 2: first useful agent | Streaming inference, seven tools, skills, print/JSON/RPC, context engine, basic Ratatui chat | Real Mac coding task; all tool fixtures under a service-managed daemon and after restart with the specified environment; cancellation; compaction recovery; ephemeral behavior; no Node/Python harness logic |
| 3: durable goals and children | Goal state machine, scheduling, structured Git tools/worktrees, two-way mail, pause/cancel/recovery, resume dashboard | All completion/blockage/pause fixtures in section 8; close every UI during parent/child work, restart daemon, reattach, preserve pending mail/results; no duplicated mutation; one-engine deadlock tests |
| 4: complete interface/settings | Session picker/tree/fork/clone/rename, queues, editor/images, settings, templates/themes, MCP/Lightpanda, extension SDK | Parity matrix fixtures and PTY workflows pass; every requested setting visible; browser isolation; native extension example |
| 5: managed installation and migration | Rust downloader/setup/update, both backend installers, services, full Pi import, safe cutover/rollback | Fresh host and existing-install rehearsals; download interruption/corruption; failed activation rollback; no duplicated weights; Linux real hardware run |
| 6: qualification | Performance profiling, full context, crash/failure matrix, package checks, documentation | All parity rows evidenced; reviewed limitations; installed replacement works on this Mac and the chosen Linux profile |

After milestone 1, tools/TUI/backend adapters can progress in parallel against frozen types and fake providers. Session schema, execution recovery, and mailbox semantics are reviewed before parallel work depends on them. Do not move user traffic to strapon during a partially implemented migration.

## 12. Verification and performance

Fast CI covers formatting, clippy with warnings denied, tests, rustdoc, minimum/stable compiler builds, client-only and supported feature combinations, and package-content checks. Run on macOS ARM64 and Linux x86_64. Fixtures use fake HTTP/SSE/MCP servers and deterministic clocks; they do not download 62 GB or require a GPU. Publication rehearsals stage path-and-version dependencies in topological order through a temporary local registry and build the packaged artifacts, without publishing anything to crates.io.

Fault tests interrupt settings/setup transitions, compaction, journal commits, tool dispatch/result recording, mailbox send/consume, and subagent integration. Include concurrent writers, two config homes resolving to one state directory, stale client revisions, unavailable backend, memory pressure, unknown tool effects, PID reuse, out-of-disk, and malformed/truncated streams. Environment tests compare shell/MCP/extension dispatch before and after service restart, ensure child inheritance and explicit refresh, and prove snapshot values stay out of automatic exports/logs/model context. The oracle checks preserved state and recovery behavior, not just exit codes.

Live qualification is separate: pinned oMLX cache regression; the previous 1,014,927-token workload; unload below 2 GiB when idle and reload; a tool/skill/browser coding task; a seeded receipt surviving compaction plus daemon restart; two-way parent/child messaging while inference is queued; worktree integration with conflicts; and the selected NVIDIA Linux profile with recorded driver/GPU/model/context. Full context is qualified per hardware profile, never inferred from a unit test.

Initial performance targets are budgets to measure, not current claims: warm UI attach under 500 ms, keystroke/render p95 under 50 ms, idle Rust daemon plus one TUI under 150 MiB RSS excluding engines and OS file cache, and no full-transcript allocation during resume/render. Benchmark long-history projection, stream parsing, search, and mailbox/IPC throughput. Record backend time separately from harness time. Regression thresholds are set from milestone-0 baselines; optimize measured hot paths without sacrificing recovery guarantees.

Store published reports with hardware, build/profile hashes, command, result, and relevant resource measurements. Use synthetic/redacted sessions in the repository. Credentials, model weights, private chats, downloaded engines, and runtime databases never enter Git or crate packages.

## 13. Review and remaining technical gates

Claude Fable at maximum effort performs a fresh two-pass cold read of this entire plan. Each pass must challenge its own objections before reporting them. Revise the plan against substantive findings, then repeat with a fresh reader context. Preserve reports and a disposition log under `docs/reviews/`. Stop when the reviewer finds no remaining implementation-plan blockers; optional preferences may remain documented. Report the actual outcome, including any unresolved finding.

All product-scope questions are answered, including the Linux host and permission to select a smaller Linux quantization/context profile. Technical choices intentionally deferred to milestone 0 are the Linux engine/artifacts and supported hardware floor, exact compiler/library versions, and calibrated performance/memory limits. They have explicit measurements and gates above. Escalate only if those gates show the agreed scope cannot be achieved or a product choice changes; do not repeatedly ask permission for routine implementation decisions.
