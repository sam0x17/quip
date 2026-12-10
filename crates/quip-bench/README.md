# quip-bench

Quip's performance harness: deterministic synthetic histories, cached
fixture stores, sample statistics, reports and baselines now, and the fake
backend, terminal harness and scenarios of the performance design as they
land. Budgets, methods and the threshold policy are in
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
the cache root (which fixes the cwd and home paths); the project template and
the snapshot's search path. A generator, serialization, timing, sink,
template, location or schema change therefore builds a new fixture. A change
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
same files and Git state. It computes that directory from the cache root and
key, never from the manifest, and asks the guard before removing it. `copy_state(destination)` copies the journal, blobs
and snapshots into an empty state directory for one run and marks it as the
harness's. A fixture never contains `binding.json`; the run's daemon writes
its own.

Quip activates journal schema steps when a command first needs them, and
each activation backs up and checks the whole journal. So that this never
happens to a run's copy inside a measurement, every fixture journal is at
`SCHEMA_VERSION`: `host-heavy`'s first archive activates every step, and
every other profile gets `StoreSink::activate_schema` first, which creates
and archives one chat that lists nowhere. A later step that archiving does
not activate fails the build until `activate_schema` covers it.
`manifest.journal_user_version` records the step. In a release build on an
M-series Mac, `long` builds in about half a second (15 MB of journal), `xl`
in about 3 s (130 MB) and `host-heavy` in about 30-45 s (490 MB).

## Guard (`guard`)

Before the harness creates, writes or copies into a directory it asks a
`Guard`, which refuses:

- the live and legacy installations under `HOME` (`~/.local/share/quip`,
  `~/.quip`, `~/.local/share/strapon`, `~/.strapon`) and the qwen-pi runtime
  and configuration (`~/.local/share/qwen-pi`, `~/.qwen-pi`);
- the directories `QUIP_HOME`, `QUIP_CONFIG_HOME`, their `STRAPON_*`
  predecessors and the qwen-pi overrides name;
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
idle CPU, `micro` criterion, `alloc` allocation, `ipc` deterministic, anything
else informational), and `Statistic::of(id)` picks the statistic its budget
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
  baseline when the profile ID and host fingerprint match.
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
and driver, the Linux CPU governor and cpuset, and `host_fingerprint()` from
Quip's capacity code. macOS facts come from `sysctl`, `pmset`, `df` and
`diskutil`; Linux facts from `/proc`, `/sys` and `df`. `pressure()` reads
macOS memory pressure or Linux PSI, and `unqualified_reasons` lists the
qualification preconditions a host misses. `suggested_profile_id` gives
`mac-<chip>-<GiB>g` or `linux-<arch>-<cpu class>-<GiB>g`. Every parser
compiles on every platform and is tested on captured output.

## `quip-perf`

```text
quip-perf report [--ingest-criterion DIR] [--baselines DIR] RUN
quip-perf report ... --publish [--replace] RUN DESTINATION
quip-perf report --check PATH...
quip-perf baseline --accept REPORT [--baselines DIR] [--force]
quip-perf fixtures [--fixture-cache DIR] [--seed N] [--rebuild] [PROFILE]...
```

`quip-perf help <command>` describes each. Exit status 0 is success, 1 an
error or a failed check, 2 a usage error. `tests/quip_perf.rs` drives the
binary with a temporary `HOME` and no inherited environment.
