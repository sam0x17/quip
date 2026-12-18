# Update check for crates.io installs

Status: implemented on `work/update-check`. It answers the owner's request:
"at launch check for updates and ask the user if they want to install,
similar to what codex does". The findings of the design review and of the
implementation review are applied or answered; the
[dispositions](#review-dispositions) are listed at the end.

Quip 0.1.0 will be published as the crate `quip-cli` (binary `quip`) and
installed with `cargo install --locked quip-cli && quip setup`. Before this
change a crates.io install had no updater: the source updater in
`source_update.rs` follows only a Cargo Git install of the official
repository. Now a crates.io install checks the index in the background at
most once a day. When a newer release exists, the next interactive chat
launch asks whether to install it. **Update now** builds the release with
`cargo install`, moves the user service to it when the service runs this
install's build, installs it over the `quip` command and continues into the
chat on the new binary.

Git installs keep the source updater exactly as it was. They never contact
crates.io and never show the prompt. Path builds, development builds and
installs this code cannot identify never prompt either. Nothing depends on
the workspace version: the running version is `env!("CARGO_PKG_VERSION")`,
and tests derive "the next release" from it.

## Behaviour

1. On an interactive chat launch of a crates.io install, Quip reads a small
   cache file. It never waits for the network.
2. If the cache is more than a day old, a background thread fetches the
   crates.io sparse index entry for `quip-cli` (5 second timeout) and updates
   the cache. The chat starts at the same time.
3. If the cache lists a release newer than the running version that the user
   has not skipped, Quip asks before the chat opens. A release found by
   today's background check is therefore offered at the next launch, as in
   Codex.
4. **Update now** runs `cargo install --locked quip-cli@<version>`, with the
   flags of the original install, into a temporary root, with Cargo's own
   progress in the terminal. When the new binary starts, the user service
   switches to it once no turn is active, if the service runs this install's
   build. Cargo then installs the same build over the `quip` command, offline,
   which takes seconds, and Quip replaces its own process with the new
   binary, keeping its arguments.
5. **Not now** opens the chat and asks again at the next launch. **Skip this
   version** records the version and asks again only for a newer one.

## Install kinds

Cargo records every `cargo install` in `<root>/.crates2.json`, where `<root>`
is the install root (`CARGO_INSTALL_ROOT`, `install.root`, or `CARGO_HOME`,
default `~/.cargo`). Each key is a package ID such as
`quip-cli 0.1.0 (sparse+https://index.crates.io/)`. Its value records the
installed `bins`, `version_req`, `features`, `all_features`,
`no_default_features`, `profile` and `target`. `cargo_install.rs` parses it
for both updaters.

Detection starts from the running executable, not from `PATH`:

1. `std::env::current_exe()` is canonicalized, because macOS reports the path
   as invoked and Linux the resolved file. It must end in `bin/quip`; its
   grandparent, an absolute path, is the root. A symlinked launcher such as
   `/usr/local/bin/quip -> ~/.cargo/bin/quip` resolves to Cargo's file on
   both systems. On Linux, the executable of a replaced launcher reads
   `... (deleted)`, which does not resolve, so it is not an install.
2. `<root>/.crates2.json` must name exactly one package whose `bins` include
   `quip`, and that package must be `quip-cli`.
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
   copied over the launcher, and a launcher another install replaced while
   this process ran.
5. `<root>/bin` must be writable by the current user. A root that needs
   `sudo` would only produce a failing update.

Detection reads one small file and calls `access`; it never hashes the
executable.

A recorded `version_req` is ignored for crates.io installs. Cargo records one
for `quip-cli@0.1.2`, which is the command **Update now** runs, so treating it
as a pin would silence every later prompt. The Git updater still treats it as
a pin.

The owner's install reaches step 3 and stops at the Git row. Its launcher is
either Cargo's file, whose tracker entry is Git, or a symlink into
`~/.quip/service/bin/<digest>/quip`, which resolves to a path that does not
end in `bin/quip`. Neither reads the cache or the network.

## Finding the latest release

The index entry is `https://index.crates.io/qu/ip/quip-cli` (the sparse
index places a name of four or more characters at
`<first two>/<next two>/<name>`). The body is newline-delimited JSON, one
object per published version:

```json
{"name":"quip-cli","vers":"0.1.2","deps":[...],"cksum":"...","features":{},"yanked":false,"rust_version":"1.89","v":2}
```

A line is usable when it is a JSON object with `name == "quip-cli"` and a
`vers` that parses as SemVer. Usable lines that are not yanked become the
release list. Other lines are skipped, so a future index format degrades to
"no release found". A body with no usable line is an error. A body whose
every release is yanked lists none.

`index::select(releases, current, rustc)` picks the offer:

- Candidates are strictly greater than `current` by SemVer precedence
  (`Version::cmp_precedence`, which ignores build metadata). File order does
  not matter.
- If `current` has no pre-release tag, pre-releases are ignored. A
  pre-release `current` sees every newer version, so a beta user is offered
  the next beta and the final release.
- If the user's `rustc` is known, a candidate whose `rust_version` is newer is
  ignored. Versions compare as `major.minor[.patch]` with a missing patch
  read as 0, and a beta or nightly `rustc` counts as its base version. An
  unparseable `rust_version` is left to Cargo.
- The highest remaining candidate wins.

The background check runs `rustc --version` in Quip's state directory with a
5 second timeout, so a `rust-toolchain.toml` in the launch directory does not
choose the compiler. It sets `RUSTUP_AUTO_INSTALL=0`, so a
`rust-toolchain.toml` above the state directory that names a missing
toolchain makes the probe fail instead of making rustup download it. The result is cached; if the probe fails, `rust_version`
is not used for filtering and Cargo refuses an incompatible release at install
time. The `rustc` recorded in `.crates2.json` is not used: it describes the
compiler at install time.

The request uses `reqwest` 0.12 with `rustls-tls`, the version and features
`quip-models` already uses, so `Cargo.lock` gains no package. It sends only
`User-Agent: quip/<version>` and, when the cache holds an `ETag`,
`If-None-Match`. It honours the usual proxy variables, follows no redirects,
sends no `Referer`, uses a 3 second connect timeout and a 5 second total
timeout, and streams at most 16 MiB of body. Each index line carries the
release's dependency list, so that leaves room for thousands of releases.

| Response | Cache result |
|---|---|
| 200 with a usable body | Replace `releases` and `etag`; set `checked_at_ms` |
| 304 | Keep `releases`; set `checked_at_ms` |
| 404, 410 or 451 (not published, or removed; Cargo treats them alike) | `releases = []`, no `etag`; set `checked_at_ms` |
| Timeout, connection or TLS error, any other status, oversized or unusable body | Keep everything; set `last_error` |

All of these are silent. Quip has no logging framework, so the short,
control-character-free `last_error` in the cache stands in for a debug log.

## Cache

Location: `<state>/release-update/` (mode 0700), in `RuntimePaths::state`
(`~/.local/share/quip` by default, or `QUIP_HOME`, or `--state-dir`). Quip
checks, prompts and writes there only when `<state>/binding.json` exists. A
state directory no daemon has bound must stay free of unknown files, or
`quip setup` and `quip daemon run` refuse to bind it.

`check.json` (mode 0600):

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
answer stays right after an update changes the installed version, after a
304, and for a pre-release.

- **Freshness.** A check is due when `checked_at_ms` is missing, a day old,
  or in the future (the clock moved back), and `attempted_at_ms` is missing,
  an hour old, or in the future.
- **Writes.** Every write is a read-modify-write under an exclusive lock on
  `check.lock`: the new file goes to `check.json.tmp`, is synced and renamed
  into place, and the directory is synced. Writers hold the lock, so one
  temporary name suffices and a leftover from an interrupted write is
  replaced. A **Skip this version** chosen in another terminal during a fetch
  survives the fetch's merge.
- **One refresh at a time.** The background check takes `refresh.lock` with
  `try_lock` and skips if another process holds it. Under the cache lock it
  then rechecks that a check is due and records `attempted_at_ms` before the
  request, so several launches at once fetch once, and a launch that exits
  mid-request does not make the next one retry immediately.
- **Releasing locks.** All three locks are `flock`s, and Quip unlocks each
  before closing its file. A process another thread is starting (with
  `posix_spawn`, or `fork` until `exec`) holds a copy of every open file
  description, close-on-exec ones included, so closing alone would leave the
  lock held until that process's `exec`: tens of milliseconds on a loaded
  machine, long enough for another Quip to find it busy.
- **Reads.** The launch reads without the lock. Rename makes each read see a
  whole file. A missing, oversized (over 256 KiB), unparseable or
  other-`version` file reads as empty: no prompt, and a check is due.
- **Skips.** `skipped` holds one version. An offer at or below it is
  suppressed, so if the skipped release is later yanked, the older one is not
  offered again. A newer release is offered.

## Watching a build

In an interactive terminal, `quip update` shows the current phase on
stderr. During compilation the bar estimates time remaining from the
mean of up to eight successful builds. With no samples it uses ten
minutes. A longer build switches to elapsed time. This is a time
estimate, independent of how many packages Cargo has compiled.
The check, wait for active turns and offline install are excluded.

Quip keeps durations in private files under the state directory,
`update-source-times.json` for Git and `update-release-times.json` for
crates.io. Missing or unreadable samples never prevent an update.
A second terminal can follow the current update, including a Git build
that started in the background. It receives the elapsed time and
estimate from the installer. Each terminal draws its own animation.
Redirected stderr receives text only. The JSON result stays on stdout.

## Launch sequence

`main::run_chat` already decides between print mode and the terminal client:
`--print`, `--json`, or a non-terminal stdin or stdout goes to print mode.
Subcommands (`rpc`, `daemon`, `mcp`, `setup`, `update`, `settings` and the
rest) never reach `run_chat`. The new call sits on the terminal path, after
the Git updater's launch hook:

```
run_chat (interactive TUI launch only)
 └─ update_cli::automatic::watch(&paths)               (Git source updates, queued updates)
 └─ release_update::before_chat(&paths)                (cannot fail)
     1. gate: opt-outs, bound state, install kind, setting  (small local reads)
     2. cache = Store::load(release-update/check.json)
     3. if cache.due(now): refresh on a detached thread     (network + rustc probe)
     4. offer = select(releases, current, rustc), unless <= skipped
     5. if offer and the process was not started by Update now (--updated-from):
          update_prompt::ask(&offer)
            Not now     -> continue
            Skip        -> record skipped; continue
            Ctrl-C      -> exit 130 without opening the chat
            Update now  -> install sequence (below); on success the process is replaced
 └─ quip_tui::run_with_settings(...)
```

`before_chat` runs its work in a Tokio task and returns `()`: an error opens
the chat, and a panic in the task is caught by the join. So nothing in the new
code can stop the chat or keep the Git updater, which already ran, from
delivering a fix.

The refresh runs on its own thread with a current-thread runtime, which the
process never joins. `reqwest` resolves names with `getaddrinfo` on a blocking
thread that its timeout cannot cancel, and dropping a runtime waits for its
blocking threads, so a check on the chat's runtime could hold up quitting on a
network with slow DNS. If the chat exits or the process re-executes before
the check finishes, the next launch retries after an hour. The confirmation
request of **Update now** and the request of `quip update` run the same way,
and the caller awaits the answer over a channel.

Gates, cheapest first:

| Condition | Check | Prompt |
|---|---|---|
| Print mode, non-terminal stdin or stdout, or any subcommand | never reached | never reached |
| `QUIP_NO_UPDATE_CHECK` set, non-empty, not `0` or `false` | no | no |
| `CI` set, non-empty, not `0` or `false` | no | no |
| `<state>/binding.json` missing | no | no |
| Not a crates.io install of the running version (table above) | no | no |
| Settings say `auto_update = false`, or the settings file exists but cannot be read (a missing file means the default, on) | no | no |
| `--updated-from <version>` given (this process was started by **Update now**) | yes | no |
| No offer, or the offer is at or below `skipped` | yes | no |

The existing PTY tests launch `target/debug/quip`, which does not end in
`bin/quip`, so they never see the prompt.

The marker is a hidden argument rather than an environment variable, because
everything the chat starts would inherit a variable: the external editor,
clipboard helpers, a shell opened from them, and the environment snapshot a
new session records. A `quip` started from any of those would then never ask.
The argument applies to the process it is given to. Every release must keep
accepting it, because the release before it passes it.

## The prompt

`quip_tui::update_prompt` draws a small inline block in the normal screen
before the chat enters the alternate screen, with the TUI's `TerminalGuard`
in `Regular` mode and `draw_inline`. It knows nothing about Cargo: the caller
formats the versions, the command and the link. It works the same with
`--tui-mode regular`, and nothing is added to the chat screen.

```

 Update available: Quip 0.1.0 -> 0.1.2
 Release: https://github.com/sam0x17/quip/releases/tag/v0.1.2

→ 1. Update now           runs cargo install --locked quip-cli@0.1.2
  2. Not now              ask again next launch
  3. Skip this version    ask again when a newer version is out

 ↑↓ navigate · enter select · 1-3 choose · escape not now
```

The block uses the roles the model selector uses, `accent` for the title and
the selected row and `muted` for detail and the hint, but with the palette's
fallback ANSI styles. The chat probes the terminal's colors and applies
appearance settings only once it starts; probing here would leave OSC
replies for the chat to read as keys.

Keys:

| Key | Result |
|---|---|
| Up, Down | Move the selection; it stops at the first and last rows |
| Enter | Choose the selected row (initially **Update now**) |
| `1`, `2`, `3` | Choose that row at once |
| Escape | **Not now** |
| Ctrl-C, Ctrl-D, or SIGINT | Leave Quip without opening the chat (exit status 130); nothing is recorded |
| Anything else, including Ctrl-Z | Ignored |

Keys typed before the prompt appears were meant for something else. The
prompt discards pending terminal input when it opens (`tcflush`), and ignores
Enter and digits for 300 ms after it first draws, so a quick second Enter
after `quip` cannot start an update. A resize redraws the block, and long
lines are truncated to the terminal width. A terminal that reports no size is
drawn at 80 by 24. **Not now** and **Skip this version** erase the block, so
the scrollback stays clean. **Update now** replaces it with
` Updating Quip 0.1.0 -> 0.1.2` and restores cooked mode so Cargo can draw its
own progress.

## Update now

1. **Lock.** Quip takes `release-update/install.lock` with `try_lock` and
   holds it until it exits or re-executes. If another Quip holds it, Quip
   prints `Another Quip is installing an update. Opening the chat on Quip
   0.1.0.` and opens the chat.
2. **Already updated?** If the tracker no longer records a crates.io install
   of the running version, an update from another terminal finished first.
   Quip prints `Quip 0.1.2 was installed from another terminal.` and
   re-executes the launcher without the marker, so that release decides for
   itself whether to offer another.
3. **Still published?** Quip asks the index again with `If-None-Match`, which
   costs a few seconds at most, and updates the cache. If the release is no
   longer listed (yanked, or a 404 because the crate was removed), it reports
   that and offers to open the chat. A failed request leaves the question to
   Cargo.
4. **Build.** Quip watches for SIGINT and reads who owns the user service
   (step 6). Holding the install lock, it removes every `build-*` directory
   in `release-update/`: no other install can be running, so each was left
   by one that was killed, for example by the SIGHUP of a closed terminal,
   SIGTERM, a crash or a power loss. Then it runs, with the flags from the
   tracker in the same order as the Git updater:

   ```
   cargo install --locked --root <state>/release-update/build-XXXX/root
         --target-dir <state>/release-update/build-XXXX/target
         [--profile P] [--target T] [--all-features] [--no-default-features]
         [--features a,b] quip-cli@<version>
   ```

   `<version>` is the `Display` of a parsed `semver::Version`, so index data
   cannot add an argument. Cargo runs in Quip's state directory, so a
   project's `rust-toolchain.toml` does not choose the compiler, with stdin
   from `/dev/null`, and with stdout and stderr inherited, so its progress bar
   and errors appear as for a manual install. It stays in the terminal's
   foreground process group, so Ctrl-C reaches it; Quip's own handler keeps
   Quip running to report, and forwards SIGINT to Cargo in case it came from
   elsewhere. A Cargo killed by SIGINT, or one that fails while a Ctrl-C is
   pending, counts as cancelled, because Quip can see Cargo's exit before its
   own signal. The temporary root's `bin` directory is put first on Cargo's
   `PATH`, which silences Cargo's "add this directory to your PATH" warning.
   When `CARGO_HOME` is unset and the root holds `config.toml`, `config` or
   `registry/`, Cargo runs with `CARGO_HOME=<root>`, so an install made with a
   custom Cargo home keeps its source replacement, registries and proxies.
   Nothing installed changes in this step.
5. **Inspect and verify.** The temporary tracker must record `quip-cli
   <version>` from crates.io, and the built `quip --version` must print one
   line within 30 seconds: `quip <version>`, as 0.1.0 does, or `quip
   <version> (<detail>)`, where the detail is the source commit, a
   packager's `QUIP_BUILD_COMMIT` or `unknown`, as a build from crates.io
   says. Another release, an empty detail or a second line fails. The first
   run of a freshly linked binary on macOS includes a security scan. Later
   releases keep this line's form, since a release with this check refuses
   any other. The check runs in its own process group, so a Ctrl-C reaches
   only Quip, which stops the check and cancels. Quip checks once more for a
   pending Ctrl-C before step 6.
6. **Hand over to the service.** Only when `<config>/service/owner.json`
   exists and the service runs this install's build. Before step 4, Quip
   reads the service status and hashes the launcher: the service's current
   or previous executable must be the generation
   `<config>/service/bin/<SHA-256 of the launcher>/quip`. That holds after
   `quip setup` from this install and after each update, because both Cargo
   passes copy one build; the previous generation covers a retry after a
   failed step 7. A service that runs another build, such as a Git install
   sharing the state and configuration directories, is left alone, so two
   installs never take the daemon from each other. Quip builds a
   `ServiceManager` whose executable is the built binary, never from
   `current_exe()`, and calls `ServiceManager::update`.
   It stages the binary in the generation store by its digest, drains the
   daemon, starts the new generation, checks readiness, and restores the
   previous generation if the new one fails. A busy daemon makes it remove
   its record and refuse; Quip then prints once:

   ```
   Waiting for active turns to finish before restarting the Quip daemon.
   Press Ctrl-C to cancel the update.
   ```

   and retries every 5 seconds, as `quip update --wait` does. Success
   requires the reported executable to be the generation named by the
   built binary's SHA-256. The update queue and the PATH publication of the
   Git updater are not used.
7. **Install over the launcher.** The same `cargo install` runs again with
   `--offline`, `--root <root>` and the same target directory and
   environment. Step 4 filled the registry cache with the index entries and
   crates this needs, so a network failure after the service switched cannot
   stop it. Every artifact is already built, so it takes seconds, writes
   `.crates2.json`, and puts the same bytes on `PATH` as a regular file. The
   tracker must then record the release.
8. **Continue.** The build directory is removed. Quip prints
   `Quip 0.1.2 is ready.` and replaces its process (`CommandExt::exec`) with
   `<root>/bin/quip`, passing the original `argv[0]`, then the hidden
   `--updated-from <old version>`, then the original arguments. The marker
   keeps the new process from asking even if something leaves an offer in
   the cache. The chat opens on the new client and daemon.

Without an owned service (a foreground daemon, or no `quip setup` yet), step
6 is skipped, and step 8 prints
`Quip 0.1.2 is installed. Restart your Quip daemon to use it.` instead. With
a service that runs another build, step 6 is skipped and step 8 prints
`Quip 0.1.2 is installed. The Quip service runs a different Quip build, so it
was not restarted.`

### Changes to `update_cli`

- `automatic::watch` checks at launch and every five minutes while a
  terminal chat is open. It starts `quip update --automatic --wait`
  only for an install that may follow the official main branch
  (`source_update::follows_main`, which reads the tracker of the `PATH`
  entry the Git updater would use and never hashes the launcher), or when an
  update is already queued. An install it cannot read is checked, as before.
  A crates.io install no longer starts it.
- `run` takes the crates.io branch only without `--automatic` and
  `--from-binary`, and only when no update is queued, so the background process
  never builds a crates.io release.
- `manager` and `busy` are shared with the crates.io updater.
  `verify_destination`, `publish` and the queue are unchanged.

### Version skew

The daemon switches before the `quip` command, so for the seconds that step
7 takes, a chat opened in another terminal runs the old client against the
new daemon. A release that changes `PROTOCOL_VERSION` makes that chat fail
with the existing message; opening it again after the update works. If step
7 fails, which offline means a local cause such as a full disk, the daemon
runs the new release and the command the old one; Quip says so and names the
`cargo install` command that finishes the update.
Open chats are disconnected when the daemon restarts and reconnect, as after
a Git update.

## Failure handling

A failure before step 6 changes nothing. A failure in or after step 6 is
reported with what it changed, and Quip exits without opening the chat.

| Failure | Message (stderr) | Then |
|---|---|---|
| Index unreachable, timeout, bad status or body (background) | none | Cache records `last_error`; retry in an hour |
| `cargo` not on PATH | `Update failed: cargo was not found on PATH. Quip 0.1.0 is unchanged.` | `Press Enter to open the chat, or Ctrl-C to quit.` |
| The service status or the launcher cannot be read | `Update failed: could not read the Quip service (<error>). Quip 0.1.0 is unchanged.` | Same |
| `cargo install` fails (network, compile error, incompatible `rustc`) | `Update failed: cargo install exited with status 101. Quip 0.1.0 is unchanged.` | Same; Cargo's error is already on screen |
| The release was yanked, or the index answers 404 | `Quip 0.1.2 is no longer available on crates.io. Quip 0.1.0 is unchanged.` | Same |
| Ctrl-C during the build, the check of the new binary, or while waiting for active turns | `Update cancelled. Quip 0.1.0 is unchanged.` | Exit 130 |
| The temporary tracker records something else | `Update failed: Cargo recorded <package> instead of quip-cli 0.1.2. Quip 0.1.0 is unchanged.` | Enter opens the chat |
| The new binary fails `--version`, or prints neither `quip 0.1.2` nor `quip 0.1.2 (<detail>)` | `Update failed: Quip 0.1.2 did not start (<detail>). Quip 0.1.0 is unchanged.` | Enter opens the chat |
| Service activation fails | `Update failed: the Quip daemon could not switch to 0.1.2: <error>` (the runtime's error says whether the previous generation was restored) | Exit 1 |
| The service reports another generation, or a pending one | `Update failed: the Quip service did not activate 0.1.2. Run quip daemon status to check it.` | Exit 1 |
| Installing over the launcher fails, or Ctrl-C during it | `The Quip daemon now runs 0.1.2, but installing the quip command failed: <reason>. Run cargo install --locked quip-cli@0.1.2 to finish.` (without a service: `Installing Quip 0.1.2 over the quip command failed: ...`) | Exit 1 |
| `exec` fails | `Quip could not restart itself: <error>. Run quip again.` | Exit 1 |

After a failure the prompt appears again at the next launch, because nothing
was skipped. Running Update now again after a failed step 7 rebuilds, finds
the service already on that binary, and finishes.

A build directory survives only when Quip is killed during the update, by
SIGHUP when its terminal closes, SIGTERM, a crash or a power loss. The next
**Update now** or `quip update` removes it (step 4). Quip does not catch
SIGHUP or SIGTERM to clean up at once: Tokio never removes a signal handler,
so after a failed update the chat would open in a process that ignores both.

## Settings and opt-outs

- **Setting.** The existing `auto_update` key (default `true`;
  `quip settings set auto_update false`) controls the check and the prompt for
  crates.io installs, as it controls the Git updater. Its checkbox in
  `/settings` keeps the label **Automatic Quip updates**: a Git install
  installs updates without asking, and a crates.io install checks and asks.
  A label that names only the check would understate the Git case. Its apply
  class stays `client`. A separate `[updates] check` key was rejected:
  the settings schema refuses keys it does not know, so a file containing it
  would stop an older build's daemon after a rollback.
- **Environment.** `QUIP_NO_UPDATE_CHECK=1` turns off the crates.io check and
  prompt for that process. Any non-empty value other than `0` or `false`
  counts. It does not change the Git updater, which `auto_update` controls,
  and an explicit `quip update` still runs.
- **CI.** A non-empty `CI` other than `0` or `false` turns off the crates.io
  check and prompt. The Git updater's behaviour in CI does not change.
- **Skip.** Per version, in the cache file.

## `quip update` on a crates.io install

Without `--from-binary`, with no update queued and a bound state directory,
`quip update` on a crates.io install:

1. Takes the install lock, or fails with "another Quip is installing an
   update". If the tracker no longer records the running version, it fails
   with "Quip 0.1.2 was installed from another terminal; run quip update
   again".
2. Fetches the index now, ignoring the daily interval but sending
   `If-None-Match`, and updates the cache. A failed request is an error.
3. If `select` finds a newer release, ignoring `skipped`, runs steps 4 to 7
   with Cargo's output on stderr, always waiting for active turns. Nothing is
   re-executed. stdout gets the service status as JSON,
   `{"state":"installed","version":"0.1.2"}` without a service,
   `{"state":"installed","version":"0.1.2","service":"unchanged"}` when the
   service runs another build, or `{"state":"up_to_date"}`.

`QUIP_NO_UPDATE_CHECK` and `CI` do not apply, since the user asked. The Git
path and `--from-binary` are unchanged.

## Code layout

| File | Contents |
|---|---|
| `crates/quip-cli/src/cargo_install.rs` | Tracker types and parsing moved from `source_update.rs`: `CargoInstall` and its `flags()`, `quip_owner(root)`, `root_of(launcher)`, `Origin::of(source)`, and `Tracked::is_crates_io_release(version)` |
| `crates/quip-cli/src/source_update.rs` | Uses `cargo_install`. The Git build's argv comes from a testable `build_command`. `follows_main` is detection's tracker half. `sha256` and `run` are `pub(crate)`. No behaviour change |
| `crates/quip-cli/src/release_update.rs` | Detection, the launch gate, `before_chat`, the detached thread that runs index requests, the background refresh, and the `quip update` entry |
| `crates/quip-cli/src/release_update/index.rs` | Index parsing, `select`, the `rustc` probe, and the HTTP request to an `Endpoint` |
| `crates/quip-cli/src/release_update/cache.rs` | `Cache` (freshness, offer, recording answers) and `Store` (the directory, locked merge-writes, refresh and install locks, build directories) |
| `crates/quip-cli/src/release_update/install.rs` | `Request::prepare` (lock, other terminal, confirmation) shared by both drivers, the service owner check, the two-pass install, the service hand-over, re-execution, and the interactive and `quip update` drivers |
| `crates/quip-cli/src/update_cli.rs` | `automatic::watch` checks Git installs only; `may_install_release` routes `run` to the crates.io branch; `manager` and `busy` shared |
| `crates/quip-cli/src/main.rs` | `mod cargo_install; mod release_update;`, the hidden `--updated-from` argument, and one call in `run_chat` |
| `crates/quip-cli/Cargo.toml` | `reqwest` 0.12.28 (`rustls-tls`) and `semver` 1.0.28, both already in `Cargo.lock`; `termios` for the test pseudo-terminal |
| `crates/quip-tui/src/update_prompt.rs` | `Offer`, `Choice`, `ask`, `pause`, and the pure `lines` and `key` they use. The TUI's dependency tree is unchanged |

## Tests

No test touches the network or the owner's install. Tests use temporary
state, config and Cargo roots, fixture trackers and index bodies, and derive
"next" from `CARGO_PKG_VERSION`.

- **Tracker** (`cargo_install`): each source in the install-kind table; no
  tracker, malformed JSON, no owner, two owners, another package owning
  `quip`, and an ID without a source; the flag builder in order; `root_of`;
  `is_crates_io_release` against version, build metadata, source and name.
- **Git regression guard** (`source_update`): the Git build's argv and
  environment are exactly those from before the refactor; `follows_main` for
  the default branch, `?branch=main`, a pinned revision, a crates.io entry,
  and a `version_req`. The existing `source_update` tests pass unchanged.
- **Index** (`release_update::index`): yanked and unusable lines, an
  all-yanked body, bodies with no usable line; precedence ordering with build
  metadata; pre-releases for stable and pre-release `current`; `rust_version`
  against older, equal, newer, nightly and unknown compilers; `rustc
  --version` parsing. Against a loopback server, with the proxy turned off:
  200 with `ETag`, 304 after `If-None-Match`, 404, 410, 451, 500, a redirect
  not followed, an unusable body, the `User-Agent`, a stalled server with a
  shortened timeout, a body over 16 MiB, and a refused connection.
- **Cache** (`release_update::cache`): no files in an unbound state
  directory; round trip and modes; corrupt, other-version and oversized files
  read as empty; `due` at 23 and 24 hours, in the future, and within an hour
  of an attempt; recording each answer; a merge keeps a skip written in
  between; skips suppress the skipped release and older ones; one refresh
  and one install lock at a time, each free once dropped even while another
  descriptor shares its file; a new build directory removes those a killed
  install left and keeps other files.
- **Gate and refresh** (`release_update::tests`): every gate row against the
  real `gate` with a fake environment, including unreadable settings, a
  development build of another version, a missing or malformed tracker, a
  non-writable root, symlinked and dotted launchers, and a launcher
  symlinked into the generation store. A due refresh records the attempt,
  releases, `ETag` and compiler, and sends `If-None-Match` a day later; a
  fresh cache, a held refresh lock, and an hour after a failed attempt make
  no request; the background thread returns at once against a stalled
  server, with a stub compiler probe, and records the timeout.
- **Before the build** (`release_update::tests`, loopback index): **Update
  now** builds the offer while it is listed and when the request fails, and
  stops when it was yanked or the index answers 404; a held install lock and
  an install from another terminal stop both drivers before any request;
  `quip update` fails on a failed request, reports up to date for an older
  list and a 404, and picks the newest release despite a skip.
- **Install** (`release_update::install`): the full Cargo argv with every
  flag, and the offline second pass; the `CARGO_HOME` rule; a Cargo killed by
  SIGINT, or failing with a Ctrl-C pending, is a cancel; the service follows
  only when its current or previous generation is the launcher's digest; the
  JSON result of `quip update`; the `--version` line with and without a
  build detail, and another release, a malformed detail or extra lines
  refused; the busy retry loop, Ctrl-C while waiting,
  and a non-busy failure, with the runtime's `ServiceStatus` and
  `ServiceError`; and a service manager built from the candidate after the
  launcher was renamed over and removed.
- **Routing** (`update_cli`): only a manual `quip update` with nothing queued
  takes the crates.io branch; `--automatic`, `--from-binary`, a pending queue
  and an unreadable queue do not.
- **Arguments** (`main`): the hidden `--updated-from` parses before a new
  chat, `resume`, `continue` with flags, chat flags with a prompt, and `--`.
- **Prompt** (`quip-tui`): the exact text for each selection; Up and Down at
  both ends, Enter, `1` to `3`, Escape, Ctrl-C, Ctrl-D, Ctrl-Z, Alt and key
  releases; Enter and digits ignored before the prompt is armed.
- **PTY** (`crates/quip-cli/tests/update_prompt.rs`, sharing
  `tests/support/pty.rs` with the print tests): the test binary is hard-linked
  into a temporary Cargo root with a crates.io tracker entry and a fresh cache
  offering "next". Every proxy variable names a local listener that records
  and drops requests. Cases: Enter typed before the prompt is ignored and `2`
  opens the chat with the cache unchanged; `3` records the skip and the next
  launch does not ask; `QUIP_NO_UPDATE_CHECK`, `CI` and `--updated-from` do
  not ask, and an unbound state directory gets no update files; `-p` in a
  terminal and `-p` with piped input, against a due cache, neither ask nor
  write the cache nor send a request while the client waits for the daemon;
  `quip update --automatic` and `--from-binary` send no request, while
  `quip update` sends one and fails without an answer; a fake `cargo` that
  exits 101 leaves the tracker and launcher unchanged, removes the build and
  one a killed install left, and Enter opens the chat; SIGINT to the process
  group, as a terminal sends it, while Cargo stalls and while the new
  binary's `--version` stalls, prints "Update cancelled", exits 130, and
  leaves the tracker, the launcher and no build directory; a fake `cargo`
  that installs a script answering `--version` as "next (unknown)", as a
  build from crates.io does, runs twice with the
  expected argv, the second offline with the same target directory, updates
  the tracker and launcher, and the chat opens on the script, which receives
  `--updated-from <version>` before the original arguments. The **Update
  now** cases that reach the confirmation show exactly one proxied `CONNECT
  index.crates.io:443` each.
- **Live smoke**: an `#[ignore]` test gated on `QUIP_LIVE_INDEX=1` fetches the
  real index entry once and accepts a parsed list or a 404. Its result is in
  `docs/progress.md`.

## Review dispositions

The design review's findings, in its order:

1. **In-place install broke the replace-after-validation rule (high).**
   Applied: two passes, temporary root first, service before the launcher.
2. **`current_exe()` after Cargo's rename fails on Linux (high).** Applied:
   the manager is built from the candidate; a unit test renames and removes
   the launcher first. The update queue is not used, so no binary reads a
   record another version wrote.
3. **The background `--automatic` process would build crates.io releases
   (medium).** Applied: `run` excludes `--automatic`, and `automatic::watch` starts
   the periodic check only for a possible Git install or a queued update.
4. **`quip restart` advice during skew (medium).** Resolved by removing the
   drain-length skew; the remaining window is step 7.
5. **Writing into an unbound state directory (medium).** Applied: everything
   requires `binding.json`, and unit and PTY tests check that nothing is
   written otherwise.
6. **Quitting could wait for DNS (medium).** Applied: detached thread with
   its own runtime; a test checks the launch returns at once against a
   stalled server.
7. **SIGINT killed Quip with Cargo (medium).** Applied: the handler is
   registered before Cargo starts and lasts until exit or `exec`; the
   temporary root removes the half-installed window.
8. **No cross-process coordination (medium).** Applied: refresh lock with the
   attempt recorded first, install lock, and the "already installed" case.
9. **The Git install's exposure (medium).** Applied: `before_chat` returns
   `()` and catches panics through a task join, and runs after `automatic::watch`;
   `verify_destination` is unchanged; `QUIP_NO_UPDATE_CHECK` does not touch
   the Git updater.
10. **Unresolved launchers (low).** Applied: canonicalized executable,
    absolute root, `CARGO_HOME=<root>` rule.
11. **Typed-ahead keys (low).** Applied: `tcflush` plus a 300 ms arming
    delay; PTY test.
12. **Palette roles (low).** Fallback roles are accepted explicitly.
13. **Index edge cases (low).** Applied: all-yanked lists none; 410 and 451
    as 404; 16 MiB streamed cap; skips suppress older offers; a confirmation
    request before Cargo.
14. **Test hygiene (low).** Applied: the HTTP endpoint takes its proxy policy
    and tests turn it off; PTY tests clear `QUIP_NO_UPDATE_CHECK`, `CI`,
    `NO_PROXY` and `CARGO_HOME`; the hand-over loop and manager construction
    have unit tests. (The re-execution marker later became the hidden
    `--updated-from` argument; the PTY tests pass it.)
15. **Smaller points (nit).** Applied: 30 second verification, stdin from
    `/dev/null`, the checkbox label, no redirects, and the README disclosure.

The implementation review of `cb24892f` (2026-12-10), in its order:

1. **Build directories left by a killed install (medium).** Applied: under
   the install lock, a new build removes every other `build-*` directory.
   Catching SIGHUP and SIGTERM was not done: Tokio keeps a signal handler for
   the life of the process, so the chat that opens after a failed update
   would ignore both signals.
2. **The second pass used the network after the service switched
   (medium).** Applied: it runs with `--offline` from the registry cache the
   first pass filled. Keeping the build directory after a failed step 7 was
   not done: offline, that step fails only for local reasons, and a kept
   directory would need its own reuse rule beside the sweep of finding 1.
3. **The hand-over moved a service another install owns (low).** Applied:
   before the build, the service's current or previous executable must be
   the generation named by the launcher's SHA-256. Otherwise the update
   installs over the launcher and leaves the service alone, and says so.
4. **Ctrl-C during verification, and Cargo's exit seen first (low).**
   Applied: Ctrl-C stops the check and cancels, a pending one is checked
   before the hand-over, and a Cargo killed by SIGINT, or failing with a
   Ctrl-C pending, is a cancel.
5. **Test gaps (low).** Applied: both drivers take an `Endpoint`, and unit
   tests against the loopback index cover the other terminal, the yanked and
   removed release, lock contention, the digest check, `quip update`'s
   answers and its JSON. Routing has a unit test; PTY tests cover `-p` in a
   terminal and with piped input, `quip update --automatic`, `--from-binary`
   and a manual `quip update`, and Ctrl-C during the build and the check.
6. **Repeated launcher and tracker checks (nit).** Applied:
   `cargo_install::root_of` and `Tracked::is_crates_io_release` replace the
   three copies of the launcher-to-root step and the repeated tracker test.
   In the Git updater, a launcher ending in `bin/quip` always has a
   grandparent, so its unreachable error became "not an install".
7. **Requests on the chat's runtime (nit).** Applied: the confirmation and
   `quip update`'s request run on a detached thread like the refresh.
8. **`QUIP_UPDATED_FROM` leaked into children (nit).** Applied: the marker is
   the hidden `--updated-from` argument. Removing the variable at the top of
   `main` needs `unsafe`, which the workspace forbids. A re-execution after
   another terminal's update passes no marker, since that binary may be any
   release.
9. **The `rustc` probe could install a toolchain (nit).** Applied:
   `RUSTUP_AUTO_INSTALL=0`, and `spawn_refresh` takes the probe, so the test
   passes a stub.
10. **`--target` equal to the host (nit).** Not changed. In the release
    profile, `build-override` already compiles build scripts, proc macros
    and their dependencies unoptimized, so a crate that is both a build and a
    runtime dependency is compiled twice with or without `--target`, and
    leaving the flag out would save little. With `--target`, `RUSTFLAGS`
    do not reach build scripts, which matters only to users who set it.
    Leaving it out would need a host probe beside the `rustc` one, and a
    crates.io exception to the flag builder the Git updater shares, whose
    argv must not change.
11. **Checkbox label (nit).** Applied: the label is **Automatic Quip
    updates** again, as on `main`.
12. **Verification (info).** No change needed.

## Open questions for the owner

1. **Release notes link.** Resolved: every crates.io release is mirrored by a
   GitHub release tagged `vX.Y.Z` with that version's changelog section as
   its notes (`docs/releasing.md`), so the prompt links
   `https://github.com/sam0x17/quip/releases/tag/v<version>`.
2. **How often "Not now" asks again.** Quip asks at every launch until the
   user updates or skips, which is what Codex does and what the request
   lists. Quip is opened often (`quip`, `resume`, `continue`), so a 24-hour
   pause after **Not now** may suit it better. That would be one more cache
   field.
