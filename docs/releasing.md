# Releasing

Two rules govern every release:

- **Only on the owner's go-ahead.** Nobody bumps the version, publishes to
  crates.io, pushes a release tag or creates a GitHub release until the owner
  says that version is ready.
- **Every crates.io release has a matching GitHub release.** It uses the tag
  `vX.Y.Z` on the commit that was published and the notes from that version's
  section of [CHANGELOG.md](../CHANGELOG.md). Until 1.0, the GitHub release is
  marked as a pre-release.

The Git install (`cargo install --git https://github.com/sam0x17/quip quip-cli`)
follows `main` and is not affected by releases.

## What is published

Every crate in the workspace shares one version, and a release publishes the
twelve crates below together, dependencies first. `cargo publish --workspace`
works out this order itself:

| Order | Crate | Workspace dependencies |
| --- | --- | --- |
| 1 | `quip-types` | none |
| 2 | `quip-secrets` | none |
| 3 | `quip-external-session` | none |
| 4 | `quip-external-config` | `quip-types`, `quip-secrets` |
| 5 | `quip-store` | `quip-types` |
| 6 | `quip-codex-pipe` | `quip-external-config` |
| 7 | `quip-models` | `quip-types`, `quip-external-config`, `quip-secrets`, `quip-external-session`, `quip-codex-pipe` |
| 8 | `quip-tools` | `quip-types` |
| 9 | `quip-agent` | `quip-types`, `quip-external-session`, `quip-secrets`, `quip-store`, `quip-models`, `quip-tools`; for tests, `quip-external-config` |
| 10 | `quip-runtime` | every crate above except `quip-codex-pipe`, which it reaches through `quip-models` |
| 11 | `quip-tui` | `quip-types`, `quip-runtime` |
| 12 | `quip-cli` | `quip-types`, `quip-runtime`, `quip-tools`, `quip-models`, `quip-tui`; for tests, `quip-external-session` and `quip-store` |

The crates in rows 1 to 3 have no workspace dependencies and can go in any
order among themselves, as can rows 4, 5 and 8. `quip-codex-pipe` (row 6)
needs `quip-external-config`, and `quip-models` (row 7) needs both.

`quip-cli` builds the `quip` command, which is the whole product: the daemon,
the terminal client and the exec helper are the same binary, and setup
downloads its pinned backends at run time. Its crates.io page is the
repository README.

Cargo reads build profiles only from the manifest at the root of the build.
The workspace's `[profile.release]` (thin LTO, one codegen unit, stripped
symbols) therefore applies to the Git install but not to
`cargo install quip-cli` from crates.io, which builds with Cargo's default
release profile. That binary is larger and may be slightly slower. The fresh
install in step 7 checks the build crates.io users get.

Each package ships its unit tests and the integration tests that run from the
package alone. Integration tests that read the repository's shared
`fixtures/`, build the example extension, share another crate's test support
or scan the repository's files need the workspace, so the crate's `include`
list leaves them out with a `!tests/...` pattern, and Cargo drops their targets
from the packaged manifest; CI runs them from the workspace. A unit test that
reads a shared fixture returns early when the fixture is missing outside a Git
checkout. CI checks that every `include_str!`, `include_bytes!` and `#[path]`
module in a package names a file in that package, and the package rehearsal in
step 3 runs each package's tests from its archive.

`examples/hello-extension` (`quip-hello-extension`) is not published. It is an
example for extension authors to copy, no published crate depends on it, and
it builds against the published `quip-tools` SDK like any other extension.
`crates/quip-inject-eval` (`quip-inject-eval`), the prompt-injection
evaluation harness, is not published either; `publish = false` keeps
`cargo publish --workspace` from packaging it.

The workspace's test harnesses, `quip-test-support` and `quip-bench`, are not
published either. They take the workspace version but set `publish = false`,
so `cargo publish --workspace` skips them, and the package rehearsal in step 3
never packages them. A published crate may name a harness only as a
development dependency with a path and no version, which Cargo strips when it
packages the crate; CI refuses any other dependency on one.

## Before a release

1. The owner has approved this version.
2. The Checks workflow passed on every job, macOS included, for the `main`
   commit being released. Pushes run only the Linux jobs, so start a run by
   hand for that commit, which runs both platforms, and wait for it:

   ```sh
   gh workflow run checks.yml --repo sam0x17/quip --ref main
   gh run list --repo sam0x17/quip --workflow checks.yml --branch main \
     --event workflow_dispatch --limit 1
   ```

3. You are on a clean checkout of that commit, and the owner has run
   `cargo login` on this machine. Never print, copy or commit the token in
   `~/.cargo/credentials.toml`.

## Steps

1. **Version.** Set `workspace.package.version` in `Cargo.toml` and the
   version of every `quip-*` entry under `[workspace.dependencies]`. Also update
   the `quip-types` requirement that `quip-external-config` and `quip-tools`
   declare directly, and the `quip-tools` dependency snippets in
   `crates/quip-tools/README.md` and `examples/hello-extension/README.md`. CI
   fails if a `quip-*` dependency snippet in the documentation names another
   version. Then refresh the lockfile, which changes only the workspace
   entries:

   ```sh
   cargo update --workspace
   ```

2. **Changelog.** Move the entries under `## [Unreleased]` in
   `CHANGELOG.md` into a new `## [X.Y.Z] - YYYY-MM-DD` section, leave an empty
   `## [Unreleased]` above it, and update the comparison links at the bottom.
   If the version's section already exists, as `## [0.1.0] - Unreleased` did,
   replace `Unreleased` with the release date (YYYY-MM-DD) instead. Use
   absolute `https://github.com/sam0x17/quip/...` URLs in the section: step 6
   copies it into the GitHub release, where relative links do not resolve.

3. **Commit and check.** Commit both as `Release X.Y.Z`, push it to `main`,
   start the Checks workflow by hand for it as in step 2 of the list above,
   and wait for every job, macOS included, to pass. Then rehearse the
   packages and the upload:

   ```sh
   python3 scripts/rehearse-packages.py
   RUSTUP_TOOLCHAIN=1.89.0 python3 scripts/rehearse-packages.py
   dry_run="$(mktemp -d)"
   CARGO_TARGET_DIR="$dry_run" cargo publish --workspace --dry-run --locked
   rm -rf "$dry_run"
   ```

   The rehearsal packages every published crate, runs each package's tests from
   its archive and installs `quip-cli` from a temporary local registry. The dry
   run packages each crate, builds its library and binaries (not its tests)
   against the packages before it, and stops short of uploading. Fix any
   warning, such as a yanked dependency in `Cargo.lock`, before going on. The
   exception is Cargo's "ignoring test ... is not included in the published
   package" for each test that a crate's `include` list leaves out.

   On macOS the dry run, which builds each binary in the dev profile, the
   rehearsal's tests and `cargo test` also print a known, harmless linker
   warning for the debug `quip` binary: "ld: __eh_frame section too large (max
   16MB) to encode dwarf unwind offsets in compact unwind table, performance
   of exception handling might be affected". The debug binary's `__eh_frame`
   is about 17.7 MB, past the 16 MB that compact unwind entries can point
   into, so for some functions the unwinder searches `__eh_frame` instead.
   Only the speed of a panic's unwinding or a backtrace in a debug build can
   suffer; nothing is miscompiled. The release binary's `__eh_frame` is about
   3.6 MB and its build prints no such warning (checked with ld-27106.1 on
   2026-12-12), so no linker flag is changed for it. A release build that
   prints it is a change to look into.

   The dry run unpacks the packages under `~/.cargo/registry/src/`, in a
   directory whose name Cargo derives from the target directory's path, and a
   later dry run in the same target directory reuses those sources even when
   the packages changed since. It can then build a crate against an older copy
   of its dependency and fail, or pass, on it. Run the dry run in a target
   directory that no earlier dry run used, as the commands above do, or first
   delete the `quip-*` directories under `~/.cargo/registry/src/-*/`.

4. **Publish.**

   ```sh
   cargo publish --workspace --locked
   ```

   Cargo uploads the crates in dependency order and waits for each to appear
   in the index before uploading the crates that need it.

   crates.io limits how fast one account can create new crates: at the time of
   writing, a burst of about five and then one every ten minutes. New versions
   of existing crates have a much higher limit. A first release, or a release
   that adds a crate, can therefore stop with `429 Too Many Requests` and a time
   to retry after. Nothing is lost: wait until then and publish the rest,
   excluding the crates that already went up, since crates.io refuses a version
   that exists:

   ```sh
   cargo publish --workspace --locked --exclude quip-types --exclude quip-secrets
   ```

   `cargo info quip-NAME@X.Y.Z` shows whether a crate's version is in the
   index. Repeat until all twelve crates are published.

5. **Tag.** Tag the commit that was published and push the tag:

   ```sh
   git tag -a vX.Y.Z -m "Quip X.Y.Z"
   git push origin vX.Y.Z
   ```

6. **GitHub release.** Mirror the crates.io release with the same tag and the
   changelog section as its notes, which is why its links must be absolute.
   Keep `--prerelease` until 1.0:

   ```sh
   awk '/^## \[X.Y.Z\]/{found=1; next} found && /^## \[/{exit} found' CHANGELOG.md > /tmp/quip-notes.md
   gh release create vX.Y.Z --repo sam0x17/quip --verify-tag --prerelease \
     --title "Quip X.Y.Z" --notes-file /tmp/quip-notes.md
   ```

7. **Check what users see.**
   - The crates.io badge in the README shows X.Y.Z, and the README renders on
     the [`quip-cli` page](https://crates.io/crates/quip-cli) with its logo
     and badges.
   - docs.rs built every library crate; its build list is at
     `https://docs.rs/crate/quip-tools/X.Y.Z/builds`. `quip-cli` has no
     library, so docs.rs documents nothing for it.
   - The CI badge reports `main` as passing.
   - A fresh install works, without touching your own installation:

     ```sh
     root="$(mktemp -d)"
     cargo install --locked quip-cli --version X.Y.Z --root "$root"
     "$root/bin/quip" --version
     rm -rf "$root"
     ```

## Yanking

Yank a version only when installing it fails or using it can lose data or
expose secrets. Yank every crate of that version, since they are released
together:

```sh
cargo yank --version X.Y.Z quip-cli   # and each other quip-* crate
```

A yank stops new dependency resolution from choosing the version; existing
lockfiles and installs keep working, and `cargo yank --undo` reverses it.
Release a fixed patch version as usual. Never reuse a version number. Keep the
GitHub release and tag, and add a line at the top of its notes saying that the
version was yanked and why.
