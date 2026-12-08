# Implementation progress

The [approved plan](implementation-plan.md) remains the release contract. This record distinguishes implemented components from validated release gates. No milestone is declared complete yet.

## Current build

Eight Cargo packages establish the planned boundaries: types, store, models, tools, agent, runtime, TUI, and CLI. Shared metadata uses Rust 2024, MSRV 1.89, a pinned 1.100.0 development compiler, MIT licensing, and author `sam0x17`. Every package has `publish = false`. The TUI uses only the runtime client and shared types; it owns no inference or tool execution.

The development daemon owns a SQLite journal through a dedicated worker. It exposes private Unix-socket IPC for session creation, rename, immutable conversation nodes, run/tool state, mailbox records, and paged audit queries. Successful command receipts make retries idempotent; separate metadata, context, and mail revisions avoid treating unrelated changes as the same operation. Recovery fences interrupted actors and preserves uncertain tool outcomes for reconciliation.

The runtime binds each canonical state directory to one config directory. Client environment snapshots live in separate private files; journal records contain only opaque references. IPC frames, stored records, query pages, and environment files have explicit size limits. Content-addressed blob storage preserves full binary outputs and attachments separately, verifies hashes on retrieval and deduplication, and bounds range reads. Oversized journal records are rejected rather than stored inline. Command application reports whether an acknowledgment represents newly applied work or a historical receipt; an executor must dispatch a tool only for newly applied starts.

The model library has a bounded OpenAI-compatible streaming client and the two pinned Qwen catalog entries. An explicitly configured oMLX tokenizer endpoint can count text/tool requests using the matching backend template; it rejects images rather than claiming an exact image count. Counting may load or lease the model and must share inference admission.

Native tools implement file operations, search, and supervised shell processes with explicit environments. A Rust entry point in the CLI delays shell execution until the runtime records its process identity. The context library reconstructs native branches and preserves Pi v3 sources while projecting them against the captured oracle. Compaction prepares checkpoints with stable source revisions; it cannot commit them itself. Adapters connect stored images and full tool output to provider requests and preserve structured tool evidence outside model context.

The daemon now supervises coding turns through an explicitly configured Qwen endpoint. It atomically accepts the prompt and run, dispatches only validated complete tool calls with newly applied starts, and saves tool results with their transcript nodes. Counting, summarization, and generation share inference admission. Interrupted output remains inspectable without entering executable context. Durable pause requests survive restart; an old receipt cannot cancel a newer resumed epoch. Blocking tool workers retain the journal through cleanup and settlement even if their supervising future disappears.

Bare `strapon` now opens a streaming terminal chat. `strapon resume [ID]` opens a picker or attaches directly; `strapon continue` selects the latest session in the working directory. The UI supports multiline Unicode editing, paste/history, paged transcripts, reasoning/tool toggles, `/rename`, pause/resume, and detach. Reattachment does not resume paused work. Large drafts use bounded blob uploads; command retries retain their IDs and rejected drafts remain editable. The picker uses authoritative active-run state rather than assuming run IDs establish chronology.

Print mode accepts `--print`, `--json`, and piped input. Plain output contains the final assistant text. JSONL separates ephemeral previews from durable events. Ctrl-C records a pause for the accepted execution epoch, while a closed output pipe detaches without stopping the run. Administrative session/run commands, status, events, RPC, and path commands remain available.

The `settings` commands read and update the private TOML execution profile using revision and digest checks. The daemon records the saved snapshot it applied at startup. The custom prompt is a journaled section that updates when an existing chat next executes. The current CLI supports up to 64 KiB of custom prompt text. The remaining settings work includes the full migration limit, platform model presets, and the interactive panel.

`daemon install/start/stop/restart/status/rollback` control an owned launchd or systemd user service. The registered process is tied to an immutable executable generation and a canonical state/config pair. Ordinary stop refuses admitted work. Forced stop records pause intent before cancelling workers and waits for a durable, instance-bound stop receipt. The service uses an external model endpoint. Managed inference has its own setup and lifecycle gates.

The executor discovers Codex, Claude, and enabled Claude plugin skills from explicitly configured paths or the session's captured environment. It advertises bounded metadata and exposes a journaled `load_skill` tool. Full bodies load on demand with source revalidation; previously loaded skills refresh at execution boundaries. Unused bodies remain unread. Skill bodies and large text/thinking outputs use typed blobs, and context reconstruction and compaction consume their verified full contents. Streaming previews remain bounded transient snapshots, separate from committed history.

## Delivery gates

| Milestone | Evidence so far | Still required |
| --- | --- | --- |
| 0: evidence and decisions | [Pinned Pi projection fixtures](baseline-parity.md), [Linux candidate research](linux-feasibility.md), compiler/dependency choices, initial schemas | Real Linux inference/tool/image/reasoning qualification; profile and memory measurements; performance baselines |
| 1: persistent runtime | Journal and IPC on launchd/systemd, restart receipts, reviewed Pi settings and session imports with rollback rehearsal | qwen-pi service cutover |
| 2: first useful agent | Provider streaming, native tools, context projection/compaction, skills, TUI/print clients, real Mac coding and skill turns, service-managed tool and environment smoke tests | Ephemeral sessions and remaining overflow fixtures |
| 3: goals and children | Daemon goal loops, single-slot scheduling, durable two-way mail, restart recovery, isolated Git worktrees, explicit integration, child controls and resume picker | Real-model coordination and the remaining failure matrix |
| 4: interface and settings | Terminal chat and resume, Ctrl-G, rename, tree/fork/clone with branch summaries, goal and agent controls, prompt and skill settings, per-chat Lightpanda and configured MCP | Managed model settings, steering and input queues, attachments, themes/templates, project resource trust, extensions, remaining Pi parity checks |
| 5: installation and migration | Mac Git install and setup, on-demand inference and idle unload, resumable model downloads, verified updates, reviewed Pi imports | Managed Linux setup and inference, legacy service cutover and rollback |
| 6: qualification | CI configuration for macOS ARM64 and Linux x86_64 | Full parity evidence, hardware/context tests, failure matrix, performance measurements, packaged-artifact builds |

The pinned llama.cpp candidate passed CUDA toolchain assembly and CMake configuration for the RTX 4090. The CPU-only build reached 17% before its supervisor stopped it at the host memory reserve. The shared GPU remains in use. Linux Lightpanda passed checksum verification, discovered all 13 MCP tools, and read a loopback page in x86_64 emulation.

## Verification

[Development instructions](development.md) describe the checks and feature boundaries. The CI matrix covers both supported operating systems and both compiler versions; it uses synthetic fixtures without GPU access or model downloads. Configuring a job is not evidence that it passed. Package metadata/content inspection is separate from the later local-registry packaged-build rehearsal.

Local foundation verification on December 8, 2026 passed on this Apple Silicon Mac:

- All 42 runtime/store tests on Rust 1.100.0 and 1.89.0, including command replay, concurrent revision conflicts, transactional rollback, tool recovery, mailbox consumption, and private environment isolation.
- Workspace formatting, Clippy with warnings denied, and documentation builds on Rust 1.100.0; separate runtime-client/tools-SDK builds on both compilers.
- Dependency isolation and package metadata/content inspection for all eight crates. Packaged-artifact builds remain pending.
- A real CLI smoke run with temporary state/config directories containing spaces and no `HOME`: create, append, rename, history, JSONL RPC, orderly shutdown, and restart with identical history and event cursor.

The [first hosted CI run](https://github.com/sam0x17/quip/actions/runs/48012611520) passed for foundation commit `972fe9e` on macOS ARM64 and Linux x86_64 with both compilers. This establishes portable foundation tests, not managed Linux inference or full milestone-1 completion.

The subsequent library checkpoint passed 215 unit/integration tests and one documentation example on each compiler on this Mac. One crash-test helper is skipped in the ordinary test list and explicitly launched by its parent test. Formatting, strict Clippy, rustdoc, separate client/SDK builds, dependency isolation, and package-content checks passed. All 16 captured Pi contexts match the independent oracle. The development CLI also passed process-gate and daemon restart smoke tests with no `HOME` and paths containing spaces. The gate preserves the PID and exit status, rejects malformed input before running user code, and does not expose command text in its launch arguments. These are local library checks; live inference, Linux process execution, and full migration still need qualification.

On December 8, 2026, a real turn through the existing oMLX service completed a temporary Rust coding task in 27 seconds, using the Qwen4 high-reasoning profile and configured 1M context. The submitting client disconnected after its receipt. The agent used `read`, `ls`, `edit`, and `bash`; the shell process identity was durably bound, all tool invocations settled, and the run completed. It fixed sorting/deduplication while preserving all three supplied tests, then passed `cargo test`. An independent invocation also passed. This exercised a short request, not a million-token prompt, and used the existing backend rather than a Strapon-managed service.

The executor checkpoint passed 286 unit/integration tests and one documentation example on each compiler on this Mac. The crash helper remains explicitly invoked by its parent test. Workspace formatting, strict Clippy, rustdoc, separate client/SDK builds, dependency boundaries, and package metadata/content checks passed. Tests exercise detached turns, duplicate receipts, paused restart/resume, stale cancellation, process binding and cleanup, summary cancellation/CAS conflicts, and overflow recovery under shared inference admission. The skills fixtures cover metadata-only discovery and explicit body loading.

Hosted Linux checks exposed process-cleanup failures that the Mac tests could not catch: zero process-group IDs and ordinary `/proc` churn. The revised cleanup code passed 61 native tests in a bounded Linux ARM64 container, including the reproduced churn case. After fixing an interrupted PID-publication test, [hosted CI for `17de937`](https://github.com/sam0x17/quip/actions/runs/48028581588) passed all four platform/compiler jobs. These checks do not qualify Linux inference. CPU-only backend artifacts were staged on the authorized Linux host, but compilation and GPU testing remain deferred while its available resources are insufficient.

The chat checkpoint also passed two local end-to-end checks. Through the existing oMLX service, Qwen automatically selected and loaded `fix-slop` for a prose-editing request that did not name the skill; print mode returned only the revised description in 13.34 seconds. A real PTY with a synthetic model exercised new chat, streamed output, Unicode rename, resize, detach, direct resume, and picker attach. It verified terminal restoration and exactly one model request across the initial chat and both resumes. Neither check changes the existing qwen-pi installation or establishes long-context qualification.

This checkpoint passed 386 unit/integration tests and one documentation example on each compiler locally. The crash helper is still invoked explicitly by its parent test. Formatting, strict Clippy, rustdoc, separate client/SDK/TUI builds, dependency isolation, and package metadata/content inspection passed. New regressions cover live previews across execution epochs, blob fidelity and bounds, full-body context/compaction, skill refresh and cancellation, session pagination, print interruption, and TUI draft/reconnect behavior.

[Hosted CI for the chat checkpoint, `6414b6b`](https://github.com/sam0x17/quip/actions/runs/48031972232), passed all four platform/compiler jobs, including the isolated TUI build and dependency checks.

Isolated smoke tests exercised actual launchd and systemd user services on Apple Silicon macOS and Linux x86_64 with a synthetic model endpoint. Each passed all seven native tools before and after restart, retained the captured environment, and applied a new prompt to an existing chat. Both refused normal stop during a running shell command, saved a forced pause across service restart, and made no extra model request on restart. Both test registrations were removed after verification.

The service checkpoint passed 484 unit and integration tests and one documentation example on each Rust version locally. Formatting, strict Clippy, rustdoc, and separate client, SDK, and TUI builds passed. [Hosted CI for `3f989ea`](https://github.com/sam0x17/quip/actions/runs/48102963382) passed all four platform/compiler jobs.

The read-only `strapon migration inventory` command found four Pi v3 chats, two settings files, and one candidate model directory in the existing qwen-pi installation. There were no conflicting or rejected chat sources. Five tests cover alias coalescing, divergent revisions, source mutation, redaction, resource limits, and CLI operation without destination state. They passed on both Rust versions.

The workspace moved to `sam0x17/quip`. The `quip-cli` package builds the `quip` executable. New services use Quip labels and data directories. Quip also recognizes the preview's service binding so its existing journal can be read during a cutover.

The renamed build passed 535 local tests on Rust 1.100 and strict Clippy. The launchd cutover rehearsal verified history, blobs, settings, and the captured tool environment, and exercised rollback after a failed copy. The Mac preview now runs Quip from the new directories with both of its saved chats. A PTY check verified that Ctrl-C clears the draft, a quick second press detaches, and the daemon completes the turn after detach.

The terminal uses Pi's fullscreen transcript, editor area, footer, and resume picker layout, with a Q logo. The next checkpoint added terminal palette detection, regular mode, and a settings panel for the system prompt and skill discovery. A PTY run saved edits and verified the settings revision, unedited values, and a TOML comment. The Pi replay still shows differences in styling and some interactions.

This checkpoint passed 583 local unit and integration tests, strict Clippy, documentation tests, and a Rust 1.89 check. The local updater installed the CLI and daemon from the same verified binary and preserved both chats. The goal transition library validates completion evidence and handles retries and stalled work. The artifact downloader verifies SHA-256, resumes eligible partials, and reports aggregate progress. The daemon scheduler and setup do not yet call these libraries.

The standalone model download command pins both Mac variants to immutable snapshots and verifies each file. A terminal fixture exercised cancellation, conditional range resume, and digest verification. The Apple Silicon oMLX adapter staged the 1M-context profile and passed authenticated startup and idle shutdown against the pinned oMLX build with a synthetic model. Full setup, daemon integration, and real-model qualification remain open.

The existing abliterated Mac snapshot passed SHA-256 checks for all 28 files, totaling 62,059,353,720 bytes. The verifier read the source directly, so setup can reuse the verified weights in place.

The combined runtime checkpoint passed 631 local tests before the read-only model verification test was added, plus strict Clippy, documentation tests, and a Rust 1.89 check. The offline Pi importer verifies the reviewed source digest, retains the original JSONL, and records later revisions as new branches. An isolated launchd rehearsal retained the native journal across an old-to-new upgrade and a binary rollback. The first successful import advanced the test journal to schema 2 and retained a verified schema 1 backup. Durable goal storage adds schema 3 on successful goal creation. The goal scheduler is still in development.

Lightpanda runs through the daemon with a private browser per chat. Tests against the pinned binary exercised all 13 tools, public search, browser state isolation, and idle cleanup. An isolated daemon test preserved browser results through detach and restart, and rejected a call after `/settings` disabled Lightpanda. The Mac preview has the checksum-verified binary and its setting applied. The browser checkpoint passed 638 local tests and strict Clippy.

The daemon now runs goal continuations and accepts goal controls through `quip goal`. An isolated restart preserved a paused goal and a queued successor. A shell fixture confirmed that a passing check can complete a goal and a failing check cannot. The combined goal and browser build passed 643 tests, strict Clippy, and a Rust 1.89 workspace check.

Real terminal fixtures exercised the `/goal` controls, cross-project resume by goal objective, and double Ctrl-C detach with a goal running. Ctrl-G successfully handed stdin to a foreground editor in fullscreen and regular mode. Failed edits preserved the draft, and successful multiline Unicode edits returned to the composer.

The managed Mac setup passed an isolated launchd rehearsal for first install, identical rerun, saved model locations, failed activation rollback, and reuse of the existing qwen-pi model. The combined setup, browser, and goal build passed 674 tests, strict Clippy, and the Rust 1.89 workspace check.

The real abliterated model loaded on the first Quip request in 20.74 seconds. With a 60-second idle timeout, the physical footprint fell from 58.5 GiB to about 600 MiB after 61.81 seconds. A detached goal caused the same backend process to reload the model, execute a shell verification, and complete. Stopping the Quip daemon stopped its owned backend.

The managed endpoint tokenized 1,014,861 input tokens against its 1,048,576-token window. On this run its prefill guard estimated a peak of 85.87 GB against a dynamic limit of 85.21 GB and rejected the request before generation. Full-context qualification remains open.

On an Apple M5 Max, a disposable Quip daemon used the local Qwen4 endpoint on oMLX 0.8.5 with `--context-tokens 16384 --output-tokens 2048`. The model read a random receipt code from a file, then the fixture deleted the file. Appending 12,000 repetitions of `x|` took the next request to 13,445 input tokens and triggered automatic compaction at the 12,288-token threshold. Three summary requests reduced the input to 1,558 tokens. After restarting the daemon and resuming the chat, the model returned the exact code from the summary with zero tool calls. The journal still held the original settled read receipt and the same checkpoint. The release binary's SHA-256 was `f46cf2eead2cc506e2acf857925000ff6e593c3e5df5c849f2dbef6c8a8bf7ce`.

The Mac setup now includes a redacted qwen-pi settings review and import. Global MCP definitions support stdio and Streamable HTTP, with per-chat connections and CLI controls. `quip doctor` checks the service, settings, backend, and tools without loading the model.

The combined build passed 696 tests and one documentation example on each of Rust 1.89 and 1.100. Five opt-in tests were skipped. Real terminal fixtures covered tree navigation, forks, clones, and the purple Q on light and dark backgrounds. A launchd rehearsal reproduced a failed backend that retained its PID after its socket disappeared. After the rollback fix, setup restored the previous executable, settings and chat automatically. The rehearsal also verified that interrupted setup could resume, both model location overrides worked, and the legacy weights were reused in place.

A fresh Mac test home installed `quip-cli` from the public Git repository and ran `quip setup` with the real pinned legacy weights. All nine doctor checks passed. The second setup kept the same daemon PID and the original weight files retained their names, sizes, modification times, and file identities. The isolated service was removed after the run.

The coordinated-agent, branch-summary, and reviewed chat import build passed 747 tests and one documentation example on each of Rust 1.89 and 1.100, with five opt-in tests skipped. Real terminal fixtures with a scripted provider exercised parent/child questions and replies, cross-project resume, child guidance, isolated Git integration, and custom branch summaries. The receipt checks covered daemon restart, interrupted summary generation, and lost replies. The first child registration advances the journal to schema 4.

Full interface parity, real-model coordination, qwen-pi service cutover, managed Linux inference, and hardware-specific context qualification remain open.
