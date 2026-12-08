# Implementation progress

The [approved plan](implementation-plan.md) remains the release contract. This record distinguishes implemented components from validated release gates. No milestone is declared complete yet.

## Current build

Eight Cargo packages establish the planned boundaries: types, store, models, tools, agent, runtime, TUI, and CLI. Shared metadata uses Rust 2024, MSRV 1.89, a pinned 1.100.0 development compiler, MIT licensing, and author `sam0x17`. Every package has `publish = false`. The TUI package still defines its boundary only.

The development daemon owns a SQLite journal through a dedicated worker. It exposes private Unix-socket IPC for session creation, rename, immutable conversation nodes, run/tool state, mailbox records, and paged audit queries. Successful command receipts make retries idempotent; separate metadata, context, and mail revisions avoid treating unrelated changes as the same operation. Recovery fences interrupted actors and preserves uncertain tool outcomes for reconciliation.

The runtime binds each canonical state directory to one config directory. Client environment snapshots live in separate private files; journal records contain only opaque references. IPC frames, stored records, query pages, and environment files have explicit size limits. Content-addressed blob storage preserves full binary outputs and attachments separately, verifies hashes on retrieval and deduplication, and bounds range reads. Oversized journal records are rejected rather than stored inline. Command application reports whether an acknowledgment represents newly applied work or a historical receipt; an executor must dispatch a tool only for newly applied starts.

The model library has a bounded OpenAI-compatible streaming client and the two pinned Qwen catalog entries. An explicitly configured oMLX tokenizer endpoint can count text/tool requests using the matching backend template; it rejects images rather than claiming an exact image count. Counting may load or lease the model and must share inference admission.

Native tools implement file operations, search, and supervised shell processes with explicit environments. A Rust entry point in the CLI delays shell execution until the runtime records its process identity. The context library reconstructs native branches and preserves Pi v3 sources while projecting them against the captured oracle. Compaction prepares checkpoints with stable source revisions; it cannot commit them itself. Adapters connect stored images and full tool output to provider requests and preserve structured tool evidence outside model context.

The CLI currently supports `daemon run`, `status`, `session new/list/show/rename/append/history`, `events`, `rpc`, and `path`. These commands exercise persistence and transport. They do not run inference or tools. Development checks use temporary explicit state/config paths and leave the existing qwen-pi installation untouched.

## Delivery gates

| Milestone | Evidence so far | Still required |
| --- | --- | --- |
| 0: evidence and decisions | [Pinned Pi projection fixtures](baseline-parity.md), [Linux candidate research](linux-feasibility.md), compiler/dependency choices, initial schemas | Real Linux inference/tool/image/reasoning qualification; profile and memory measurements; performance baselines |
| 1: persistent runtime | Typed protocol, SQLite command journal, blobs, actor fences, private client environment store, daemon/client, development CLI, portable recovery tests, Pi import parser | Service adapters; transactional import/conversion; remaining lifecycle fault tests |
| 2: first useful agent | Provider streaming, native tools, context projection/compaction, provider and artifact adapters | Daemon-owned turn executor, skills, basic TUI, live tool/model/environment qualification, overflow recovery integration |
| 3: goals and children | Durable run/tool/mail records | Goal executor and scheduler, acceptance checks and stall handling, two-way agent tools, worktrees/integration, resume dashboard |
| 4: interface and settings | Parity inventory and fixtures | Interactive settings, session tree/fork/clone, editor/queues, themes/templates, MCP/Lightpanda, extensions |
| 5: installation and migration | Pinned artifact candidate metadata | Rust downloader/setup/update, service installation, backend management, Pi importer, cutover/rollback rehearsals |
| 6: qualification | CI configuration for macOS ARM64 and Linux x86_64 | Full parity evidence, hardware/context tests, failure matrix, performance measurements, packaged-artifact builds |

Linux research currently favors a pinned llama.cpp candidate, but its Qwen4 rendering and tool behavior require real tests before selection. Artifact metadata has been checked; model weights have not been downloaded for this qualification. The available GPU was busy during the read-only probe, so no inference or service changes were attempted.

## Verification

[Development instructions](development.md) describe the checks and feature boundaries. The CI matrix covers both supported operating systems and both compiler versions; it uses synthetic fixtures without GPU access or model downloads. Configuring a job is not evidence that it passed. Package metadata/content inspection is separate from the later local-registry packaged-build rehearsal.

Local foundation verification on December 8, 2026 passed on this Apple Silicon Mac:

- All 42 runtime/store tests on Rust 1.100.0 and 1.89.0, including command replay, concurrent revision conflicts, transactional rollback, tool recovery, mailbox consumption, and private environment isolation.
- Workspace formatting, Clippy with warnings denied, and documentation builds on Rust 1.100.0; separate runtime-client/tools-SDK builds on both compilers.
- Dependency isolation and package metadata/content inspection for all eight crates. Packaged-artifact builds remain pending.
- A real CLI smoke run with temporary state/config directories containing spaces and no `HOME`: create, append, rename, history, JSONL RPC, orderly shutdown, and restart with identical history and event cursor.

The [first hosted CI run](https://github.com/sam0x17/strapon/actions/runs/48012611520) passed for foundation commit `972fe9e` on macOS ARM64 and Linux x86_64 with both compilers. This establishes portable foundation tests, not managed Linux inference or full milestone-1 completion.

The subsequent library checkpoint passed 215 unit/integration tests and one documentation example on each compiler on this Mac. One crash-test helper is skipped in the ordinary test list and explicitly launched by its parent test. Formatting, strict Clippy, rustdoc, separate client/SDK builds, dependency isolation, and package-content checks passed. All 16 captured Pi contexts match the independent oracle. The development CLI also passed process-gate and daemon restart smoke tests with no `HOME` and paths containing spaces. The gate preserves the PID and exit status, rejects malformed input before running user code, and does not expose command text in its launch arguments. These are local library checks; live inference, Linux process execution, and full migration still need qualification.

The next implementation work connects these libraries to a daemon-owned turn executor, then exposes a useful chat client. Service management, durable import, and the remaining parity gates stay in scope. The complete release also requires the managed Linux backend.
