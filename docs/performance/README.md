# Performance

This directory holds Quip's performance budgets, how they are measured and
judged, the published reports and the accepted baselines. The harness is the
workspace package `crates/quip-bench`; its `quip-perf` binary renders,
compares, checks and publishes reports. Raw runs stay in `.local/perf/`, which
Git ignores.

The [Linux run on December 15](reports/2026-12-15-linux-x86_64-13th-gen-i9-13900kf-123g-63e4057.md) established
the first qualified baseline. It covers the terminal, daemon, allocation
checks, traces and microbenchmarks with a simulated model. All 67 checks
with absolute budgets passed. Opening the picker over 4,096 chats took
326 ms at p95. Idle memory after activity was 69.5 MiB at the median.
The [index](#reports-index) also includes the earlier Mac measurements.
Battery power, background activity and memory pressure prevented the
first full Mac run from qualifying. Keep those measurements provisional
until a quiet run on AC power and a separate live engine trial. See
[Performance fixes](../development.md#performance-fixes).

The `quip-perf` harness has
the `smoke` and `run` commands, which run the terminal scenarios (B1-B3),
the `live` command, which times turns against a real engine, the
`report`, `baseline` and `fixtures` commands and the internal `__daemon`,
`__alloc-probe` and `__pty-exec`. The harness has the fake backend, the
recording proxy, process metrics, the qualification sampling, the
microbenchmarks and the allocation gates B4 and B4a, which every test run
checks, and a traced pass that measures B2f, B4i, the idle-frame gate and
a turn's timing breakdown. CI's `perf-smoke` job runs
`quip-perf smoke` on macOS and Linux.
See [Calibration](#calibration) for the evidence needed to change a constant.

## Budgets

Gated latency and memory numbers come from a release build of `quip-cli`
built on its own, so the measured binary is the shipped artifact. Each report
records that binary's hash and its feature digest.

| ID | Metric | Budget | Definition |
| --- | --- | --- | --- |
| B1 | `attach.resume_direct` p95 | < 500 ms | Daemon running and idle; the fixture was attached once before (page cache and dynamic loader warm). t0 = the harness spawns `quip resume <ID>` (fullscreen, 120x40 PTY). t1 = arrival of the PTY chunk after which the emulated screen shows the target session's tail marker and the editor's top border. 3 warm-ups, then 30 samples. Tracing off |
| B1a | `attach.resume_regular` p95 | < 500 ms | The same with `--tui-mode=regular` |
| B1-xl | `attach.resume_direct_xl` p95 | < 500 ms | B1 on `xl` (10M tokens). The timer stops when the tail marker and editor border appear. Footer totals can finish later. |
| B1b | `attach.continue` p95 | < 500 ms | `quip continue` in the fixture's project directory on a 20-session host. The predicate is the target's own marker, so attaching any other chat, or a new one, times out and fails |
| B1b-deep | `attach.continue_deep` p95 | < 500 ms | The same on `host-heavy`, where 4,000 newer sessions in other directories precede the target |
| B1c | `attach.picker_open` p95 | < 500 ms | `quip resume` with no chat: t1 = arrival of the chunk after which the picker shows its title and its first row, selected, is a fixture chat (the newest in the picker's order) |
| B1d | `attach.picker_select` p95 | < 500 ms | In the open picker, type the target's name until its row is selected, then press Enter: t0 = Enter written, t1 = tail marker visible |
| B1e | `attach.in_tui_switch` p95 | < 500 ms | `/resume <ID>` Enter inside an attached TUI, until the new tail marker is visible |
| B2 | `keystroke.<scenario>` p95 | < 50 ms | t0 = just before the key is written to the PTY; t1 = arrival of the chunk after which the editor row shows the expected draft. Closed loop with 20-80 ms of random think time, so the draw tick's phase is sampled uniformly. 500 samples per scenario. Timeouts count as +inf. Tracing off |
| B2f | `frame.build` p95 | < 50 ms in full mode; informational in smoke; the parity target of 16 ms is reported | Event receipt to the return of the frame's draw, for every frame cause: `key`, `mouse`, `paste`, `resize`, `update`, `tick`, `palette`, `logo`. From the traced pass, per scenario and per cause |
| B2s | `stream.delta_to_screen` p95 | informational | Fake-backend delta written, until its glyph is visible. Not gated until the TUI stops polling for output |
| B3 | `rss.idle_fresh` | < 150 MiB | Sum over the daemon and TUI processes only; engines, Lightpanda, MCP servers and extension children are excluded and reported. macOS physical footprint; Linux `Pss` from `/proc/<pid>/smaps_rollup`. RSS and the anonymous/file split are also reported. Attached to `long` (logo out of view), sampled at 1 Hz for 30 s after 2 s with no frames. Gated on the median, maximum reported |
| B3a | `rss.idle_after_activity` | < 150 MiB | The same after 3 fake-backend turns with tool calls, picker open and close, `/tree` open and close and `/session`, then 5 s idle. Catches retention and allocator fragmentation |
| B3c | `cpu.idle` | regression against the baseline (full); informational (smoke) | Daemon and TUI CPU over the B3 window. Not zero by design: the worker polls about 12 requests per second at idle |
| B4 | `alloc.attach_client_peak` | L ≤ S + 1 MiB | Peak live bytes of the client process in the attach window, with the daemon out of process. `S` and `L` share a byte-identical 320-node tail, so a difference can only come from history-length work. CI: `tail` against `small`; full: `medium` against `long` against `xl` |
| B4i | `ipc.attach_independence` | deterministic | For every action seen during attach and the following 2 s idle, the largest response in `L` ≤ that in `S` + 1 KiB. Requests sent before the attach is done ≤ 16, and their responses ≤ 2.5 MiB. Journal record bytes the daemon read per attach-path action: `L` ≤ `S` + 64 KiB (`GetSessionStats` reported separately) |
| B4t | `alloc.attach_client_total` | informational (CI); `L/S` ≤ 1.10 (full) | Total bytes allocated by the client in the attach window |
| B4a | `alloc.render_scaling` | L ≤ S + 1 MiB | Client peak in the window of a frame after an append, after a resize, and over 2,000 preview updates |

"Idle" means no frames. Every idle scenario attaches a fixture whose window
is full and scrolled to the end, so the logo is out of view, and the traced
pass checks that the window drew no frames. A scenario where the logo is
visible (a new or short chat) may only see frames whose cause is `logo`.
The untraced `rss.*` cases do not count frames: they report the terminal's
output during the window as `output_chunks` and `output_bytes`, and any
output fails the case's check. Every fullscreen frame writes at least its
synchronized-output brackets and the cursor's state, 41 bytes for a frame
that changes nothing (25 before the brackets), and every regular-mode update
that writes is bracketed too.

"Nominal tokens" are UTF-8 content bytes divided by four. Live runs report
the daemon's own count of each turn's context, the engine's tokenizer count
with `--upstream-tokenizer`, beside the nominal tokens.

Total allocation is not a CI gate. The requirement is "no full-transcript
allocation", which is about live memory: bounded streaming work such as
session statistics allocates in proportion to history without holding it.
Peak live bytes is the literal requirement and is stable across runs; totals
pick up poll traffic that lands in the window and are noisier.

## Methodology

**Builds.** A gated run measures `quip` from
`cargo build --release --locked -p quip-cli`, so the binary carries none of
the harness's features, and builds the harness into its own target directory
(`--target-dir target/perf`). The report's `build` section records the commit
and whether the checkout was dirty, the SHA-256 of `Cargo.lock`, `rustc -vV`,
the target, the Cargo profile's settings (resolved through `inherits`),
`RUSTFLAGS`, a hash over the profile settings, flags, target and
compiler, the SHA-256 of the measured binary, a digest of
`cargo tree -p quip-cli -e features` (checkout paths removed) and the
harness's own hash. A `profiling` profile with symbols may be used for
flamegraphs; its results are never gated or published as budget evidence.

**Fixtures.** Every scenario runs against a synthetic history from
`quip-bench`'s generator, chosen by profile and seed, never a real chat. A run
copies the cached fixture's state into its own directory, so the fixture is
never opened by a daemon. The report lists each fixture's profile, seed,
generator version, digest, nominal tokens and node count. See
[Synthetic performance fixtures](../development.md#synthetic-performance-fixtures).

**Isolation.** Runs use their own state, configuration and home directories.
The harness refuses the live and legacy installations, managed installations,
bindings it did not create and sockets a live daemon answers on. Model
engines and other Quip processes are recorded (command and footprint) and
never stopped.

**Backend.** Smoke and full runs answer the daemon from an in-process fake
backend: chat completions streamed one token per event after a scripted time
to first token (200 ms by default) at a scripted rate (100 tokens per second
by default, or as fast as the socket takes them), and tokenizer counts of a
quarter of the content bytes. Live runs put a loopback recording proxy
between the isolated daemon and the engine. It forwards bytes unchanged,
apart from the upstream's `Host` and closing each connection after one
exchange, and records only sizes, timestamps and llama.cpp's `timings`, never
a body or a header. Either way a request's backend time runs from its
arrival to the last byte of its reply, on the harness's monotonic clock; the
rest of a turn belongs to the harness.

**Resources.** Memory budgets count the physical footprint on macOS
(`proc_pid_rusage`, `RUSAGE_INFO_V4`) and the proportional set size on Linux
(`/proc/<pid>/smaps_rollup`), with the resident size and the anonymous and
file parts beside it. Peaks are `ri_lifetime_max_phys_footprint` and
`VmHWM`. CPU is user plus system time over wall time, per process. The
daemon's descendants (engines, the browser, MCP servers, shells) are listed
as excluded, by command name, and not counted.

**Samples.** Each scenario's samples are summarized as follows. Samples that
never completed (timeouts) count as +inf.

| Statistic | Definition |
| --- | --- |
| `n`, `timeouts` | Samples taken, and how many never completed |
| `p50` | The median: the middle sample, or the mean of the two middle samples |
| `p95`, `p99` | Nearest rank: the sample at rank ⌈p × n / 100⌉ in ascending order |
| `max`, `mean` | Over all samples; infinite when one timed out |
| `stddev` | Sample standard deviation (divisor n − 1); absent for one sample |
| `ci95` | mean ± t(0.975, n − 1) × stddev / √n, with Student's t (a table to 30 degrees of freedom, the Cornish-Fisher expansion above); absent below two samples or after a timeout |
| `mad` | Median absolute deviation from the median, unscaled. Criterion reports it scaled by 1.4826, so ingestion divides that back out |

The statistic a budget and a baseline judge depends on the metric: p95 for
latencies and frame times, the median for footprints, idle CPU and criterion
results, and the maximum for allocation peaks and deterministic counts.
Reported values are rounded to six decimal places (whole numbers from 10^9
up), so a report's JSON reads back identically.

**Allocations.** B4, B4a and B4t count the client's own heap. `quip-perf
__alloc-probe <SCENARIO>` installs `cap`'s counting allocator (0.1.2, with
`stats`) as its global allocator and runs one scenario with `quip-tui`'s
headless client, the real client state, drawing and network worker over
ratatui's `TestBackend`, at 120x40 on a current-thread runtime. The daemon is
`quip-perf __daemon` in another process, so it is never counted. A window
reads the bytes allocated now, the most ever allocated at once and the total
ever allocated at both of its ends. Its peak is the process's peak at its end
when the window raised it. The allocator cannot reset its peak, so a window
that stays below the peak its setup reached is reported as `masked`, and the
probe fails rather than pass. Its total is the difference of the totals (a
reallocation counts its whole new size). SQLite's page cache uses its own
allocator and is not counted.

| Scenario | Window |
| --- | --- |
| `attach` | From just before the client's worker binds the chat until the first frame that shows the tail marker |
| `render_append` | After the attach settles, a 12 KiB answer is committed through the daemon; until the frame that shows it |
| `render_resize` | After the attach settles, the frame after the terminal narrows to 80 columns |
| `render_preview` | After the attach settles, 2,000 previews of a streamed answer (16 KiB tails of reasoning, then text), each built as it arrives, as a decoded response is, and drawn |
| `tree_open` | After the attach settles, `/tree` until its first page is drawn |
| `picker_open` | `quip resume` with no chat, until the picker lists the chats |
| `export_html` | `render_session_file` (`quip --export`) on the chat's JSONL export, exported before the probe starts (peak only) |
| `load_context` | The executor's context load over the daemon's journal worker in the probe's process, on a copy no daemon serves (peak only, judged against the baseline: its work grows with the active context by design) |

`tests/alloc_scaling.rs` runs `attach`, `render_append` and `render_resize`
on `tail` and `small`, which end with the same tail, and fails when `small`
peaks more than 1 MiB above `tail` (B4, B4a) or when a window is masked. The
peak alone is too coarse at this scale: `small` has only 32 more nodes and
about 0.4 MB more of records than `tail`, so a client that read the whole
branch would still peak within the allowance. The test therefore also counts
the history nodes the client's worker delivered in each window, and their
size as JSON, and fails when `small`'s client received more nodes than
`tail`'s, or more than 1 KiB more of them. Both tails are longer than the
100-node page the client reads, so a client that reads only what it shows
receives the same nodes from both: 100, 74,122 bytes, on an attach. B4i, in
the traced pass, checks the same independence through response sizes and
the daemon's record bytes. The test prints each window's peak, total and
retained bytes and the nodes received, and runs the other scenarios once on
`tail` to check that each raises the peak it measures.
Full mode, with the scenario runner, adds `medium`, `long` and `xl`, the
other scenarios and the B4t ratio.

**Terminal scenarios.** `quip-perf smoke` and `run` start the real `quip`
against the real daemon, both from the measured binary. The daemon serves a
copy of the fixture and talks to the fake backend; it runs in its own process
group with a private home and configuration and an environment of only
`PATH`, `SHELL` and `HOME`. Each case runs `quip` on a new 120x40
pseudo-terminal (`TERM=xterm-256color`, `COLORTERM=truecolor`, a UTF-8
locale) that answers cursor-position, device-attribute, kitty-keyboard and
color queries as a dark terminal does (`--terminal-replies`). A reader thread
stamps each output chunk with its arrival time, and a parser thread feeds a
`vt100` screen and evaluates the case's predicates. A predicate's time is the
arrival of the first chunk after which it holds:

- tail marker: the target's tail marker above the editor's top border (the
  last two full-width rules);
- draft: the editor line under the cursor reads the expected text, with the
  cursor (an inverse cell) right after it;
- picker: the picker's title and its selected first row;
- progress: the progress row.

A predicate that takes more than 10 s is a timeout. Setup that is not
measured, such as loading a 4,000-session picker before typing into it, may
take 60 s. Keystroke loops type printable keys and Backspace with 20-80 ms of
think time (bursts: 20 keys 33 ms apart), resynchronizing with Ctrl-U after a
timeout and stopping after five. The picker and transcript-search loops type
a matching query and erase it again. Streaming loops start a fake-backend turn
that lasts as long as the keys need: text, or text with a `bash` call about
every 2 s. After each case the harness detaches (Ctrl-D, or Esc in the
picker) and requires a successful exit with line editing and echo as it found
them; a streaming turn must then complete without the client. Each case
reports these checks as `check.<case>`, the number of predicates that timed
out, terminals not restored, bad exits, unfinished turns and backend
problems.

**Mail wake.** `mail.wake_claim` measures from agent mail's acceptance to
the claim of the run it starts for its recipient (design 4.9), and is
reported beside agent-comms §1.4's bound for an idle or finished recipient
of user mail, 200 ms, without being gated. It needs no terminal: on its own
copy of the fixture it creates a root chat in the fixture's project
directory, with the target chat's captured environment, and spawns a
coordinated child of it with the research workspace over the socket, as
`/agents` does. The fake backend answers every model request with a short
final message, so the child's first turn completes and the child finishes.
Once no run has been active for 500 ms, each cycle asks the child a question
as the parent (`AgentCommand` with `Send`). Routine updates leave a finished
child idle. Earlier reports measured updates. t0 is the daemon's reply, which
it sends after committing the mail and which must report the `wake`
decision; t1 is the first reply to `GetActiveRun` that shows the child's new
run, polled about every millisecond on a connection opened before the send.
User mail is exempt from the spacing between mail-started turns and nothing
else runs, so the time is the claim with an empty queue. The cycle then
waits for the run to complete and for every run to end. `send_ms` beside the
result is the `AgentCommand` round trip. A claim that takes more than 10 s
is a timeout; a decision other than `wake`, an answer run that does not
complete and backend problems count in `check.mail.wake_claim`.

**Tracing.** Gated passes run with tracing off. Frame causes, IPC and the
timing breakdown come from a separate traced pass. A `quip` process that
starts with `QUIP_PERF_TRACE` naming an absolute directory writes
`<role>-<pid>-<8 hex>.jsonl` there (`quip_runtime::perf_trace`), one JSON
record per line, each with the host's monotonic clock in microseconds
(`t_us`), so the harness can place several processes' records on one
timeline. It is the clock Rust's `Instant` reads (`CLOCK_UPTIME_RAW` on
macOS, `CLOCK_MONOTONIC` on Linux), and the daemon places every span from
one reading of both, so spans keep the order and nesting of the instants
they were measured with. The records are:

- `start` (role `daemon` or `tui`, pid) first, and `end` with the number of
  records dropped last;
- the daemon's requests (`ipc`: the action, decode, handle and encode times,
  response bytes, the stored record bytes the request's journal jobs read
  and how many jobs it waited for) and journal jobs (`journal`: queue wait,
  run time and record bytes, tagged with the request's action, or
  `executor` for work no request waits for);
- the client's requests (`ipc`: round trip, request and response bytes);
- the terminal client's frames (`frame`: cause, the time from the receipt
  of the event that made it due, before the client handled it, to the start
  of the frame, build and draw times, the transcript's rows and row cache
  rebuilds, and whether the logo is visible), and the `attach_done` mark
  when an attach has delivered its history;
- the daemon executor's spans (`span`: the kind's name, the run's number,
  the span's number in its run and its parent's, the duration, whether its
  work did not succeed (it returned an error, was cancelled or was dropped),
  and a count and size where the kind has one).
  Each execution is a run under a `run` span, and each branch summary or
  requested compaction one under a `branch_summary` or `compaction` span.
  Inside a run: `load_context` (projected messages), `admission` (engine
  route, inference gate, admission permit and dispatch check),
  `context_costs`, `prepare_request` (with the request's estimate from its
  route's estimator), `count_tokens` (the tokenizer's count of a request, or
  a Claude endpoint's count of one that has no usage anchor, or the
  tokenizer's count of the system prompt and tool schemas alone for a
  compaction's plan, where their estimate leaves no room for a summary or
  where it is above 32,768 tokens, which the daemon then keeps; a requested
  compaction makes the same count, when none is kept, under its `compaction`
  root),
  `generate` (from the request to the end of its stream, with the times to
  its opening and first event, its events and their text, reasoning and
  argument bytes) and three sums inside it, each beginning with the request:
  `request_send` (the executor's own time in the polls that serialize and
  write the request), `stream_cpu` (its own time in the polls of the open
  stream: reading, decoding and assembling) and `preview` (updating and
  publishing the turn's preview from the events), `retry_wait`, `compaction`,
  `commit` (one journal write), `tool_dispatch` (a tool's preparation,
  dispatch check and start, without a wait for settings that cannot be read),
  `tool_execute` and `tool_settle`.

The action is the request's tag, so a new request needs no trace change.
Records carry sizes, times, counts and those fixed names, never content,
paths, environment values, session names or IDs. The variable stays out of
environment snapshots, so it never reaches tools, servers or extensions.

The traced pass runs after the scenarios, on `tail` and `small` in smoke and
on `medium`, `long` and `xl` in full mode, each with a traced daemon and
terminal on a new copy. It attaches with `quip resume`, waits for 2 s of
quiet, samples an idle window (5 s, full 10 s), types keys into the editor
(20, full 100), and on `tail` (full: `long`) types as many again while a turn
streams text and tool calls. In full mode one more traced daemon and terminal
run on `long-active`, 900K active tokens with no checkpoint (design Q12):
they attach, start the same turn and detach, and add no frames or attach
figures. From the traces it reports:

- B2f, `frame.build` over every frame of the pass and `frame.build.<cause>`
  per cause, with the share of frames over the 16 ms parity target and the
  median build and draw times. A fullscreen frame includes image commands
  and the flush that closes the synchronized update. A failed write produces
  no completed frame. Timing ends when the terminal accepts the output.
  Physical display latency is outside this measurement.
- B4i, `ipc.attach_requests` and `ipc.attach_response_bytes` before
  `attach_done`, and for each later fixture against the first: how much the
  largest response of each action grew during the attach and 2 s after
  (`ipc.attach_independence`), and how much the stored record bytes the
  daemon read for one request of each action sent before `attach_done`
  grew (`ipc.record_independence`, without `get_session_stats`, which reads
  the whole session by design). The report's IPC section lists every action
  of each fixture's window. The terminal opts into compact `read_branch`
  replies. For two or more consecutive nodes on the same branch, the
  oldest entry holds the session ID, branch ID and parent outside the
  page. Each newer entry points to the next older entry by position.
  Page limits still apply to the full nodes before encoding. Pages that
  cross forks, requests without the opt-in and older daemons use full
  nodes. The IPC microbenchmarks retain the original full-node format;
- `check.trace.idle_frames`, every frame in the idle window: the fixtures'
  windows are saturated, so the logo is out of view and its frames count
  too;
- `check.trace`, traces missing or incomplete (no `end` record, dropped
  records or lines that do not parse), traces that hold a path separator, a
  fixture's content marker or the chat's ID, steps that failed, and record
  bytes that do not measure the attach's reads: none for `bind_session` or
  `read_branch`, records under half of `read_branch`'s page, or a journal
  job tagged `executor` that was queued and ran while the daemon handled a
  request of the attach window;
- the timing turn's breakdown (design 4.10), the report's
  `turn.<fixture>` timing row: `turn.tail` in smoke, from its streaming
  turn, and `turn.long-active` in full mode. The spans directly inside each
  `run` span follow one another and divide its wall time: backend is
  `generate` less its `request_send` and `preview`, `count_tokens` and the
  part of a `compaction` the fake backend spent serving its summary
  request; harness is `load_context`, `context_costs`, `prepare_request`,
  `request_send`, `preview`, `commit`, `tool_dispatch` (the tool's
  preparation, dispatch check and start), `tool_settle` and the rest of a
  compaction; queue is `admission`, retry `retry_wait` and tool
  `tool_execute`. `stream_cpu` lies within `generate` and is shown beside
  the categories, not added; the report's notes say what backend time still
  holds. The residual is the wall time no span covers, including any wait
  for settings that cannot be read, before a model request or a tool's
  start; a span that overlaps the one before it or reaches outside its run
  counts only where it lies inside the run and after the one before.
  The daemon runs no model retries yet, so the turn has no retry time;
  `quip-agent`'s tests cover `retry_wait`;
- `timing.residual_pct`, the largest run's residual share of its wall time
  (budget under 5%), and `timing.generate_agreement`, how far each
  `generate` span, from the end of its `request_send` (the request written),
  is from the request the fake backend received during it (arrival to last
  byte), as a share of max(5 ms, 2% of the backend's time)
  (budget under 1). Both validate the breakdown, so they gate a qualified
  full run, are `info` in smoke and are never compared with a baseline;
- `check.trace.timing`, what the turn's trace lacks or cannot divide: a span
  kind that every tool round with token counting records, a request the
  fake backend served for a `generate` span, or a span directly inside a run
  that overlaps the one before it or lies more than 50 µs outside its run,
  as a tool's spans do when the tool outlives a dropped run.

Journal work the supervisor does while it answers a request it serves
(`get_chat_models`, `list_extension_commands`, turn control) counts as that
request's. Work it does on its own, such as a turn's, counts as
`executor`.

**Qualification.** A run is qualified only when its host meets every
precondition below. An unqualified run is still reported, with its reasons,
but its timing, footprint, CPU and microbenchmark results are `unqualified`,
it is never compared with a baseline, and it cannot become one without
`--force`.

- AC power.
- On macOS, Low Power Mode off and `pmset -g therm` nominal. Both
  warning levels must be clear. The report must show either no recorded
  CPU power status or a speed limit of 100. Lower speed or scheduler
  limits disqualify the run. An incomplete power or thermal reading
  leaves the run unqualified.
- At least 4 GiB of free disk where the run writes.
- Memory pressure normal: macOS `kern.memorystatus_vm_pressure_level` 1;
  Linux PSI `memory some avg10` below 1.
- On Linux, PSI `cpu some avg10` below 10.
- During each gated scenario, CPU used outside the measured processes averages
  at most 0.5 cores and memory pressure stays normal. An idle loaded engine
  does not disqualify a run; a busy one does, through this rule. A sampler
  checks it: host CPU from `/proc/stat` on Linux and from `iostat` on macOS,
  less the CPU time of the measured processes, the harness and their
  descendants over the same span (on macOS, whole `iostat` rows).
- Linux runs on a shared host pin the harness, daemon and TUI to two cores that
  are idle at the start (`taskset`), run at `nice 10` and record the cpuset.
  The CPU rule then counts only those cores. Live runs there need a
  coordinated window.

A fact the harness cannot read (power source, thermal state, pressure) counts
as a missed precondition, not a pass.

## Modes

| Mode | Builds | Gates |
| --- | --- | --- |
| `smoke` | Debug, in CI on macOS ARM64 and Linux x86_64 | Deterministic results only: the scenarios' checks (predicates reached, terminal restored, clean exits, turns completed, no output in an idle window), allocation, and from the traced pass B4i, zero idle frames, complete traces and every span kind of the turn's timing. Latency, footprint, CPU, B2f and the timing validation are recorded as `info` |
| `full` | Release, on a qualified local host | Every budget, and the comparison with the profile's baseline |
| `live` | Release, against a real local engine through a recording proxy | Reported only; it records engine versions and the effective context ceiling |

## Commands

```sh
cargo build --release --locked -p quip-bench --target-dir target/perf
target/perf/release/quip-perf help
```

`quip-perf smoke --quip-bin <PATH>` runs CI's smoke plan against a `quip`
built with `cargo build -p quip-cli --locked`:

| Fixture | Cases |
| --- | --- |
| `tail` | `rss.idle_fresh` (5 s), `attach.resume_direct` (5), `attach.resume_regular` (2), `keystroke.idle_full_window` (50), `keystroke.streaming_text` (20), `mail.wake_claim` (3), `stream.delta_to_screen` (20) |
| `host@20`, daemon without `HOME` | `attach.continue` (3) |
| `host@200` | `attach.picker_open` (3) |

`quip-perf run --mode full --quip-bin <PATH>` runs every scenario:

| Fixture | Cases |
| --- | --- |
| `long` | `rss.idle_fresh` (30 s); `attach.resume_direct`, `attach.resume_regular` (30 each); `keystroke.idle_full_window`, `keystroke.idle_burst` (500 each); `keystroke.large_draft` (200, after a 1 MiB paste); `keystroke.transcript_search` (100); `keystroke.regular_mode_idle_full_window` (300); `narrow.attach.resume_direct` (30) and `narrow.keystroke.idle_full_window` (100) at 40x12, informational; `keystroke.streaming_text`, `keystroke.streaming_tools`, `keystroke.regular_mode_streaming_tools` (300 each); `rss.idle_after_activity` (30 s); `mail.wake_claim` (30), `stream.delta_to_screen` (100), `load.resume_direct` (30) |
| `host@20` | `attach.continue`, `attach.in_tui_switch` (30 each) |
| `host-heavy` | `attach.continue_deep`, `attach.picker_open`, `attach.picker_select` (30 each); `keystroke.picker_search` (100) |
| `xl` | `attach.resume_direct_xl` (30) |

Two additional cases report latency without a time budget. Errors, missing
observations and timeouts still count against their `check.*` results.

- `--only stream` measures a separate turn. Every seventh delta carries a
  distinct glyph. The harness pairs each write with the first terminal
  chunk that makes the glyph visible, even when several appear together.
  The report includes `stream.glyphs_before_end`, the number visible before
  the fake backend finished. The raw samples give both timestamps.
- `--only load` in full mode runs the direct attach with three warm-ups and
  30 timed samples. Sixteen connections refresh the chat every 250 ms.
  Each requests session activity, branch, active run and mail summary.
  A separate connection reads the session at the same cadence. After
  priming all connections, the harness records every metadata read during
  both warm-ups and timed cycles. `load.get_session_activity` pools the
  sixteen clients and `load.get_session` measures the separate probe.
  Both report per-request p95. Late ticks are skipped.

Full mode then runs the allocation pass: every `__alloc-probe` scenario
once on `medium`, `long` and `xl`, and `export_html` on `long`, each against
a `__daemon` of its own on a fresh copy of the fixture. `medium` is `S` and
the others `L`: `alloc.attach_client_peak.<fixture>` (B4) and
`alloc.render_scaling.<append|resize|preview>.<fixture>` (B4a) on `long` and
`xl` have a budget of `medium`'s peak plus 1 MiB, and
`alloc.attach_client_total_ratio.<fixture>` (B4t) one of 1.10.
`alloc.attach_client_total.<fixture>` and the peaks of `tree_open`,
`picker_open`, `export_html` and `load_context`
(`alloc.<scenario>_peak.<fixture>`) are compared only with the baseline.
`check.alloc` counts probes that failed or were masked, and a longer
history whose client received more history nodes than `medium`'s, or more
than 1 KiB more of them. CI gates `tail` against `small` in
`tests/alloc_scaling.rs` instead, so smoke runs no allocation pass.

Both then run the traced pass (see Tracing under Methodology): smoke on
`tail` and `small`, full mode on `medium`, `long` and `xl`.

Full-mode attach and mail cases start with three untimed warm-ups; the
narrow case and smoke's attach and mail cases start with one. Cases run in
the order listed. A case that runs turns (the streaming keystroke cases,
`rss.idle_after_activity`, `mail.wake_claim` and `stream.delta_to_screen`) is the last on its copy of
the fixture: the next case gets a new copy and daemon. Each `rss.*` case also reports `cpu.idle`. Every run also reports
`pty.exec_calibration`, informational: the time from spawning
`quip-perf __pty-exec /usr/bin/true` on a pseudo-terminal to its exit (5
spawns after one untimed). Every attach's t0 includes the trampoline's
session setup and exec, which this shows; nothing subtracts it (expected at
most 2 ms). Both commands write
`<OUT>/<report id>/` (default `.local/perf/` in the checkout) with
`report.json`, `report.md`, `samples/<case>.jsonl`, the screen of every
failed sample (all of them with `--keep-screens`), a redacted tail of each
daemon's log under `logs/`, the allocation pass's probes in
`samples/alloc.jsonl`, and the traced pass's files under
`trace/<fixture>/` with its frames, attach figures and turn timing in
`samples/trace.jsonl`. They print the summary and every failure. A run reserves
its own directory before writing samples. Smoke, full and live runs
started within the same second can share an ID. If the directory
already exists, retry after a second or provide a different `--out`.
Existing reports and samples stay intact. With
`--check` they exit 1 when a gated result fails. `--only <ID>[,<ID>...]`
runs only those cases, or every case under an ID prefix, the allocation
pass only when the list names `alloc`, and the traced pass only when it
names `trace`. `run --samples <N>` takes at most N
samples and one warm-up per case, and N keys in the traced pass. Either
option makes a full run unqualified.

Both commands refuse a `quip` binary that changes during the run. They record
its size, time and inode before hashing it at the start, and before each
fixture copy and each case they hash it again if any of those changed. A
different hash, or one at the end that differs, stops the run before the next
scenario, fails `check.quip_binary`, disqualifies the run and notes both
hashes and how many cases did not run. The report is still written, and the
command exits 1 with or without `--check`.

`quip-perf report <RUN>` reads `<RUN>/report.json`, sets each result's status
from the mode and qualification, compares the run with its profile's baseline,
redacts it and writes `report.json` and `report.md` back. It prints a summary
and every failure and exits 0; the measuring commands are the gate.

- `--ingest-criterion <DIR>` replaces the run's `micro.*` results with
  criterion's output under `<DIR>` (each benchmark's `new/estimates.json`,
  `benchmark.json` and `sample.json`). A benchmark `group/name` becomes
  `micro.group/name`, in nanoseconds per iteration, with the benchmark's
  declared throughput.
- `--baselines <DIR>` names the baselines directory (default
  `docs/performance/baselines` in the checkout).
- `--keep-verdicts` keeps the recorded statuses and regressions instead of
  settling and comparing again. `quip-perf report --keep-verdicts <SIDECAR>`
  rewrites a published report and its page as this build writes them, without
  judging a past run by today's baseline.
- `--publish <RUN> <DESTINATION>` also writes
  `<DESTINATION>/<YYYY-MM-DD>-<profile-id>-<git short>.md` and its `.json`
  sidecar and regenerates the index at the end of this file. Live runs add
  `-live` before both extensions so you can publish full and live results
  from one build on the same day. Replacing a report with the same name
  requires `--replace`.
- `--check <PATH>...` checks published reports and baselines, and this file's
  index when given `docs/performance`, and exits 1 on any problem. A
  publication must be named after its sidecar, at most 256 KiB (a full run
  with every result compared is about 80 KB), hold the values `quip-perf`
  writes (numbers at report precision), be already redacted, and its Markdown
  must be the sidecar's rendering.

**Compatibility.** Sidecars and baselines are checked by their values, not
their formatting. A field that a sidecar leaves out reads as its default, so
reports published before a field was added stay valid, and a field this build
does not know, written by a newer `quip-perf`, is ignored. A page names the
version of the renderer that wrote it on its first line (an HTML comment), and
`--check` compares only pages of its own version with their sidecars. The
limit: an older `quip-perf` refuses a sidecar holding a value it does not know
(a new status, say), and rewriting a report with `--keep-verdicts` drops the
fields the rewriting build does not know. Rewrite published reports only with
a `quip-perf` at least as new as the one that published them.

`quip-perf live --quip-bin <PATH> --upstream <URL>` times turns against an
engine that already listens on this machine, an OpenAI-compatible
chat-completions URL on a loopback host (`--upstream-tokenizer` adds its
tokenizer, `--model` names its model, and `--auth-env` or `--auth-file`
gives the daemon its credential). Pass `--upstream-tokenizer` whenever the
engine has a tokenizer the daemon can count with: without one the daemon
compares its byte estimate, 9 tokens for every 8 bytes, with the compaction
trigger, so the fixture is sized to that estimate and the report holds no
real token counts.

1. It starts the recording proxy in front of the engine and an isolated
   daemon of the measured `quip` against the proxy, on a copy of `tail`,
   and reads the chat's effective context ceiling and its reason from
   `GetChatModels`. The ceiling is the daemon's: `--context-tokens`, or its
   default, which the isolated state holds no capacity receipt to change.
2. It counts `tail`'s context as the daemon does. It starts a turn while
   the proxy answers every completion request with `503` and never forwards
   it, so the daemon counts its first request, with the tokenizer or its
   estimate, and nothing reaches the engine's model. The daemon records the
   count on its `count_tokens` span (the estimate on `prepare_request`);
   the harness stops the daemon and reads it from the trace. Over the
   context's nominal tokens (the chat, the system prompt and tool schemas
   as the admission check estimates them, and the prompt) the count gives
   the daemon's density.
3. It builds `active@N` at 90% of the ceiling, kept 2% below that ceiling's
   compaction trigger with the system prompt and tool schemas counted,
   less 1% for the generator, and rounded down to a thousand, so the
   fixture passes the admission check at the ceiling. At the daemon's
   density the count must also stay a reserve below the trigger: each
   measured turn's `--output-tokens` and 64 tokens for each prompt. It
   counts the built fixture's context the same way, and a count that leaves
   less than the reserve sizes the fixture again, smaller, at its own
   density, up to three sizes. A ceiling that holds less than the smallest
   `active@N` (32,000 tokens, as Linux's default 32,768 does, whose trigger
   is 24,576), or a density that leaves less, runs the turns in a new chat
   with no history instead, and the notes say why. A tokenizer the daemon
   cannot count with stops the run here.
4. It starts a traced daemon on a copy of that fixture, reads the engine's
   version from its read-only status endpoints (llama.cpp's `/props`,
   oMLX's `/api/status`, sent the `--auth-env` or `--auth-file` credential
   if there is one), and runs one warm-up turn and `--turns` measured turns
   (5) of one short prompt that asks for no tools, each until it ends,
   blocks or pauses (`--turn-timeout`, 30 minutes). The daemon's output
   limit is `--output-tokens` (4,096).
5. It stops the daemon and divides each turn as the traced pass does, with
   the proxy's timestamps in place of the fake backend's.

A measured turn whose time to first delta exceeds 5 times the median of the
measured turns is a cold load (the engine can unload an idle model): it is
left out of the results and counted in the live section. The results are
`live.warmup_turn`, and over the warm turns `live.turn`, `live.harness`
(the harness spans' share of each turn), `live.time_to_first_delta`,
`live.request` (each completion request's arrival at the proxy to the end of
its reply) and, from llama.cpp's `timings`, `live.prompt_tokens_per_s` and
`live.decode_tokens_per_s`; `live.input_tokens`, the daemon's count of each
turn's context; the timing row `turn.active-<N>` and its residual and
request agreement; `check.live` (turns that did not complete, exchanges
that failed or got an error status, a run count that differs from the
turns', any compaction, a turn the daemon did not count, and a turn whose
count fell below the turn's before it) and `check.trace`. A compaction or a
falling count means the turns did not run on the fixture's context.
`samples/live.jsonl` holds each turn's `input_tokens` and `input_source`
(`tokenizer` or `estimate`). The live section records the engine versions,
the ceiling and its reason, the cold samples, and the count before the
warm-up: its source, the nominal and counted tokens and their ratio. The
credential is read as the daemon reads `--auth-file`, a private regular file
of this user, and is redacted from everything the run keeps; the traces are
checked for it. Nothing is gated or compared with a baseline; `--check`
exits 1 when a check counted a problem. The engine is never started,
stopped or reconfigured. On Linux the command needs `--allow-shared-host`
(the qualification host is shared, so run it in a coordinated window),
lowers its own priority, and that of the daemons it starts, to niceness 10,
and keeps `N` within a quarter of the available memory at 1 KiB per token.
`--fake-engine` puts the harness's fake backend behind the proxy in place of
an engine, which is how the tests run the mode without a model.

`quip-perf baseline --accept <REPORT>` writes `<baselines>/<profile-id>.json`
from a qualified full run (`--force` accepts an unqualified one, leaves out
results with no finite value, or replaces a baseline measured on another
host).

`quip-perf fixtures [PROFILE]...` builds or verifies cached fixtures (default
`tiny`, `tail` and `small`) and prints each key, its size and its directory.
`--fixture-cache <DIR>`, `--seed <N>` and `--rebuild` change where, what and
whether.

A full local run, with the microbenchmarks and publication:

```sh
cargo build --release --locked -p quip-cli
cargo build --release --locked -p quip-bench --target-dir target/perf
target/perf/release/quip-perf run --mode full --quip-bin target/release/quip \
  --profile-id mac-m5max-128g --out .local/perf
cargo bench --locked -p quip-bench --bench micro --target-dir target/perf
target/perf/release/quip-perf report --ingest-criterion target/perf/criterion \
  --publish .local/perf/<run> docs/performance/reports
```

## Microbenchmarks

`cargo bench -p quip-bench --bench micro` runs the criterion target
`crates/quip-bench/src/benches/micro.rs`, whose groups live in
`quip_bench::micro`. Each case times its own operations (criterion's
`iter_custom`), so fixtures, state copies, connections and the daemon are set
up outside every timing. Under `cargo test` the target runs each case once on
the `tail` fixture and small inputs, in a few seconds, with fixtures in a
temporary cache; under `cargo bench` it uses the fixtures below from the
default cache. Case IDs are the same at both scales.

| Group | Cases | Fixture (full scale) |
| --- | --- | --- |
| `projection` | `load_context/{medium,long-active}` through the daemon's journal worker (`quip_runtime::bench::journal`); `load_context_repeat/10_steps`; `project_native/long-active` from memory; `context_costs/images_12` with cold image sizes; `request_body/long-active` (`quip_models::bench`); `read_branch_walk/long`, every page to the root | `medium`, `long-active`, `long` |
| `stream` | `sse_decode/{text,reasoning,tool_args_1mib}/{1,64,1024,16384}` (64 KiB of text or reasoning, one delta per token; 1 MiB of tool arguments in 64-byte fragments; fed in chunks of that many bytes); `assemble/tool_fragments`; `provider_e2e` (8 KiB of text from the fake backend at its maximum rate, through `OpenAiProvider::stream`) | none |
| `mail` | `store_send/1kib` (`Command::SendMail`); `store_read_consume` (1,000 messages, pages of 100); `daemon_send_rtt` (`SendMail` over the socket) | `long` |
| `ipc` | `rtt/{display_profile,get_session}/{1,4,16}` clients at once; `read_branch_page_2mib` (historical ID for the newest 100 nodes of `long`, about 74 KB), `read_branch_near_page_limit` (16 nodes within 16 KiB of 2 MiB), `poll_load/{1,4,16}_tuis` (one 250 ms tick of each idle TUI, as `quip-tui`'s `Worker::refresh` sends it: the chat, its branch, its active run and its mail summary); `poll_load/{1,4,16}_tuis_working` (the same tick while a turn runs, which adds the queued input and the turn preview); `attach_sequence` and `attach_sequence_compact` (new connection and one history page), `frame_limit` (one 8 MiB frame over a socket pair), `transfer_chunk_1mib` (`SessionTransfer` reads of a staged export) | `long` |
| `store` | `session_card/{small,long}`, `picker_card/small` (one idle saved chat with goal and mail checks); `session_stats/long`; `read_session_tree/long_deep_page` (the last page); `append_node` (one user message committed) | `small`, `long` |
| `search` | `transcript_index/{build,search}/{80,120,200}` (Ctrl+Shift+F over a saturated window's rendered transcript at that width: a new index and its first match, then a changed query against the built index); `picker_filter/4096` (the picker's query over 4,096 chats); `tree_filter/20k` (a `/tree` query key over 20,000 entries); `native_grep/synthetic_repo_20k_files` (the model's `grep` tool over 20,000 files of about 2 KiB) | `tail` |
| `tui` | `frame/idle_key` (a key typed or deleted in an idle chat, and its frame); `frame/append_commit` (the worker's history window after a commit, and its frame); `frame/preview_stream` (a streamed preview and its frame); `frame/resize` (between 120 and 100 columns); `attach_replace/100_nodes` (another chat's 100 nodes replace the window); `editor/type_at_end_1mib` (a key at the end of a 1 MiB draft); `inline_document/compare` (regular mode's document built and compared with the previous one) | `tail` |

The `ipc` and `mail` daemons are `quip_runtime::serve` in the benchmark
process, on a copy of the fixture's state in a short `/tmp` root, with no model
endpoint. Each run opens its own connections, since the daemon closes one
that is idle for a minute and serves at most 64. With no model endpoint the
daemon refuses `GetChatModels`, lists no extension commands without asking an
executor and holds no turn preview, so those round trips cost less than on a
daemon that runs turns, and the working poll's run and preview come back
empty. Both poll cases use the saved chat's `GetSessionActivity` metadata
request and carry its usage cursor into the next round. The separate
`get_session` latency benchmark still measures a plain metadata read.
Neither poll includes the goal, agent and chat model cards that a TUI
refreshes every 2 s, and a test checks each case's requests against the
TUI's. `poll_load_daemon_cpu/{1,4,16}_tuis` sends the idle rounds to
`quip-perf __daemon` in a process of its own and reports that process's CPU
time in place of wall time, so its "time" per iteration is daemon CPU per
round.

The two attach cases bind a chat, fetch the branch, the newest 100 nodes,
the active run, chat models, resources and queued input, and list extension
commands on a second connection. They exclude trust checks, tool summaries
and background totals. The historical `attach_sequence` keeps the original
newest-first response. `attach_sequence_compact` requests a compact page
and puts either response format in chronological order, as the TUI does.

`frame_limit` times encoding, writing, reading and decoding one JSON string
across a Unix socket pair. Each transfer fills the 8 MiB frame limit,
including both quotes and the newline. The harness prepares the string
and sockets before timing. The separate `read_branch_near_page_limit`
case measures a real daemon request near the 2 MiB history page limit.

On Linux, a short sample can start and finish between CPU clock ticks.
Quip uses Criterion's flat sampling for these three CPU cases so every
sample covers the same number of rounds. The December 15 Linux build
predates that change. Its first run produced 61 of 63 measurements.
Criterion rejected zero-duration samples at one and four terminals.
We repeated all three CPU cases with the same binaries and CPU affinity,
using `--sample-size 512 --measurement-time 20`. Each sample covered
77, 22 or 6 rounds at one, four or sixteen terminals respectively.
The report uses those three results and the other 60 original cases.

The `search` and `tui` groups drive `quip-tui`'s headless client (its `bench`
feature) at 120x40 with no terminal and no daemon. Their history is the
newest page an attach reads, 100 nodes of the shared tail, with the display
facts the daemon gives for its tool calls, so it is the same for every
profile; the picker entries, tree entries, draft and repository are
generated. The transcript search cases instead index a saturated window: the
same chat with a page of 100 generated prompts and answers of 17 KiB each, so
every node's preview is cut at the client's 16 KiB and the rendered rows
reach its cap of 4,096 at all three widths. The page is about 1.7 MB, under
the daemon's 2 MiB page limit. The client shows one page at a time, an
older one after `/older` or the newest, which it follows within the same
bounds as new nodes arrive, so one page is the most it ever holds; the
transcript's own limits of 200 nodes and 2 MiB are not reached. At test scale the picker has 256 chats, the tree 1,000 entries,
the draft 64 KiB and the repository 500 files.

The `load` scenario measures request latency while idle clients poll.
Open measurements include polling during a streaming turn, the executor's
`preview_append_tail` and `check_record` counter overhead. The `AgentCommand` send of a coordinated agent wakes its
recipient into a model turn, so it is measured with the turn it starts, in
the `mail.wake_claim` scenario (see Mail wake under Methodology), which
reports its round trip as `send_ms`.

Fixtures that turn scenarios run on (`tail`, `small`, `long`, `long-active`,
`active@N`) pass an admission check when they are built: the daemon's
journal worker loads the target branch, its costs are charged with the
conservative Qwen image profile and the request is prepared, and the nominal
context plus fixed costs must stay 2% or more below the compaction trigger of
the window the scenario passes: 1,048,576 tokens for the fixed profiles, and
for `active@N` the live chat's ceiling, which the caller names
(`FixtureCache::fixture_at`, or `quip-perf fixtures --context-tokens`). The
window is part of the fixture's key, and the fixture's manifest records the
result.

## Hardware profiles

A hardware profile ID names a class of machine, never a host:
`mac-<chip>-<GiB>g` (`mac-m5max-128g`) or
`linux-<arch>-<cpu class>-<GiB>g` (`linux-x86_64-ryzen-9-7950x-64g`). It is
lowercase ASCII letters, digits, `-` and `_`, at most 64 characters. Each
report also records a host fingerprint, the SHA-256 that Quip's capacity code
computes over the platform, memory, processor, macOS major version and GPU
wired limit on a Mac, and the memory, processor, GPU models and NVIDIA driver
on Linux, with no host or user names. The capacity code's Linux fingerprint
also covers each GPU's UUID, which belongs to one GPU, so a published report
that kept it would name the machine it ran on. The harness leaves the UUIDs
out and takes the GPUs in model order, so the fingerprint names a class of
hardware, as the profile ID does. On a Mac, or on Linux without an NVIDIA
GPU, it is the capacity code's fingerprint, whose first 8 hexadecimal digits
`quip probe --plan` shows. A baseline applies to a report only when both the
profile ID and the fingerprint match, so an OS upgrade, a new driver or a
changed wired limit needs a new baseline. Reports from before the capacity
code's second fact set (`quip-capacity-host-v2`), such as the published
2026-12-11 Mac run, record the earlier digest, which no newer report matches.

The hardware section records the OS and kernel, CPU, physical and performance
cores, memory, the storage holding the run (its file system, SSD or
rotational, and on macOS internal or external), power source, thermal state,
Low Power Mode, virtualization, GPU and driver, the Linux CPU governor and the
cpuset.

## Reports

A raw run lives in `.local/perf/<UTC timestamp>-<profile-id>-<git short>/`
with `report.json`, `report.md`, its samples and traces. A published report is
`reports/<YYYY-MM-DD>-<profile-id>-<git short>.md` plus a `.json` sidecar with
summary statistics only. Live publications end in `-live.md` and `-live.json`.

The JSON format is `quip-perf-report/1`. Its sections are: `mode`,
`qualified` and `unqualified_reasons`; the `command`; `build`; `hardware`;
`environment` (terminal size and replies, TUI mode, how the daemon ran, the
backend, fixtures and neighbouring processes); `budgets`; `results`, one per
metric with its samples' summary, budget, status and breakdown; `ipc`;
`resources` (idle footprints, the attach peak and idle CPU per process);
`timings` (per scenario: the turn's wall time, harness, backend, queue,
retry and tool time per span kind, the stream's own CPU time and the
residual); `live`; `regressions`; and `notes`. A number that is not finite,
such as a statistic with a timed-out sample, is written as `null` and shown
as `—`. The Markdown page shows the same sections as tables
in a fixed order.

**Redaction.** Before a report is written, its free text is redacted: the
command, the unqualified reasons and notes, the Rust flags, the command names
of neighbouring and excluded processes, the live section's engine versions,
reasons and capacity plan, and the keys of its maps. Field names, the mode and
statuses, report, metric, profile and scenario IDs, units, hashes and
fingerprints are never touched, so a host or user named `build` or `max`
cannot change what a report says. The hardware descriptions (OS, kernel, CPU,
storage and GPU) are the system's model strings, which name no host or user,
so they lose paths and addresses but keep their words (`Apple M5 Max`). Free
text is redacted in this order:

1. URLs to a host other than loopback, or with user information, lose their
   authority (`https://<remote>/v1`), and every URL's query and fragment
   become `<redacted>` (`http://127.0.0.1:8000/v1?<redacted>`).
2. The home directory becomes `~`.
3. Any other `/Users/<name>` or `/home/<name>` becomes `/Users/<user>` or
   `/home/<user>`.
4. IP addresses other than loopback, unspecified and `0.0.0.0/8` become
   `<ip>`, and MAC addresses `<mac>`, unless a letter or digit touches them
   (`Store::execute`, `v1.2.3.4`).
5. The host's names (`uname -n`, and on macOS the computer, local host and
   host names) become `<host>`, and the user's names `<user>`, as whole words
   in any case. Names that identify no one, such as `localhost` and `root`,
   are kept.

Reports never hold environment values. `report --check` refuses a publication
that redaction would still change.

## Threshold policy

Each result's class comes from the first segment of its ID:

| Class | IDs | Budget | Gated in smoke | Needs a qualified run |
| --- | --- | --- | --- | --- |
| Budget | `attach.*`, `keystroke.*`, `frame.*`, `rss.*` | strictly below (`<`) | no | yes |
| Idle CPU | `cpu.*` | none; baseline only | no | yes |
| Microbenchmark | `micro.*` | none; baseline only | no | yes |
| Allocation | `alloc.*` | at most (`≤`) | yes | no |
| Deterministic | `ipc.*`, `check.*` | at most (`≤`) | yes | no |
| Validation | `timing.*` | strictly below (`<`); no baseline | no | yes |
| Informational | anything else, such as `stream.*` | none | no | no |

A result's status is `pass` or `fail` against its budget, `info` when it has
no budget or is not gated in this mode (a live run gates nothing), and
`unqualified` for a timing, footprint or CPU result of an unqualified run. A timed-out sample makes the
gated statistic infinite, so it fails.

A run is compared with a baseline only when it is a qualified full run and its
profile ID and host fingerprint match the baseline's. A metric is compared
only when the baseline has it with the same unit and statistic. "Over the
baseline by more than x" ignores differences within one part in 10^9, so a
value exactly 10% over is not more than 10% over.

| Class | Fail | Warn |
| --- | --- | --- |
| Budget (B1-B3, B2f) | over its budget, or more than max(10%, 3 × MAD) over the baseline | more than 5% over |
| Microbenchmark | more than max(10%, criterion's noise threshold of 1%) over | more than 5% over |
| Allocation (B4, B4a, B4t) | over its budget, or more than 5% over | more than 2% over |
| Deterministic (B4i, checks) | over its budget, or any increase | none |
| Idle CPU (B3c) | more than max(25%, 3 × MAD) over | more than 10% over |

MAD is the baseline run's. A baseline file records the tolerances it was
accepted with, and comparisons use those. A value with no finite result fails.

Baselines change only through `quip-perf baseline --accept`, which rewrites
`baselines/<profile-id>.json` for a reviewed commit. The file
(`quip-perf-baseline/1`) holds the profile ID, the host fingerprint, the
accepted report's ID and commit, the tolerances, and for every gated result
other than a validation its unit, statistic, value and MAD. Criterion's own saved baselines under
`target/` are a local convenience and never a comparison source.

## Calibration

Each constant below changes only with a report that shows its bounding
metric before and after. "Chosen by" names the qualified report that chose
its current value. No report has chosen one yet: every value is the
design's, and the column is empty. "Provisional evidence" names the
[unqualified 2026-12-11 Mac run](reports/2026-12-11-mac-m5max-128g-63e3211.md),
which measured the bounding metrics at the current values; it chooses
nothing.

| Constant | Location | Bounding metrics | Chosen by | Provisional evidence |
| --- | --- | --- | --- | --- |
| `MAX_NODES` 200, `MAX_WINDOW_BYTES` 2 MiB, `MAX_ROWS` 4096, `MAX_NODE_BYTES` 16 KiB | `crates/quip-tui/src/transcript.rs` | B2 `streaming_tools`, B2f `update`, B3 TUI share, B4 |  | [2026-12-11](reports/2026-12-11-mac-m5max-128g-63e3211.md): `streaming_tools` p95 32.6 ms, `update` p95 35.1 ms, TUI 7.5 MiB of 14.4 MiB, attach peak 1.82 MB on `medium`, `long` and `xl` alike |
| `ReadBranch` and `ReadBranchAfter` page limit 100, `MAX_PAGE_BYTES` 2 MiB (the client's page keeps both) | `crates/quip-tui/src/network/window.rs`; `crates/quip-types/src/protocol.rs` (`quip-store` re-exports it) | B1, B4i bytes, `tui/frame/append_commit` |  | [2026-12-11](reports/2026-12-11-mac-m5max-128g-63e3211.md): attach p95 62.0 ms; 9 requests and 76,852 response bytes before `attach_done`. [2026-12-12 after PF13](reports/2026-12-12-mac-m5max-128g-6472f0c.md): a refresh after a commit received 441 bytes in 100 µs, `append_commit` median 480 µs ([before](reports/2026-12-12-mac-m5max-128g-d0e6ce1.md): the whole page, 74,225 bytes in 481 µs; 790 µs) |
| Footer totals: at most 2 statistics readings per attach or branch switch, 30 s for one | `crates/quip-tui/src/network/totals.rs` | B1, B1-xl, B4i requests |  | [2026-12-12 after PF15](reports/2026-12-12-mac-m5max-128g-9fd3fb7.md): B1-xl p50 89.9 ms and p95 96.2 ms ([before](reports/2026-12-12-mac-m5max-128g-fd54208.md): 32.6 and 34.9 ms); 15 requests before `attach_done`, one of them the reading; a cold reading on `xl` took 0.42 s, and 4.3 s in [a run](reports/2026-12-12-mac-m5max-128g-9e95a99.md) whose 2 s limit failed the attach |
| Frame throttle 16 ms, work tick 33 ms (a fixed 33 ms draw interval before PF10) | `crates/quip-tui/src/app/schedule.rs` | B2, B2f, B3c |  | [2026-12-11](reports/2026-12-11-mac-m5max-128g-63e3211.md) with the fixed interval: idle keys p95 1.3 ms, keys during a stream p95 32.6 to 41.0 ms, `frame.build` p95 28.2 ms, idle CPU 0.92%. [2026-12-12 after PF10](reports/2026-12-12-mac-m5max-128g-8b7eea8.md): keys during a stream p95 1.4 to 3.4 ms, `frame.build` p95 1.1 ms, `frame.build.update` p95 18.0 ms, idle CPU 0.5% ([before](reports/2026-12-12-mac-m5max-128g-89c5fb1.md): 32.1 to 48.6 ms, 29.4 ms, 33.0 ms, 0.5%) |
| Poll 250 ms, goal refresh 2 s | `crates/quip-tui/src/network.rs` | B2s, B3c, `ipc.poll_load` |  | [2026-12-11](reports/2026-12-11-mac-m5max-128g-63e3211.md): idle CPU 0.92% (daemon 0.80%, TUI 0.12%), `poll_load` rounds 0.58 ms for 1 TUI and 4.6 ms for 16; B2s not measured yet |
| Preview publish 100 ms, 16 KiB tails | `crates/quip-agent/src/executor/preview.rs` | B2s, B2f `tick` |  | [2026-12-11](reports/2026-12-11-mac-m5max-128g-63e3211.md): `tick` p95 0.78 ms; B2s not measured yet |
| Journal channel depth 64 | `crates/quip-runtime/src/server.rs` | `load.get_session_activity`, `load.get_session`, `load.resume_direct` |  | The scenario measures request and attach p95 during idle polling. No qualified timing yet. |
| `SESSION_LIMIT` 4096, `MAX_SESSION_CARDS` 100 per card request, 30 s for one | `crates/quip-tui/src/network/picker.rs`; `crates/quip-types/src/protocol.rs` | B1c, B1d |  | [2026-12-11](reports/2026-12-11-mac-m5max-128g-63e3211.md): B1c p95 2,914 ms on `host-heavy`, over its budget; B1d p95 34.7 ms. [2026-12-13 after PF14](reports/2026-12-13-mac-m5max-128g-54d3564.md): B1c p50 1,313 ms and p95 1,479 ms, still over it, B1d p95 36.8 ms ([before](reports/2026-12-13-mac-m5max-128g-0fc46e9.md): 1,656 and 1,963 ms, 38.6 ms); the cards' mail badges take about 1 s of it. [Linux after badge changes](reports/2026-12-15-linux-x86_64-13th-gen-i9-13900kf-123g-63e4057.md) measured 326.1 ms p95 for B1c and 23.4 ms for B1d |
| `MAX_FRAME_BYTES` 8 MiB | `crates/quip-types/src/protocol.rs` | `ipc.frame_limit` |  | The case includes the newline in the 8 MiB limit. No qualified timing yet. |
| `RequestOptions` text, message and image bounds | `crates/quip-agent/src/bridge.rs` | harness time on `long-active` |  | [2026-12-11](reports/2026-12-11-mac-m5max-128g-63e3211.md): 220 ms loading context, 15 ms preparing and 28 ms sending requests in a 16.8 s turn |

## Hardware requirements

The table records each qualified profile that met the fixed budgets.
The Linux run used two logical CPUs on separate cores. It measures
Quip with a simulated model. Sizing a real model requires separate RAM
and GPU measurements. The first run establishes the idle CPU baseline
for future comparisons.

| Profile | Idle footprint (daemon + TUI) | Idle CPU | Attach p95 | B1-B3 |
| --- | --- | --- | --- | --- |
| [Linux, Core i9-13900KF, 123 GiB](reports/2026-12-15-linux-x86_64-13th-gen-i9-13900kf-123g-63e4057.md) | 63.3 MiB PSS (34.7 + 28.5), 69.5 MiB after activity | 2.0% median | 52.3 ms direct | All fixed budgets passed |

### Provisional evidence

The unqualified run's figures, which set no requirement:

| Profile | Idle footprint (daemon + TUI) | Idle CPU | Attach p95 | B1-B3 |
| --- | --- | --- | --- | --- |
| `mac-m5max-128g` (Apple M5 Max, 18 cores, 128 GiB), [unqualified](reports/2026-12-11-mac-m5max-128g-63e3211.md) | 14.4 MiB (6.9 + 7.5); 21.2 MiB after activity | 0.92% (daemon 0.80%, TUI 0.12%) | 62.0 ms | B1c missed: the picker over `host-heavy`'s 4,096 chats took 2,914 ms at p95. Every other B1, B2 and B3 budget was met |

Model and engine hardware floors are not restated here; see
[Linux qualification](../linux-feasibility.md).

## Reports index

<!-- quip-perf:reports -->
- [2026-12-15-linux-x86_64-13th-gen-i9-13900kf-123g-63e4057](reports/2026-12-15-linux-x86_64-13th-gen-i9-13900kf-123g-63e4057.md): full, qualified, 67 pass, 0 fail
- [2026-12-13-mac-m5max-128g-54d3564](reports/2026-12-13-mac-m5max-128g-54d3564.md): full, unqualified, 5 pass, 0 fail
- [2026-12-13-mac-m5max-128g-0fc46e9](reports/2026-12-13-mac-m5max-128g-0fc46e9.md): full, unqualified, 5 pass, 0 fail
- [2026-12-12-mac-m5max-128g-fd54208](reports/2026-12-12-mac-m5max-128g-fd54208.md): full, unqualified, 12 pass, 0 fail
- [2026-12-12-mac-m5max-128g-d0e6ce1](reports/2026-12-12-mac-m5max-128g-d0e6ce1.md): full, unqualified, 10 pass, 0 fail
- [2026-12-12-mac-m5max-128g-b829cd4](reports/2026-12-12-mac-m5max-128g-b829cd4.md): full, unqualified, 4 pass, 0 fail
- [2026-12-12-mac-m5max-128g-9fd3fb7](reports/2026-12-12-mac-m5max-128g-9fd3fb7.md): full, unqualified, 12 pass, 0 fail
- [2026-12-12-mac-m5max-128g-9e95a99](reports/2026-12-12-mac-m5max-128g-9e95a99.md): full, unqualified, 11 pass, 1 fail
- [2026-12-12-mac-m5max-128g-8b7eea8](reports/2026-12-12-mac-m5max-128g-8b7eea8.md): full, unqualified, 22 pass, 1 fail
- [2026-12-12-mac-m5max-128g-89c5fb1](reports/2026-12-12-mac-m5max-128g-89c5fb1.md): full, unqualified, 22 pass, 1 fail
- [2026-12-12-mac-m5max-128g-6472f0c](reports/2026-12-12-mac-m5max-128g-6472f0c.md): full, unqualified, 10 pass, 0 fail
- [2026-12-12-mac-m5max-128g-3d55f1a](reports/2026-12-12-mac-m5max-128g-3d55f1a.md): full, unqualified, 4 pass, 0 fail
- [2026-12-11-mac-m5max-128g-63e3211](reports/2026-12-11-mac-m5max-128g-63e3211.md): full, unqualified, 39 pass, 0 fail
<!-- /quip-perf:reports -->
