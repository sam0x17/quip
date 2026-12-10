# Update check for crates.io installs

Status: design, not implemented. It answers the owner's request: "at launch
check for updates and ask the user if they want to install, similar to what
codex does".

Quip 0.1.0 will be published as the crate `quip-cli` (binary `quip`) and
installed with `cargo install --locked quip-cli && quip setup`. An install
from crates.io has no updater today: the source updater in
`source_update.rs` follows only a Cargo Git install of the official
repository. On any other install, `quip update` asks for a user service or,
when one is installed, reports `up_to_date`. This design adds a launch-time
check for crates.io installs. When a newer release exists, the next
interactive chat launch asks whether to install it, and **Update now** runs
`cargo install` in the terminal and moves the user service to the new
binary.

Git installs keep the source updater exactly as it is. They never contact
crates.io and never show the prompt. Path builds, development builds and
installs this design cannot identify never prompt either. Nothing here depends
on the workspace version: the running version is `env!("CARGO_PKG_VERSION")`,
so the parallel `work/release-0.1.0` branch can bump versions independently.

## Behaviour

1. On an interactive chat launch of a crates.io install, Quip reads a small
   cache file. It never waits for the network.
2. If the cache is more than 24 hours old, a background task fetches the
   crates.io sparse index entry for `quip-cli` (5 second timeout) and rewrites
   the cache. The chat starts at the same time.
3. If the cache lists a release newer than the running version, which the
   user has not skipped, Quip shows the prompt before the chat opens. A release
   found by today's background check is therefore offered at the next launch,
   as in Codex.
4. **Update now** runs `cargo install --locked quip-cli@<version>` with the
   flags of the original install, in the foreground with Cargo's own progress
   output. Quip then hands the new binary to the user service, which restarts
   the daemon on it once no turn is active. Finally Quip replaces its own
   process with the new binary, using the same arguments, and the chat opens.
5. **Not now** opens the chat and asks again at the next launch. **Skip this
   version** records the version and asks again only when a newer one appears.

## Install kinds

Cargo records every `cargo install` in `<root>/.crates2.json`, where `<root>`
is the install root (`CARGO_INSTALL_ROOT`, `install.root`, or `CARGO_HOME`,
default `~/.cargo`). Each key is a package ID such as
`quip-cli 0.1.0 (sparse+https://index.crates.io/)`. Its value records the
installed `bins`, `version_req`, `features`, `all_features`,
`no_default_features`, `profile`, `target` and the `rustc` that built it.

Detection starts from the running executable, not from `PATH`:

1. `std::env::current_exe()` must end in `bin/quip`. Its grandparent is the
   candidate root.
2. `<root>/.crates2.json` must contain exactly one package whose `bins`
   include `quip`, and that package must be `quip-cli`. This is the parsing
   `source_update::cargo_install` already does.
3. The package ID's source classifies the install:

| Source in the package ID | Kind | Launch behaviour |
|---|---|---|
| `registry+https://github.com/rust-lang/crates.io-index` | crates.io | Check and prompt |
| `sparse+https://index.crates.io/` | crates.io | Check and prompt |
| `git+https://github.com/sam0x17/quip...#<rev>` | Git | Unchanged source updater, no prompt |
| `path+file://...` | Path | Nothing |
| Any other registry (`registry+file://`, an alternative registry) | Other | Nothing |
| Missing tracker, malformed JSON, no `quip` owner, two owners, or another package owns `quip` | Unknown | Nothing |

4. For the crates.io kind, the version in the package ID must equal the
   running version. This rejects a development build of another version
   copied into `~/.cargo/bin`, and a launcher that another install replaced
   while this process was running. On Linux, `current_exe` of a replaced file
   ends in ` (deleted)`, so that case already fails step 1.
5. `<root>/bin` must be writable by the current user. A root that needs
   `sudo` would only produce a failing update, so it gets no prompt.

Detection reads one small file and calls `access`. Because it runs before
every chat, it does not hash the executable the way
`SettingsSource::source_revision` does for Git installs.

A recorded `version_req` is ignored for crates.io installs. Cargo records one
for `quip-cli@0.1.2`, which is the command **Update now** runs, so treating it
as a pin would silence every later prompt. A user who pinned a version
deliberately can choose **Skip this version** or turn checks off. The Git
updater keeps treating `version_req` as a pin.

The owner's install reaches step 3 and stops at the Git row. Its launcher is
either Cargo's file or a symlink into `~/.quip/service/bin/<digest>/quip`. In
the symlink case `current_exe` may report the generation path, whose
grandparent has no tracker, which is the Unknown row. Neither path reads the
cache or the network.

## Finding the latest release

The index entry is `https://index.crates.io/qu/ip/quip-cli` (the sparse
index places a name of four or more characters at
`<first two>/<next two>/<name>`). The body is newline-delimited JSON, one
object per published version:

```json
{"name":"quip-cli","vers":"0.1.2","deps":[...],"cksum":"...","features":{},"yanked":false,"rust_version":"1.89","v":2}
```

Parsing keeps a line only when it is a JSON object with `name == "quip-cli"`,
a `vers` that parses as SemVer, and `yanked == false`. Other fields, unknown
fields and unparseable lines are ignored, so a future index format degrades
to "no release found". A body with no usable line is an error.

`select(releases, current, rustc) -> Option<Version>` is a pure function
used both by the background check and by the launch:

- Candidates are strictly greater than `current` by SemVer precedence
  (`semver::Version::cmp_precedence`, which ignores build metadata). File
  order does not matter.
- If `current` has no pre-release tag, candidates with one are ignored. If
  `current` is a pre-release, every newer version is a candidate, so a beta
  user is offered the next beta and the final release.
- If the user's `rustc` version is known, a candidate whose `rust_version` is
  newer is ignored. Versions compare as `major.minor[.patch]` with a missing
  patch read as 0, and a nightly or beta `rustc` counts as its base version.
- The highest remaining candidate wins.

The `rustc` version comes from `rustc --version`, run by the background task
in Quip's state directory with a 5 second timeout. Running it there keeps a
`rust-toolchain.toml` in the launch directory from choosing the compiler. If
the probe fails, `rust_version` is not used for filtering, and Cargo itself
refuses an incompatible release with a clear message at install time. The
`rustc` recorded in `.crates2.json` is not used: it describes the compiler at
install time and would hide releases from a user who has since upgraded Rust.

The request uses `reqwest` 0.12 with `rustls-tls`, the version and features
`quip-models` already uses, so `Cargo.lock` gains no package. It sends
`User-Agent: quip/<version>` and nothing that identifies the user, honours
the usual proxy variables, uses a 3 second connect timeout and a 5 second
total timeout, and reads at most 1 MiB of body. When the cache has releases
and an `ETag`, the request sends `If-None-Match`.

| Response | Cache result |
|---|---|
| 200 with a usable body | Replace `releases` and `etag`; set `checked_at_ms` |
| 304 | Keep `releases`; set `checked_at_ms` |
| 404 (not published yet, or renamed) | `releases = []`, no `etag`; set `checked_at_ms` |
| Timeout, connection or TLS error, other status, oversized or unusable body | Keep everything; set `attempted_at_ms` and `last_error` |

All of these are silent at launch. Quip has no logging framework, so the
short, control-character-free `last_error` in the cache stands in for a debug
log; a later `quip doctor` line can show it.

## Cache

Location: `<state>/update-check.json`, next to the journal in
`RuntimePaths::state` (`~/.local/share/quip` by default, or `QUIP_HOME`, or
`--state-dir`). If the state directory does not exist, Quip neither checks
nor prompts; a chat cannot start without a daemon anyway.

```json
{
  "version": 1,
  "checked_at_ms": 1765400000000,
  "attempted_at_ms": 1765400000000,
  "etag": "\"6c9b1e...\"",
  "rustc": "1.92.0",
  "releases": [
    { "version": "0.1.0", "rust_version": "1.89" },
    { "version": "0.1.2", "rust_version": "1.89" }
  ],
  "skipped": "0.1.2",
  "last_error": null
}
```

The file stores the non-yanked releases rather than one `latest_version`.
The launch computes the offer with `select` from the running version, so the
answer stays right after the user or **Update now** changes the installed
version, after a 304, and when the running version is a pre-release. The
list holds one short entry per published version.

- **Freshness.** A check is due when `checked_at_ms` is missing, more than 24
  hours old, or in the future (the clock moved back), and `attempted_at_ms`
  is missing, more than an hour old, or in the future. A failed request
  therefore retries after an hour, not on every launch, while an offline
  laptop still gets the first check of the day once it is back online.
- **Writes.** The file is written to a private temporary file in the same
  directory (mode 0600), synced and renamed into place. Every write is a
  read-modify-write under an exclusive `File::lock` on
  `<state>/update-check.lock` (stable since Rust 1.89, the MSRV). The
  background task fetches without the lock, then locks, re-reads and merges
  its result, so a **Skip this version** chosen in another terminal during the
  fetch survives.
- **Reads.** The launch reads without the lock. Rename makes each read see a
  whole file. A missing, oversized (over 256 KiB), unparseable or
  other-`version` file counts as empty: no prompt, and a check is due. The next
  write replaces it.
- **Skips.** `skipped` holds one version. Skipping 0.1.3 replaces a skip of
  0.1.2. A release newer than `skipped` is offered again.

## Launch sequence

`main::run_chat` already decides between print mode and the terminal client:
`--print`, `--json`, or a non-terminal stdin or stdout goes to print mode.
Subcommands (`rpc`, `daemon`, `mcp`, `setup`, `update`, `settings` and the
rest) never reach `run_chat`. The new call sits on the terminal path, after
the launch arguments are validated and before `update_cli::on_launch`:

```
run_chat (interactive TUI launch only)
 └─ release_update::before_chat(&paths)
     1. gate: opt-outs, setting, install kind          (small local reads only)
     2. cache = Cache::load(state/update-check.json)
     3. if cache.due(now): tokio::spawn(refresh)        (network + rustc probe, background)
     4. offer = select(cache.releases, current, cache.rustc), unless == cache.skipped
     5. if offer and the prompt gate passes: quip_tui::update_prompt::ask(&offer)
          Not now     -> continue
          Skip        -> cache.skipped = offer; continue
          Ctrl-C      -> exit 130 without opening the chat
          Update now  -> install sequence (below); on success the process is replaced
 └─ update_cli::on_launch(&paths)                      (Git source updates, queued updates)
 └─ quip_tui::run_with_settings(...)
```

The refresh task runs on the same Tokio runtime as the chat. If the chat exits
before it finishes, the runtime drops it and the next launch tries again;
the atomic write means an interrupted task leaves the old file. The same
applies when **Update now** replaces the process.

Gates, cheapest first:

| Condition | Check | Prompt |
|---|---|---|
| Print mode, non-terminal stdin or stdout, or any subcommand | never reached | never reached |
| `QUIP_NO_UPDATE_CHECK` set, non-empty, not `0` or `false` | no | no |
| `CI` set, non-empty, not `0` or `false` | no | no |
| Settings say `auto_update = false`, or the settings file exists but cannot be read (a missing file means the default, on) | no | no |
| Not a crates.io install of the running version (table above) | no | no |
| `QUIP_UPDATED_FROM` set (this process was started by **Update now**) | yes | no |
| No offer, or the offer equals `skipped` | yes | no |

The existing PTY tests launch `target/debug/quip`, which does not end in
`bin/quip`, so they never see the prompt.

## The prompt

The prompt is a small inline block drawn in the normal screen before the
chat enters the alternate screen. It uses the TUI's `TerminalGuard` in
`Regular` mode, `draw_inline`, and the palette roles the model selector uses:
`accent` for the title and the selected row, `muted` for detail and the hint.
It works the same with `--tui-mode regular`, and nothing is added to the chat
screen.

```

 Update available: Quip 0.1.0 -> 0.1.2
 Release page: https://crates.io/crates/quip-cli/0.1.2

→ 1. Update now           runs cargo install --locked quip-cli@0.1.2
  2. Not now              ask again next launch
  3. Skip this version    ask again when a newer version is out

 ↑↓ navigate · enter select · 1-3 choose · escape not now
```

Keys:

| Key | Result |
|---|---|
| Up, Down | Move the selection; it stops at the first and last rows |
| Enter | Choose the selected row (initially **Update now**) |
| `1`, `2`, `3` | Choose that row at once |
| Escape | **Not now** |
| Ctrl-C, Ctrl-D | Leave Quip without opening the chat (exit status 130); nothing is recorded |
| Anything else, including Ctrl-Z | Ignored |

A resize redraws the block. Long lines are truncated to the terminal width,
as `draw_inline` already does. **Not now** and **Skip this version** erase the
block before the chat starts, so the scrollback stays clean. **Update now**
replaces it with ` Updating Quip 0.1.0 -> 0.1.2` and restores the terminal to
cooked mode so Cargo can draw its own progress.

The release-page link is the crates.io page for the version, which exists for
every published release; see the open questions.

## Update now

1. **Install.** Quip prints the full command and runs it:

   ```
   cargo install --locked --root <root> [--profile P] [--target T]
         [--all-features] [--no-default-features] [--features a,b] quip-cli@<version>
   ```

   The flags come from the tracker entry through the builder that
   `source_update` uses for its Git builds. `--root` is the root detection
   found, so Cargo updates the same tracker and launcher whatever
   `CARGO_INSTALL_ROOT` or `install.root` say. `<version>` is the
   `Display` of a parsed `semver::Version`, so index data cannot inject an
   argument. Cargo runs with Quip's state directory as its working directory
   (so a project's `rust-toolchain.toml` does not pick the compiler), with
   stdin closed, and with stdout and stderr inherited, so its progress bar and
   errors appear as they would for a manual install. It stays in the
   terminal's foreground process group, so Ctrl-C reaches it. Cargo replaces
   `<root>/bin/quip` only after a successful build.

2. **Inspect.** Whatever Cargo's exit status, Quip reads the tracker again:
   - `quip-cli <version>` from crates.io: continue.
   - Still the old version: the update failed or was cancelled, and the old
     install is intact (see failure handling).
   - Anything else: report it and exit with status 1, suggesting
     `cargo install --list`.

3. **Verify.** `<root>/bin/quip --version` must print `quip <version>` within 5
   seconds (`source_update::run` with a timeout). This catches a binary that
   cannot start before the service runs it.

4. **Hand over to the service.** Only when `<config>/service/owner.json`
   exists. Quip computes the launcher's SHA-256 and calls the code behind
   `quip update --from-binary <root>/bin/quip --sha256 <digest> --install-path
   <root>/bin/quip --wait`: the update queue stages the binary in the service
   generation store, and `ServiceManager::update` drains the daemon, starts
   the new generation, checks readiness and restores the previous generation
   if the new one fails. The PATH entry stays Cargo's regular file. If the
   daemon has active work, Quip prints once:

   ```
   Waiting for active turns to finish before restarting the Quip daemon.
   Press Ctrl-C to let Quip finish in the background.
   ```

   and retries every 5 seconds, as `quip update --wait` does.

5. **Continue.** Quip prints `Quip <version> is ready.` and replaces its process
   (`CommandExt::exec`) with `<root>/bin/quip`, passing the original `argv[0]`
   and arguments and `QUIP_UPDATED_FROM=<old version>`. The chat opens on the
   new client and daemon. The environment variable stops the new process from
   prompting even if something unexpected leaves an offer in the cache.

Without an owned service (a foreground daemon, or no `quip setup` yet), step 4
is skipped, and step 5 first prints `Restart your Quip daemon to use <version>.`

### Changes to `update_cli`

`update_cli` verifies that the PATH entry belongs to the service (its
current or previous generation) and later publishes the candidate there as a
symlink. After an in-place `cargo install`, the PATH entry already holds the
candidate and matches neither generation. One rule covers this: when the
PATH entry's bytes equal the candidate's, verification accepts it and
publication is skipped, since there is nothing to write. A PATH entry that
matches neither the service nor the candidate is still refused. A Git update
always has a candidate that differs from the PATH entry, so this rule never
applies to it.

The `--from-binary` branch and the apply loop of `update_cli::run` move into
`install_binary(paths, binary, sha256, install_path, on_busy) -> Outcome`
(`Activated(ServiceStatus)` or `Queued`). `run` keeps printing the same JSON;
the launch flow prints the human-readable lines above. The detached-process
spawn in `on_launch` becomes `spawn_background_update(paths, executable,
automatic)` so the launch flow can reuse it.

### Version skew

Cargo replaces the CLI before the daemon restarts. The client refuses a
daemon with a different `PROTOCOL_VERSION`, so for that interval a chat opened
in another terminal can fail with the existing message ending "if Quip was
updated, run `quip restart`". The interval is the drain wait; it is a few
seconds when the daemon is idle. That terminal's own `on_launch` also starts
the queued update in the background. Open chats are disconnected when the
daemon restarts and reconnect, as they do after a Git update. Building in a
temporary root first would avoid the interval; see alternatives.

The background `quip update --wait` started after Ctrl-C, and any later
`on_launch`, runs the new binary against a queue record the old one wrote. A
release that changes the update-queue record format must therefore keep
reading the previous version.

## Failure handling

Every failure leaves a working install: either the old binary and old daemon,
or the new binary with a daemon that switches when it can.

| Failure | Message (stderr) | Then |
|---|---|---|
| Index unreachable, timeout, bad status or body | none | Cache records `attempted_at_ms` and `last_error`; retry in an hour |
| `cargo` not on PATH | `Update failed: cargo was not found on PATH. Quip 0.1.0 is unchanged.` | `Press Enter to open the chat, or Ctrl-C to quit.` Enter opens the chat on the old binary |
| `cargo install` fails (network, compile error, incompatible `rustc`) | `Update failed: cargo install exited with status 101. Quip 0.1.0 is unchanged.` | Same as above; Cargo's error is already on screen |
| Ctrl-C during `cargo install`, tracker unchanged | `Update cancelled. Quip 0.1.0 is unchanged.` | Exit 130 |
| Tracker changed to something unexpected | `Cargo recorded <package id> instead of quip-cli 0.1.2. Run cargo install --list to check the install.` | Exit 1 |
| New binary fails `--version` | `Cargo installed quip-cli 0.1.2, but it did not start: <detail>. To go back, run: cargo install --locked quip-cli@0.1.0` | Exit 1; the daemon still runs 0.1.0 |
| Ctrl-C while waiting for active turns | `Quip 0.1.2 is installed. The daemon keeps running 0.1.0 until its active turns finish, then restarts on 0.1.2. Run quip again after that.` | Quip starts `<root>/bin/quip update --wait` detached (null stdio, own process group), exit 0. Later launches also apply the queued update through `on_launch` |
| Service activation fails (new daemon not ready; previous generation restored) | `Quip 0.1.2 is installed, but the daemon could not switch to it: <error>. The daemon is still running 0.1.0. Run quip update --wait to retry, or cargo install --locked quip-cli@0.1.0 to go back.` | Exit 1; the update stays queued |
| `exec` fails | `Quip 0.1.2 is installed, but Quip could not restart itself: <error>. Run quip again.` | Exit 1 |

After a failure the prompt appears again at the next launch, because nothing
was skipped. **Skip this version** stops it.

## Settings and opt-outs

- **Setting.** The existing `auto_update` key (default `true`, the
  **Automatic Quip updates** checkbox in `/settings`,
  `quip settings set auto_update false`) controls the check and the prompt for
  crates.io installs, as it already controls the Git updater. Its apply class
  stays `client`. Its doc comment ("Check for Quip updates in the background
  when opening a chat") already fits both. A separate `[updates] check` key
  was rejected: the settings schema refuses keys it does not know, so a file
  containing it would stop an older build's daemon after a rollback, and two
  switches for one behaviour would need explaining.
- **Environment.** `QUIP_NO_UPDATE_CHECK=1` turns off the background check,
  the prompt, and the background work in `update_cli::on_launch` (the Git
  source check and applying a queued update) for that process. Any
  non-empty value other than `0` or `false` counts. An explicit `quip update`
  still runs. The Git updater is unaffected unless the variable is set.
- **CI.** A non-empty `CI` other than `0` or `false` turns off the crates.io
  check and prompt. The Git updater's behaviour in CI does not change.
- **Skip.** Per version, in the cache file.

## `quip update` on a crates.io install

`quip update` without `--from-binary` currently answers `up_to_date` on a
crates.io install with a user service, which is wrong once releases exist.
With this design:

1. If an update is already queued, apply it (existing behaviour).
2. Otherwise fetch the index now, ignoring the 24-hour interval but sending
   `If-None-Match`, and update the cache.
3. If `select` finds a newer release, ignoring `skipped`, run install,
   inspect, verify and hand over as above, with Cargo's output on stderr. No
   prompt is shown and nothing is re-executed. The final JSON on stdout keeps
   today's shapes: the service status, `{"state":"queued","reason":"busy"}`,
   or `{"state":"up_to_date"}`.

`QUIP_NO_UPDATE_CHECK` and `CI` do not apply, since the user asked. Without an
owned service the command still installs. The Git path and `--from-binary`
are unchanged.

## Code layout

| File | Change |
|---|---|
| `crates/quip-cli/src/cargo_install.rs` (new) | Tracker types and parsing moved from `source_update.rs`: `CargoInstall`, `tracked(root) -> io::Result<Option<Tracked>>` (package, version, source, flags), `InstallKind::classify(source)`, and `CargoInstall::push_flags(&mut Command)`, the flag builder both updaters use |
| `crates/quip-cli/src/source_update.rs` | Uses `cargo_install`. `build` gets its argv from a testable `build_command`. `sha256` and `run` become `pub(crate)`. No behaviour change |
| `crates/quip-cli/src/release_update.rs` (new) | Index parsing, `select`, rustc probe, `Cache` (load, `due`, locked merge-write), `refresh`, the launch gate, `before_chat`, and the install sequence shared with `quip update`. Tests in `release_update/tests.rs`, as the crate's other modules do |
| `crates/quip-cli/src/update_cli.rs` | `install_binary` and `spawn_background_update` extracted; PATH-entry-equals-candidate rule; `QUIP_NO_UPDATE_CHECK` in `on_launch`; crates.io branch in `run` |
| `crates/quip-cli/src/main.rs` | `mod cargo_install; mod release_update;` and one call in `run_chat` |
| `crates/quip-cli/Cargo.toml` | `reqwest = { version = "0.12.28", default-features = false, features = ["rustls-tls"] }`, `semver = "1.0.28"`; both already in `Cargo.lock` |
| `crates/quip-tui/src/update_prompt.rs` (new) | `Offer { current, latest, command, page }`, `Choice { UpdateNow, NotNow, Skip, Quit }`, `async fn ask(&Offer) -> Result<Choice, TuiError>`, and the pure `lines(offer, selected)` and `key(selected, KeyEvent)` it is built from. The TUI learns nothing about Cargo or crates.io, and its dependency tree does not change |
| `crates/quip-tui/src/lib.rs` | `pub mod update_prompt;` |
| `crates/quip-runtime/src/settings.rs` | Doc comment on `auto_update` only |
| `README.md`, `docs/development.md`, `docs/progress.md` | One paragraph each. The README text goes in its own paragraph, away from the install line the release branch rewrites |

Expected size: about 150 lines moved into `cargo_install.rs`, 350 new lines in
`release_update.rs`, 150 in `update_prompt.rs`, and 60 changed in
`update_cli.rs`, before tests.

## Test plan

No test touches the network or the owner's install. Tests use temporary
`HOME`, `CARGO_HOME`, state and config directories (`QUIP_HOME`,
`QUIP_CONFIG_HOME` or `--state-dir`/`--config-dir`) and fixture trackers and
index bodies. Unit tests of pure functions use synthetic versions such as
`1.4.0`; tests that need the running version read `env!("CARGO_PKG_VERSION")`
and derive "next" by incrementing its patch number, so no test hard-codes the
workspace version.

**Tracker and install kind** (`cargo_install`):
- crates.io in both forms, Git (main, `?branch=main`, `?rev=`, `?tag=`),
  `path+file://`, `registry+file://` and another sparse registry, each
  classified as in the table.
- No tracker, malformed JSON, no package owning `quip`, two owners, and a
  different package owning `quip`: Unknown.
- A crates.io entry whose version differs from the running version: no
  prompt. A non-writable `<root>/bin`: no prompt.
- The flag builder with each of `features`, `all_features`,
  `no_default_features`, `profile` and `target`, and the full crates.io argv
  in order.
- Regression guard for the owner's install: `source_update`'s Git build argv
  is identical to the argv before the refactor, and the existing
  `source_update` tests pass unchanged.

**Index and selection** (`release_update`):
- Yanked versions are dropped; lines with another `name`, a bad `vers`, or bad
  JSON are skipped; a body with no usable line is an error.
- Ordering by SemVer precedence with the lines shuffled (`0.10.0` beats
  `0.9.0`); build metadata ignored; nothing newer gives `None`.
- Pre-releases ignored for a stable current version and offered for a
  pre-release current version, including the final release.
- `rust_version` filtering with `1.89` against `rustc` 1.88.0 and 1.89.0, a
  nightly `rustc`, a three-part `rust_version`, and an unknown `rustc`.
- `rustc --version` parsing for stable, beta, nightly and garbage output.

**HTTP** (fake server on 127.0.0.1, URL passed as a parameter):
200 with `ETag`; 304 after `If-None-Match`; no `If-None-Match` when the cache
has no releases; 404; a server that stalls past a shortened timeout; a body
over the cap; the `User-Agent` header.

**Cache:**
round trip; missing, corrupt, oversized and future-`version` files read as
empty; `due` at 23 h, 24 h, a future timestamp, and within an hour of a
failed attempt; a 304 keeps releases; a merge-write from a stale snapshot
keeps a `skipped` written in between; skipping 0.1.3 replaces 0.1.2 and a
newer release is offered again.

**Gates:** a pure `gate(Context)` test per row of the gate table, with every
other condition passing, plus the all-pass case.

**`update_cli`:** extend
`cli_publication_refuses_a_path_replaced_during_service_activation`: a PATH
entry equal to the candidate is accepted and left untouched, and an unrelated
PATH entry is still refused. `QUIP_NO_UPDATE_CHECK` stops `on_launch` before
it spawns anything. Service activation itself is covered by the runtime's
existing `service/update` tests with fake managers; no test registers a
launchd or systemd job.

**Prompt** (`quip-tui`): exact text of `lines` for each selection; truncation
at 40 columns; `key` for Up and Down at both ends, Enter, `1` to `3`, Escape,
Ctrl-C, Ctrl-D and an ignored key.

**PTY** (`crates/quip-cli/tests/update_prompt.rs`): the `terminal()` and
`drain()` helpers move from `tests/print/model_flags.rs` to
`tests/support/pty.rs` and both files use them. Each case hard-links
`CARGO_BIN_EXE_quip` (copying if the link fails) to `<tmp>/cargo/bin/quip`
under `CARGO_TARGET_TMPDIR`, writes a crates.io tracker entry for the running
version, writes a fresh cache offering "next", serves a fake daemon socket
as `model_flags.rs` does, removes `CI` from the environment, sets
`HTTPS_PROXY` and `ALL_PROXY` to `http://127.0.0.1:9` so a stray request fails
locally, and puts only a fixture directory, `/usr/bin` and `/bin` on `PATH`.
Every case asserts that `attempted_at_ms` did not change, which shows no
request was made.
- The prompt shows both versions; `2` opens the alternate screen and leaves
  the cache unchanged.
- `3` records `skipped`; a second launch goes straight to the alternate
  screen.
- No prompt with `QUIP_NO_UPDATE_CHECK=1`, with `CI=true`, with
  `auto_update = false`, with a Git tracker entry, and under `--print`.
- `1` with a fixture `cargo` script that records its arguments and exits 101:
  the failure text appears, the tracker and launcher are unchanged, and Enter
  opens the chat.
- `1` with a fixture `cargo` that rewrites the tracker to "next" and installs
  a `bin/quip` script that answers `--version` with "next" and otherwise
  `exec`s the real test binary: the recorded arguments are the expected argv,
  the process is re-executed with `QUIP_UPDATED_FROM`, no second prompt
  appears, and the alternate screen opens.

**Live smoke**, run once by hand and recorded in `docs/progress.md`: an
`#[ignore]` test gated on `QUIP_LIVE_INDEX=1` fetches
`https://index.crates.io/qu/ip/quip-cli` with the real client, with temporary
state, and checks that a 200 parses or a 404 is classified as no releases.

**Gates before merging:** the workspace checks in `docs/development.md` on
Rust 1.100.0 and 1.89.0, the isolated TUI build and dependency-tree checks,
and `cargo package --workspace --list` to confirm the new files are packaged.

## Alternatives considered

- **Build in a temporary root, then publish a symlink**, as the Git updater
  does. The daemon would switch before the CLI, so there would be no skew
  interval, and a failed activation would leave the old CLI on PATH. But
  `.crates2.json` would keep naming the old version, so `cargo install
  --list` would be wrong and a later manual `cargo install quip-cli` would
  replace the symlink with a file the service does not know. The owner's
  request specifies `cargo install --locked quip-cli@<version>` with the PATH
  entry kept, which this design follows.
- **A detached checker process** (`quip __update-check`) would survive a
  chat closed within the first seconds. A once-a-day request that retries on
  the next launch does not need it, and it would add a hidden subcommand.
- **Prompt inside the chat screen** as a modal. Cargo's output would then
  need its own view, and a chat would already be attached to the daemon that
  is about to restart. Asking before the chat starts matches Codex and keeps
  the chat screen unchanged.
- **Asking only once per day for "Not now".** See the open questions.

## Open questions for the owner

1. **Release notes link.** The prompt links the crates.io page for the
   version, which always exists but shows the README, not changes. Will
   releases have GitHub tags (`v0.1.2`) with release notes, or a
   `CHANGELOG.md`? Either would be a better link.
2. **How often "Not now" asks again.** This design asks at every launch until
   the user updates or skips, which is what Codex does and what the request
   lists. Quip is opened often (`quip`, `resume`, `continue`), so a 24-hour
   pause after **Not now** may suit it better. That would be one more cache
   field.
3. **Skew interval.** The in-place install updates the CLI before the daemon.
   While active turns drain, a chat opened from another terminal fails if the
   release changed `PROTOCOL_VERSION`. Is that acceptable, or should crates.io
   updates build in a temporary root first, at the cost of a stale
   `cargo install --list`?
