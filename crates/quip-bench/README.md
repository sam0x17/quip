# quip-bench

Quip's performance harness: deterministic synthetic histories, cached
fixture stores, sample statistics, reports and baselines, a fake model
backend, a recording proxy, process metrics, qualification sampling, the
criterion microbenchmarks, the terminal scenarios that `quip-perf smoke`
and `quip-perf run` measure, and the traced pass that reads the daemon's and
terminal's performance traces. Budgets, methods and the threshold policy are in
[docs/performance](../../docs/performance/README.md).

This package is a workspace harness like `quip-test-support`. It is never
published and the package rehearsal leaves it out. A product crate may use it
only as a path-only development dependency, which Cargo strips when it
packages that crate; CI rejects any other kind of dependency on it.

## Synthetic histories (`synth`)

`synth::generate(profile, seed, sink)` writes one profile to a `Sink` and
returns a `Summary` with the SHA-256 digest of everything it generated, the
target session (ID, branch, head, marker, nodes, nominal and active tokens,
images) and counts. The same profile and seed produce the same bytes on every
platform and compiler:

- `SplitMix64` draws every size, choice and ID with integer arithmetic.
- IDs are UUIDv7 values from a clock that starts at 2026-01-01T00:00:00Z and
  advances one second per node, so their order matches production IDs.
- Text comes from embedded word lists and templates (Rust, TypeScript,
  Python, shell, diffs and cargo logs with ANSI escapes), never from real
  chats.
- Images are valid 512x512 PNGs, sized with a private ancillary chunk.
- Timestamps and blob bytes are left out of the digest; payloads, IDs and
  parents are in it, so a change to a payload's serialization changes it.

`tests/synth_determinism.rs` pins the digests of `tiny` and `tail`. A change
that alters them on purpose bumps `SYNTH_VERSION`.

Nominal tokens are UTF-8 bytes divided by four, rounded up; tool-call
arguments count by their serialized bytes, blobs by their full length and
images by `ImageTokenProfile::Qwen4Conservative` at 512x512.

Each assistant message reports the active window before it as its prompt
(`usage.input`), up to the synthetic model's 1,048,576-token window, and its
own nominal tokens as output. The tail is the same in every profile, so its
messages count only the system patch and the tail so far. That is exact for
`tail`, but after a longer prefix the footer's context share on a screen that
shows only the tail reflects the tail alone.

| Profile | Nominal tokens | Shape |
| --- | --- | --- |
| `tail` | 25,601 | The system patch and the shared 320-node tail (25,000 tokens) |
| `tiny` | 20,000 | One session of exactly 120 nodes, no tail |
| `small` | 125,000 | A 100K prefix and the tail |
| `medium` | 250,000 | A prefix with one compaction checkpoint as the window nears 112K, and the tail |
| `long` | 1,000,000 | A checkpoint each time the window nears 200K, so the active context stays below about 225K |
| `long-active` | 900,000 | No checkpoint: at least 2% below the compaction trigger of a 1,048,576-token window |
| `active@N` | N | No checkpoint; N from 32,000 to 10,000,000 |
| `xl` | 10,000,000 | A long-running goal with many checkpoints and two child sessions that exchange mail with it |
| `host-heavy` | n/a | The `long` target among 4,096 listed and 64 archived sessions |
| `host@N` | n/a | The `long` target among N sessions in all; N from 2 to 4,096 |

Every history profile ends with the same tail, byte for byte: its node IDs
come from `TAIL_SEED`, and only its first node's parent depends on the
prefix. Its last answer carries `⟦quip-tail-<SYNTH_VERSION>⟧`. Each active
window carries at most 12 images and at most 75% of the request's image byte
budget; the tail holds two of them.

A checkpoint goes before a turn that would take the window to the profile's
threshold, once the window holds at least seven eighths of it; a turn that
would reach the threshold from a smaller window is drawn again. Like Quip's
default compaction policy, a checkpoint keeps the newest tool groups (a
prompt, or an assistant message with its tool results) that fit in 16,384
tokens, or the newest group alone when it is larger.

`host-heavy` writes, newest last: 46 small sessions, 16 `medium`-sized ones
and one `long-active`-sized one in the fixture directory, each with its own
tail and marker (`⟦quip-other-N⟧`); the target; then 32 child sessions of the
medium ones, which exchange a question and an answer with their parents, 64
archived sessions, and 4,000 small sessions in other directories.

`host@N` writes, newest last: (N-1)/2 small sessions in the fixture
directory, the target, then the other small sessions in other directories.
Each small session is named `Synthetic chat <k>` and carries `⟦quip-other-k⟧`.
Scenarios use it where a modest host is enough: `host@20` for `/continue` and
switching chats inside one TUI, `host@200` for the smoke run's picker.

Sinks:

- `NullSink` discards everything, for the digest and counts.
- `MemorySink` keeps `ConversationNode`s and blob bytes, for terminal and
  projection benchmarks.
- `SseScriptSink` turns each assistant message into the OpenAI
  chat-completions events a backend would stream, one nominal token per delta.
- `StoreSink` writes through `Store::execute` with `CreateSession`,
  `AppendNode` (with `expected_revision`), `ForkBranch`, `SendMail` and
  `ArchiveSession`, plus `BeginRun` and `SetRunState` around interrupted
  output, which the journal accepts only under its run's lease. Blobs go to
  the `BlobStore` and must hash to the generator's references, and every node
  must land on the parent the generator chose. Command IDs and times are
  deterministic too. Sessions meant for turns get an environment snapshot
  through `quip_runtime::EnvironmentStore` holding only
  `PATH=/usr/bin:/bin:/usr/sbin:/sbin` and the fixture's `HOME`, never the
  caller's environment. `Locations` turns a session's `CwdRef` into the
  fixture's project directory or one of many other directories, which need
  not exist.

Child sessions are plain sessions with a parent and plain mailbox messages:
coordinated agent records and `AgentMail` nodes need commands that the
agent-communication work is still changing. Once that work is on `main`, the
`xl` and `host-heavy` children become coordinated agents with a
`SYNTH_VERSION` bump.

Content per user turn follows the performance design's defaults (`Mix`):
prompts of 30-600 bytes with occasional CJK text, emoji ZWJ sequences,
combining marks, a 10,000-character line or a pasted text blob; reasoning of
200-6,000 bytes, sometimes a thinking blob; answers of 20-200 lines with
headings, lists, tables and code; zero to three tool steps of one to four
calls to `read`, `bash`, `edit`, `grep`, `find`, `ls` and `write` with results
of 100 bytes to 64 KiB, sometimes a text blob or an error. Interrupted output,
user shell commands, custom messages and tree labels appear at per-mille
rates of nodes; 5% of user turns leave an abandoned side branch. The tail and
small sessions use a lighter mix.

This mix makes turns large, so the 1M-token profiles have only about 650-900
nodes on the target's branch (`long-active` has 646 at seed 1, `long` 818)
and `xl` about 5,000. A single 1,000-node `ReadBranch` page holds all of
`long-active`, so `load_context/long-active` does not exercise paging through
the branch's ancestry. Whether to add a node-heavy variant is an open
question for the owner.

## Fixture stores (`fixtures`)

`FixtureCache::open(root, guard)` opens a cache root the guard accepts;
`FixtureCache::default_root()` is `<checkout>/.local/perf/fixtures` (ignored by
Git) for a harness built from a checkout and `~/.cache/quip-perf` otherwise.
`cache.fixture(profile, seed)` returns the cached fixture or builds it:

```text
<root>/<key>.lock                  per-key lock
<root>/<key>/manifest.json         format quip-perf-fixture/1
<root>/<key>/journal.sqlite3       closed, so its write-ahead log is checkpointed
<root>/<key>/blobs/
<root>/<key>/environments/
<root>/<key>/cwd-template/         the project, a Git checkout on main
<root>/cwd/<key>/project dir/      the cwd every fixture session records
<root>/cwd/<key>/home/             HOME in the environment snapshots
```

The key is `<profile>-s<seed>-d<digest12>-j<SCHEMA_VERSION>`. Its digest
covers the generated content and, separately, its timestamps, which become
creation and command times in the journal; `SYNTH_VERSION`; `SINK_VERSION`;
the cache root (which fixes the cwd and home paths); the project template;
the snapshot's search path and the window the fixture is admitted against
(below). A generator, serialization, timing, sink, template, location,
window or schema change therefore builds a new fixture. A change
to how `StoreSink` writes a history (the commands it issues, their IDs or
what it adds beside the history) bumps `SINK_VERSION`. A manifest that does
not match (including project and home paths other than the ones the cache
root and key give), a journal without a SQLite header, at an earlier schema
step or of another length than the manifest records, or a missing part also
rebuilds it, and `cache.rebuild(profile, seed)` forces a build.

A builder holds the key's lock exclusively, builds into
`<key>.tmp-<random>` through `StoreSink`, checks that the stored history has
the generated digests, that closing the journal left no write-ahead log and
that the journal reached `SCHEMA_VERSION`, removes the copy that activating
the schema steps saved, writes the manifest and renames the directory into
place. Concurrent builders in threads
or processes produce one fixture. The returned `Fixture` holds the lock
shared until it is dropped; `reset_cwd` takes it exclusively while it
recreates the project directory from the template, so a run starts from the
same files and Git state. The template's repository turns off Git's
automatic maintenance (`maintenance.auto`, `gc.auto`): a commit would start
it detached, and from Git 2.55 it holds `objects/maintenance.lock` while it
runs, so a copy of the template could list the lock and then fail to open
it. It computes that directory from the cache root and
key, never from the manifest, and asks the guard before removing it. `copy_state(destination)` copies the journal, blobs
and snapshots into an empty state directory for one run and marks it as the
harness's. A fixture never contains `binding.json`; the run's daemon writes
its own.

Quip activates journal schema steps when a command first needs them, and
each activation backs up and checks the whole journal. So that this never
happens to a run's copy inside a measurement, every fixture journal is at
`SCHEMA_VERSION`. Every profile gets `StoreSink::activate_schema` first: it
creates a chat that lists nowhere and starts one child agent under it, which
takes the journal through the foreign import ledger and the agent
communication steps. It then clears the chat's directory override, which
takes the environment binding step that only a refresh or an override takes
and binds the chat to the directory it records. Tool flags and a system
section stored as a blob activate the next two steps. Before archiving the
chat, the builder creates a goal, queues and retrieves a message stored
in a blob and cancels the goal. This activates input ownership and
support for stored bodies. The builder registers a one-shot timer
to activate the timer step. It then applies the Antigravity import
migration without creating a foreign chat or generating random ledger IDs.
Archiving retires this wait and cancels
the child before its first turn. A later step that none of these commands
activates fails the build until `activate_schema` covers it.
`manifest.journal_user_version` records the step. In a release build on an
M-series Mac, `long` builds in about half a second (15 MB of journal), `xl`
in about 3 s (130 MB) and `host-heavy` in about 30-45 s (490 MB).

### Admission

A fixture that a turn scenario runs on (`tail`, `small`, `long`,
`long-active` and `active@N`) must hold a context the daemon sends without
compacting first. Before it writes the manifest, the builder runs the
daemon's own path on the built journal: `quip_runtime::bench::journal` (the
daemon's journal worker), `load_context` on the target branch,
`context_costs` with `Qwen4Conservative` images and `prepare_request`. Each
must succeed, and the target's nominal active tokens plus the system prompt
and tool schema costs must stay 2% or more below
`CompactionPolicy::for_capacity(window, 32_768).trigger_tokens()`. The window
is the one the scenario passes with `--context-tokens`. For the fixed
profiles `cache.fixture(profile, seed)` uses the synthetic model's 1,048,576
tokens. `active@N` runs in live mode at the chat's own ceiling, which only
the caller knows, so it has no default: `cache.fixture_at(profile, seed,
window)` names the window (it works for the fixed profiles too), and
`cache.fixture` refuses `active@N`. A 32,768-token ceiling, Linux's default,
compacts at 24,576 tokens, below the smallest `active@N`, so no `active@N`
fixture is admitted at it. A profile that runs no turn takes no window.
A failure aborts the build with the profile, seed, failing check and, for the
trigger, the shortfall in tokens. `manifest.admission` records the window,
trigger, limit, nominal and fixed tokens and the message counts. Each window
has its own key, and a manifest without an admission, on a profile that
needs one, or admitted against another window rebuilds the fixture.
`quip-perf fixtures --context-tokens N` builds the turn profiles it names at
that window.
`fixtures::admission::admit(state, profile, seed, target, window)` runs the
same check on a copied state directory for another window.

## Guard (`guard`)

Before the harness creates, writes or copies into a directory it asks a
`Guard`, which refuses:

- the live and legacy installations under `HOME` (`~/.local/share/quip`,
  `~/.quip`, `~/.local/share/strapon`, `~/.strapon`) and the previous
  install's runtime and configuration directories;
- the directories `QUIP_HOME`, `QUIP_CONFIG_HOME`, their `STRAPON_*`
  predecessors and the previous install's overrides name;
- anything inside or above one of those;
- any directory with a `service/owner.json` in it or in an ancestor;
- a `binding.json` without the `quip-perf-state` marker the harness writes
  into the state directories it prepares;
- a socket that a live daemon accepts connections on.

Paths are judged after resolving symbolic links in their nearest existing
ancestor, and a missing remainder may not climb with `..`.

## Statistics (`stats`)

`summarize(samples)` gives `n`, timeouts, `p50` (the median), nearest-rank
`p95` and `p99`, `max`, `mean`, the sample standard deviation, a 95%
confidence interval for the mean from Student's t, and the unscaled median
absolute deviation. Timeouts and `NaN` count as `+inf`, so a percentile that
reaches one is infinite. `MetricClass::of(id)` classifies a result by its ID's
first segment (`attach`, `keystroke`, `frame` and `rss` are budgets, `cpu` is
idle CPU, `micro` criterion, `alloc` allocation, `ipc` and `check`
deterministic, `timing` validation, anything else informational), and `Statistic::of(id)` picks the statistic its budget
and baseline judge. `compare` applies the regression table with the
`Tolerances` a baseline was accepted with; a difference within one part in
10^9 is rounding.

## Reports (`report`)

`Report` is the `quip-perf-report/1` format. `Measurement::from_samples`
summarizes a metric, `Report::settle` sets each result's status from its
class, the mode and the run's qualification, and `Report::to_json` writes
values rounded to six decimal places so that a report reads back identically.
`render_markdown` writes the deterministic Markdown page.

- `redact::Redactor` removes remote endpoint hosts, the home directory, other
  users' home paths, IP and MAC addresses, and the host's and user's names
  from a report's free text and map keys. Field names, enum values, IDs,
  units, hashes and fingerprints are left alone, and the hardware model
  strings lose only paths and addresses.
- `criterion::ingest` reads criterion's `new/` estimates, benchmark and sample
  files into `micro.<group>/<name>` results.
- `build_info` fills the `build` section: commit, dirty state, `Cargo.lock`
  and binary hashes, compiler, profile settings and the feature digest.
- `baseline::Baseline` is the `quip-perf-baseline/1` file: `accept` takes a
  qualified full run, and `apply` compares a report with its profile's
  baseline when the profile ID and host fingerprint match. Accepting a
  baseline locks its directory across the host check and the write.
- `publish` writes `<date>-<profile-id>-<git short>.{md,json}` and refreshes the
  index between the `quip-perf:reports` markers of the README beside the
  destination; `check_published` verifies a publication by its values, and
  its page only when the page names this build's `MARKDOWN_VERSION`.

`tests/data/report.json` and `report.md` pin the format with a sample that
fills every section. `QUIP_PERF_BLESS=1 cargo test -p quip-bench --lib`
rewrites them after an intended change; a change to the Markdown also bumps
`MARKDOWN_VERSION`, so pages published before it still pass `--check`.

## Host information (`hostinfo`)

`collect(profile_id, storage)` describes the host without naming it: OS and
kernel, CPU, physical and performance cores, memory, the storage holding
`storage`, power source, thermal state, Low Power Mode, virtualization, GPU
and driver, the Linux CPU governor and cpuset, and `hardware_fingerprint`:
the host fingerprint from Quip's capacity code without its Linux GPU UUIDs,
which would name one machine. macOS facts come from `sysctl`, `pmset`, `df`
and `diskutil`; Linux facts from `/proc`, `/sys` and `df`. `pressure()` reads
macOS memory pressure (`kern.memorystatus_vm_pressure_level`, through a
system call rather than a `sysctl` process) or Linux PSI, and
`unqualified_reasons` lists the qualification preconditions a host misses.
`suggested_profile_id` gives `mac-<chip>-<GiB>g` or
`linux-<arch>-<cpu class>-<GiB>g`. Every parser compiles on every platform
and is tested on captured output.

`ScenarioSampler::start(measured)` runs beside one gated scenario. Once a
second it samples memory and CPU pressure and the CPU time of the measured
processes, the harness and their descendants; `stop()` returns
`ScenarioConditions`: the window's length, the CPUs (`CpuScope`) and the
span host CPU covers, their average busy cores, the measured share, the rest
(`other_cpu_cores`), the worst memory pressure and the highest PSI values.
Its `unqualified_reasons()` applies the in-scenario rules: other CPU at most
`MAX_OTHER_CPU_CORES` (0.5), memory pressure normal, PSI `cpu some avg10`
below 10. Host and measured CPU are compared over the same span. On Linux,
host CPU comes from `/proc/stat`, read at the window's start and end right
after the measured processes. When the harness, the measured processes and
their descendants may run on only some CPUs (`Cpus_allowed_list`, as under
`taskset`), only those CPUs' lines count (`CpuScope::Cpus`): all the
measured CPU time lands there, and a pinned run on a shared host is judged by
what else ran on its own cores. On macOS, which offers no unprivileged system
call for it, host CPU comes from `/usr/sbin/iostat -n 0 -w 1`: the measured
processes are sampled as each row arrives, and the window is compared over
whole rows, leaving out the part after the last row; a window shorter than
a row is compared over the first whole row that ends after it. That child is
measured as part of the harness. A process that exits during the window
loses at most one interval of its CPU time to "other".
`neighbor_processes(measured)` lists the engines, the browser and other Quip
processes running beside a run (`omlx`, `llama`, `mlx`, `vllm`, `ollama`,
`lightpanda` and `quip` command prefixes) with their footprints, and never
stops them; another user's process reads as 0 bytes.
`neighbors(engines, windows)` fills the report's `environment.neighbors`
from them and the worst window.

## Fake backend (`fake_backend`)

`FakeBackend::start(config)` serves an OpenAI-compatible endpoint on
`quip-test-support`'s loopback HTTP server, with timestamps the harness owns:

- `POST /v1/chat/completions` streams the next queued `Response` (`push`,
  `extend`; `Response::from_script` takes an `SseScriptSink` message):
  reasoning, text and tool-call deltas one token per event, usage and
  `[DONE]`. The first delta waits `ttft` after the headers (200 ms by
  default) and the rest follow at `Rate::TokensPerSecond` (100) against
  deadlines from the first, or at `Rate::Max`. `Chunking::Bytes(n)` cuts
  each event into chunks of `n` bytes, through tool-call arguments and
  multi-byte characters.
- `POST /v1/tokenize` answers `{count, max_model_len, tokens}` with the
  request's nominal tokens (`nominal_request_tokens`: content, reasoning,
  tool-call arguments and tool definitions at a quarter of their bytes,
  images at the synthetic profile's constant) and the configured context.

`finish()` returns one `RequestRecord` per request: route, status, when it
started and finished arriving, its size, when the headers, each delta and
the last byte were written, and the nominal tokens. `backend_time()` is
arrival to last byte, the backend share of a turn (design 4.10), and is
`None` for a reply the client left. An unknown route or a request that finds
the queue empty makes `finish` fail. `finish` waits for replies still being
sent for the longest schedule of a reply sent or still queued, plus
quip-test-support's 10 s bound, so a long paced stream can end, even one
whose request arrives during the wait; `finish_within(timeout)` sets another
bound.
`wait_for_records(n, timeout)` returns once `n` answered replies have ended
and an error after `timeout`; a request the backend could not answer leaves no
record and is not counted.
`describe()` gives the report's `environment.backend`. The timestamps come
from `quip_test_support::http`, whose `Reply::with_schedule` paces a body's
pieces and whose `FakeHttp::timings` records each reply.

## Recording proxy (`proxy`)

`RecordingProxy::start(routes)` listens on a loopback port and forwards each
`ProxyRoute` (`ProxyRoute::to("http://127.0.0.1:8000/v1/chat/completions")`)
to a plain-HTTP engine, so a live run's isolated daemon can point
`--endpoint` and `--tokenizer-endpoint` at `proxy.url(index)`. Requests and
replies pass byte for byte, except that the upstream gets its own `Host` and
each connection closes after one exchange. A `ProxyRecord` holds only sizes,
monotonic timestamps (received, forwarded, upstream headers, first event
carrying a delta, `[DONE]`, end), the status, the count of events with data
(comment-only keep-alives are not events), an `Outcome`
and llama.cpp's final-chunk `timings` in integer microseconds
(`LlamaTimings`). It keeps no body, header, path or query, so it cannot log
content or `Authorization`. A client that leaves closes the upstream
connection; an unreachable upstream gets a 502, an unknown path a 404.

## Process metrics (`metrics`)

`sample(pid)` reads one process: on macOS `proc_pid_rusage`
(`RUSAGE_INFO_V4`) for the physical footprint, resident size, lifetime peak
footprint and CPU time (Mach ticks through `hw.tbfrequency`); on Linux
`/proc/<pid>/smaps_rollup`, `status` and `stat` for RSS, PSS and its
anonymous, file and shared parts, private dirty bytes, `VmHWM` and CPU time.
`gated()` is the budgeted measure (footprint on macOS, PSS on Linux),
`cpu_percent` the CPU share between two samples. `children`, `descendants`,
`tree(roots)` and `processes` walk the process table, and `excluded(daemon)`
gives the footprints of the daemon's descendants by command name. A sampler
running beside a scenario reads as little as it can: `tree` walks
overlapping subtrees once, on Linux through the visited processes' threads'
`task/<tid>/children` files (or one pass over every `stat` on a kernel
without them), and `cpu_time(pid)` reads only `/proc/<pid>/stat`, never the
memory maps. The `/proc` readers take the directory as an argument and are
tested on captured files on every platform.

## Microbenchmarks (`micro`)

The criterion target `micro` (`src/benches/micro.rs`, `harness = false`)
runs the groups in `micro::GROUPS`: `projection`, `stream`, `mail`, `ipc` and
`store`, listed case by case in
[Performance](../../docs/performance/README.md#microbenchmarks).
`micro::cases(group, &context)` builds a group's `Case`s, each an ID, an
optional throughput and a `Routine` that times `iterations` operations and
returns the elapsed time, which the target hands to criterion's
`iter_custom`. Everything a case needs (fixtures, state copies, a daemon,
runtimes) is set up while its group is built, and connections before each
run, so no setup falls inside a timing.

`Scale::from_args` follows criterion: `--bench` without `--test` is
`Scale::Full`, the cached fixtures of the default root and the catalog's
sizes; anything else, as under `cargo test`, is `Scale::Test`, one iteration
of each case on the `tail` fixture and small inputs in a temporary cache. The
`Context` opens its fixture cache and scratch directory through
`Guard::from_environment()`, and every case works on its own copy of a
fixture's state in that scratch directory.

Private stages are reached through hidden, unstable modules behind features
only this crate turns on: `quip-runtime`'s `bench` gives
`bench::journal(path)`, the daemon's journal worker on its own thread, and
`quip-models`' `bench` gives `decode_sse`, `assemble` and `request_body`, the
provider's stream and request stages, which `quip-models`'
`tests/bench_facade.rs` checks against `OpenAiProvider` on a recorded
stream.

The `ipc` and `mail` groups serve a copy of the `long` fixture with
`quip_runtime::serve` on a thread and runtime of their own, under a short
`/tmp` root that keeps the socket path within macOS's limit. A daemon binds
only an empty state directory, so a first daemon binds it and stops, its
files other than `binding.json` and `daemon.lock` are removed, and the
fixture's files move in before the measured daemon starts.

```sh
cargo test -p quip-bench --bench micro --locked
cargo bench -p quip-bench --bench micro --locked --target-dir target/perf
```

## Terminal scenarios (`screen`, `scenarios`)

The scenarios run the real `quip` under a pseudo-terminal from
`quip-test-support`'s `pty` feature (`pty::Terminal`), which this crate turns
on. `screen` reads Quip's screen: `editor_rows` finds the editor between the
last two full-width rules, and `editor_cursor` finds the inverse cell that is
its cursor. Its predicates include `attached(marker)` (the tail marker above
the editor), `editor_text(text)` (the cursor line reads `text` with the
cursor right after it), `input_text(anchor, text)` for the picker's query and
the search box, `picker_open()` (the title and a selected `Synthetic` row),
`tree_open()`, `working()` and `editor_empty()`. Unit tests feed them
recorded escape sequences.

`scenarios::Plan::smoke()` and `Plan::full()` list the cases by fixture, and
`scenarios::run(options)` measures a plan and writes its report. For each
run of cases in a group (`Group::benches`), `Bench::start` copies the
fixture's state into a private directory under `/tmp` and binds it with
`daemon::adopt`. It then starts a `FakeBackend` and runs `quip daemon run`
against it, in its own process group, with only `PATH`, `SHELL` and `HOME`
in its environment. A case that runs turns ends its run, so the next case
starts on a new copy with the tail marker in view. `Bench` spawns each
terminal through `quip-perf __pty-exec`, which is
`quip_test_support::pty_exec::run`; every run first times that trampoline
on `/usr/bin/true` (`pty.exec_calibration`). Before each run of cases and
each case, the measured binary must still hash as it did at the start, or
the run stops (`check.quip_binary`).

There are four kinds of case:

- `attach` spawns `quip resume <ID>`, `quip continue` or `quip resume`, or
  switches with `/resume <ID>` inside the terminal, and detaches after every
  sample.
- `keys` types into the editor, the picker's query or the transcript search,
  key by key in a closed loop with 20-80 ms of think time, or in bursts. Its
  streaming cases script a fake-backend turn that lasts about as long as the
  keys need.
- `idle` samples the daemon's and terminal's footprint and CPU once a second
  after 2 s with no output. `idle_after_activity` first runs three tool-call
  turns and opens and closes the picker, `/tree` and `/session`. The
  terminal's output during the window (`output_chunks`, `output_bytes`) is
  the redraw measure until the client marks its frames, and must be none.
- `stream` pairs each marker in a separate fake response with the first
  terminal output chunk that displays it. It records 20 samples in smoke
  and 100 in full mode.
- `load` times direct attaches while 16 clients refresh the same chat. It
  records individual metadata request latencies and runs in full mode only.
- `mail` (`mail.wake_claim`) uses no terminal. It creates a root chat over
  the socket and spawns a coordinated child of it, which the fake backend's
  short answers finish. Each cycle asks the child a question as the parent
  and times from the daemon's reply to the first `GetActiveRun` that
  shows the run it woke, polled about every millisecond, and waits for every
  run to end. The result is informational, reported beside agent-comms
  §1.4's 200 ms bound, with the `AgentCommand` round trip as `send_ms`.

Problems such as timeouts, unrestored terminals, failed exits, unfinished
turns, output in an idle window and mail that was not set to wake its
recipient are counted in `check.<case>`. A wait that ends because the client
exited reports its exit status. With `--keep-screens`, the screens of
passing samples are saved as well as those of failures.

## Traced pass (`trace_read`, `scenarios::traced`)

After the cases, `scenarios::traced::run` starts a `Bench` per fixture of
`Traced::smoke()` (`tail`, `small`) or `Traced::full()` (`medium`, `long`,
`xl`) with `BenchOptions::trace`, which passes `QUIP_PERF_TRACE` to the
daemon and the terminal. One terminal attaches with `quip resume <ID>`,
waits for 2 s of quiet, sits through the idle window, types keys into the
editor and, on the streaming fixture, types more while a turn streams; the
harness notes on the shared monotonic clock when each step began. A timing
fixture outside the list (`Traced::timing`, full mode's `long-active`) gets
a traced daemon and terminal of its own after them, which attaches, starts
the turn and detaches; its traces are checked, but it adds no frames or
attach figures.
`trace_read::TraceFile::read` checks each file (a `start` record first, an
`end` record with no drops last, every line parsed, a name that matches the
process) and `TraceFile::leaks` that none holds a path, a fixture marker or
the chat's ID. `idle_frames` finds the idle window's frames, every one of
them while the logo is out of view, and `attach_ipc` the attach's requests,
responses and daemon record bytes and the journal jobs tagged `executor`
that were queued and ran while the daemon handled one of its requests.
`excess` compares a fixture's actions with the first fixture's. The pass
reports B2f (`frame.build[.<cause>]`), B4i (`ipc.*`, and the report's `ipc`
section), `check.trace.idle_frames` and `check.trace`, which also fails when
`bind_session` or `read_branch` counted no record bytes, `read_branch`'s
records are under half of its page, or a job went untagged, and writes every
frame with the step it fell in to `samples/trace.jsonl`. `--only trace` runs
it alone.

`scenarios::timing` reads the timing fixture's daemon spans
(`TraceFile::spans`). Before the bench is dropped, the pass reads the fake
backend's `RequestRecord`s and places each finished completion request on
the trace clock through a `Clock`, a reading of `Instant::now` and
`perf_trace::now_us` together. `breakdown` divides each `run` span by the
spans directly inside it into the report's `Timing` categories, counting
each only within the run and after the span before it, splits a
compaction by the backend time served within it, moves each request's
`request_send` and `preview` sums from backend to harness, adds up
`stream_cpu`, and matches each `generate` span with the unused served
request that arrived closest to the end of its `request_send`; the pass
adds `OVERLAP`, what backend time still holds, to the report's notes. `results` turns the turns into the report's timings,
`timing.residual_pct`, `timing.generate_agreement` and
`check.trace.timing`, which counts missing span kinds (`TURN_KINDS`),
unmatched `generate` spans, spans that overlap the one before them or lie
outside their run, and a timing fixture without a turn.

`tests/quip_perf.rs` runs the `__pty-exec` self-test: `stty size` reads
`40 120`, and the child leads its own session.

## `quip-perf`

```text
quip-perf smoke --quip-bin PATH [--out DIR] [--check] [--only ID,...] [--keep-screens]
quip-perf run --mode full|smoke --quip-bin PATH [--samples N] [OPTIONS]
quip-perf report [--ingest-criterion DIR] [--baselines DIR] RUN
quip-perf report --keep-verdicts SIDECAR
quip-perf report ... --publish [--replace] RUN DESTINATION
quip-perf report --check PATH...
quip-perf baseline --accept REPORT [--baselines DIR] [--force]
quip-perf fixtures [--fixture-cache DIR] [--seed N] [--rebuild] [PROFILE]...
```

`report` locks the input directory while rewriting the JSON and Markdown.
Use `report --keep-verdicts SIDECAR` to refresh an existing page without
recalculating its results. With `--publish`, only a raw `report.json` file
is written back. Sidecars and file symlinks serve as inputs only. Changing
the published pair requires `--replace`, including when the input and
destination refer to the same files through different directory names.

`quip-perf help <command>` describes each. Exit status 0 is success, 1 an
error or a failed check, 2 a usage error. `tests/quip_perf.rs` drives the
binary with a temporary `HOME` and no inherited environment.
