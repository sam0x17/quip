# Implementation progress

The [approved plan](implementation-plan.md) remains the release contract. This record distinguishes implemented components from validated release gates. No milestone is declared complete yet.

## Current build

Eight Cargo packages establish the planned boundaries: types, store, models, tools, agent, runtime, TUI, and CLI. Shared metadata uses Rust 2024, MSRV 1.89, a pinned 1.100.0 development compiler, MIT licensing, and author `sam0x17`. Every package has `publish = false`. The model, tool, agent, and TUI packages currently define boundaries only.

The development daemon owns a SQLite journal through a dedicated worker. It exposes private Unix-socket IPC for session creation, rename, immutable conversation nodes, run/tool state, mailbox records, and paged audit queries. Successful command receipts make retries idempotent; separate metadata, context, and mail revisions avoid treating unrelated changes as the same operation. Recovery fences interrupted actors and preserves uncertain tool outcomes for reconciliation.

The runtime binds each canonical state directory to one config directory. Client environment snapshots live in separate private files; journal records contain only opaque references. IPC frames, stored records, query pages, and environment files have explicit size limits. Large-output blob storage is still pending, so oversized journal records are rejected rather than stored inline.

The CLI currently supports `daemon run`, `status`, `session new/list/show/rename/append/history`, `events`, `rpc`, and `path`. These commands exercise persistence and transport. They do not run inference or tools. Development checks use temporary explicit state/config paths and leave the existing qwen-pi installation untouched.

## Delivery gates

| Milestone | Evidence so far | Still required |
| --- | --- | --- |
| 0: evidence and decisions | [Pinned Pi projection fixtures](baseline-parity.md), [Linux candidate research](linux-feasibility.md), compiler/dependency choices, initial schemas | Real Linux inference/tool/image/reasoning qualification; profile and memory measurements; performance baselines |
| 1: persistent runtime | Typed protocol, SQLite command journal, actor fences, private client environment store, daemon/client, development CLI, recovery tests | Complete integration verification on both platforms; service adapters; migration/import foundation; remaining lifecycle fault tests |
| 2: first useful agent | Crate boundaries | Provider streaming, native tools, skills, context projection and compaction, agent loop, basic TUI, real Mac task |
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

These results cover the development foundation. They do not establish live inference, Linux execution, or full milestone-1 completion.

The next implementation work is to finish and verify the persistence foundation, then build context projection and model/tool execution against these APIs. The complete release also requires the managed Linux backend and all parity gates above.
