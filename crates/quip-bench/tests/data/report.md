<!-- quip-perf-markdown/2 -->
# Performance report 2026-12-15T18-02-11Z-mac-m5max-128g-b34ec43

| Field | Value |
| --- | --- |
| Mode | full |
| Qualified | yes |
| Command | `quip-perf run --mode full --profile-id mac-m5max-128g --out ~/workspace/quip/.local/perf` |
| Commit | `b34ec43d5e8f1a2b3c4d5e6f708192a3b4c5d6e7` (clean) |
| Cargo.lock | `6f1ed002ab5595859014ebf0951522d9b34ec43d5e8f1a2b3c4d5e6f708192a3` |
| Compiler | rustc 1.100.0 (5e1f2a3b4 2026-11-20) |
| Target | `aarch64-apple-darwin` |
| Cargo profile | release (lto thin, codegen-units 1, strip true, opt-level 3, debug false) |
| Profile hash | `sha256:0c2bd0f3e5bb40dd1ed5aa6ee2a59a2b6ba9b5b8a3e3d0c1f2e3d4c5b6a79881` |
| Quip binary | `3b7a1c0d2e4f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f9` |
| Quip features | `sha256:9a8b7c6d5e4f30211203f4e5d6c7b8a99a8b7c6d5e4f30211203f4e5d6c7b8a9` |
| Harness binary | `77aa66bb55cc44dd33ee22ff1100998877aa66bb55cc44dd33ee22ff11009988` |

## Hardware

| Field | Value |
| --- | --- |
| Profile | `mac-m5max-128g` |
| Host fingerprint | `sha256:5d41402abc4b2a76b9719d911017c592ae2ab5bb3a6c3d4e6f7081920a1b2c3d` |
| OS | macOS 27.2 |
| Kernel | Darwin 27.2.0 |
| CPU | Apple M5 Max |
| Physical cores | 18 |
| Performance cores | 6 |
| Memory | 128.0 GiB |
| Storage | APFS internal SSD |
| Power | ac |
| Thermal | nominal |
| Low Power Mode | no |
| Virtualized | no |

## Environment

| Field | Value |
| --- | --- |
| Terminal | 120x40 xterm-256color, replies dark, keys: search_toggle csi-u |
| TUI mode | fullscreen |
| Daemon | foreground-isolated |
| Backend | fake-sse, 100 tok/s, first token 200 ms, context 1,048,576 |
| Engines | omlx 3072.0 MiB |
| Other CPU | 0.1 cores |
| Memory pressure | normal |

| Fixture | Seed | Synth | Digest | Tokens | Nodes |
| --- | ---: | ---: | --- | ---: | ---: |
| `long` | 1 | 3 | `a1b2c3d4e5f6` | 1,000,000 | 2,412 |

## Results

Plan budgets: warm attach p95 under 500 ms, keystroke p95 under 50 ms, frame p95 under 50 ms, idle footprint under 150 MiB.

| Metric | Unit | n | Timeouts | p50 | p95 | p99 | Max | Budget | Status |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |
| `attach.resume_direct`<br>first_frame_ms 61.5<br>settled_ms 190.25 | ms | 30 | 0 | 141.8 | 162.0 | 163.5 | 163.5 | < 500.0 | pass |
| `keystroke.idle_full_window` | ms | 500 | 1 | 20.2 | 31.5 | 32.5 | — | < 50.0 | pass |
| `rss.idle_fresh` | MiB | 30 | 0 | 62.0 | 63.0 | 63.0 | 63.0 | < 150.0 | pass |
| `cpu.idle` | pct | 3 | 0 | 1.2 | 1.5 | 1.5 | 1.5 |  | info |
| `alloc.attach_client_peak` | bytes | 1 | 0 | 3,407,872 | 3,407,872 | 3,407,872 | 3,407,872 | ≤ 4,325,376 | pass |
| `ipc.attach_requests` | requests | 1 | 0 | 9 | 9 | 9 | 9 | ≤ 16 | pass |
| `stream.delta_to_screen` | ms | 3 | 0 | 220.0 | 260.0 | 260.0 | 260.0 |  | info |

## Microbenchmarks

| Benchmark | Samples | Median | Mean | Mean 95% CI | MAD | Throughput |
| --- | ---: | ---: | ---: | --- | ---: | ---: |
| `projection/load_context/medium` | 3 | 3.15 ms | 3.15 ms | 3.03 ms – 3.27 ms | 50.00 µs | 1269.8 MiB/s |

## Regressions

| Metric | Baseline | Value | Fail over | Status |
| --- | ---: | ---: | ---: | --- |
| `attach.resume_direct` | 160.0 | 162.0 | 10% | ok |
| `keystroke.idle_full_window` | 25.0 | 31.5 | 12.5% | warn |

## IPC

`attach`: 9 requests before `attach_done`, 1,310,720 response bytes.

| Action | Requests | Largest response | Record bytes |
| --- | ---: | ---: | ---: |
| `GetSession` | 2 | 2,048 |  |
| `ReadBranch` | 1 | 1,250,000 | 1,240,000 |

## Resources

| Window | Gated total | Daemon | Terminal | Excluded |
| --- | ---: | --- | --- | --- |
| idle, fresh | 61.0 MiB | footprint 40.0 MiB, RSS 50.0 MiB | footprint 21.0 MiB, RSS 30.0 MiB | lightpanda 100.0 MiB |

Terminal peak during attach: 38.0 MiB.
Idle CPU: daemon 1.25%, terminal 0.5%.

## Timings (ms)

| Scenario | Wall | Harness | Backend | Stream CPU | Queue | Retry | Tool | Residual |
| --- | ---: | --- | --- | ---: | --- | --- | --- | ---: |
| `turn.long-active` | 2540 | load_context 84.5, prepare_request 12 | generate 2400 | 18.25 | admission 0.5 |  | tool_execute 35 | 1.5% |

## Notes

Synthetic sample for the report format tests.
