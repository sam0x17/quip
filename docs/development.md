# Development

The workspace is an implementation in progress. These checks cover the Rust
foundation and synthetic fixtures; passing them does not establish Pi feature
parity, managed installation, or inference qualification. The
[implementation plan](implementation-plan.md) defines those gates.

Use Rust 1.100.0 for development, as pinned in `rust-toolchain.toml`. The minimum
supported Rust version (MSRV) is 1.89.0, and every crate uses edition 2024. Install
Rust through rustup, plus the platform's C compiler and linker. The store builds
its bundled SQLite dependency. No model, GPU, Node.js, or Python inference
environment is needed for the foundation checks.

```sh
rustup toolchain install 1.100.0 --profile minimal --component rustfmt --component clippy
rustup toolchain install 1.89.0 --profile minimal
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo check --workspace --all-targets --all-features --locked
cargo test --workspace --all-targets --all-features --locked
cargo test --workspace --doc --all-features --locked
RUSTDOCFLAGS='-D warnings' cargo doc --workspace --no-deps --all-features --locked
cargo +1.89.0 check --workspace --all-targets --all-features --locked
cargo +1.89.0 test --workspace --all-targets --all-features --locked
cargo +1.89.0 test --workspace --doc --all-features --locked
```

Keep `Cargo.lock` checked in. Dependency updates must pass on both compilers;
raising the MSRV requires an explicit change to the workspace metadata, CI,
and this document.

## Development turns

Build the CLI with `cargo build -p strapon --locked`. The foreground daemon can
use an existing Qwen-compatible endpoint without installing or controlling its
backend. Use separate development state and config directories:

```sh
export STRAPON_HOME="$(mktemp -d /tmp/strapon-dev.XXXXXX)"
export STRAPON_CONFIG_HOME="$STRAPON_HOME/config"
target/debug/strapon daemon run \
  --endpoint http://127.0.0.1:8000/v1/chat/completions \
  --tokenizer-endpoint http://127.0.0.1:8000/v1/tokenize
```

If authentication is required, add `--auth-env VARIABLE_NAME`; the value is read
from that environment variable and never passed in command arguments. Omitting
`--endpoint` keeps the daemon in journal-only mode. The tokenizer URL is optional
and must match the backend's rendered chat template; without it, context sizing
uses the labeled conservative estimate.

In another terminal with the same two directory variables, run `strapon session
new --cwd /absolute/project/path`, followed by `strapon session prompt SESSION_ID
'task text'`. Use the built binary's path if it is not on PATH. The prompt command
prints a receipt and disconnects; the daemon continues inference and tool work.
`run show RUN_ID`, `run list`, and `session history SESSION_ID` inspect progress.
`session append` only appends history and does not start inference.

`run cancel RUN_ID` journals a pause request, then signals execution. Its receipt
does not claim that cleanup has already finished. `run resume RUN_ID` acquires a
new execution epoch after the previous actor retires; uncertain tool effects must
be reconciled first. These commands accept an explicit `--epoch` when a caller
needs to reject state changes since an earlier observation. Automatic goal
continuation, interactive streaming display, and managed services remain later
milestones.

## Feature boundaries

Run these commands separately from a workspace build. Workspace feature
unification can enable the runtime server through the CLI and hide an unwanted
dependency in the client configuration.

```sh
cargo check -p strapon-runtime --no-default-features --features client --all-targets --locked
cargo check -p strapon-tools --no-default-features --features sdk --all-targets --locked
cargo tree -p strapon-runtime --no-default-features --features client --edges normal --prefix none --format '{p} features=[{f}]' --locked
cargo tree -p strapon-tools --no-default-features --features sdk --edges normal --prefix none --format '{p} features=[{f}]' --locked
```

Repeat the two checks with `cargo +1.89.0` when changing features or dependencies.
The runtime's normal client dependency tree must exclude `strapon-store`,
`strapon-agent`, and `strapon-models`. The SDK must also exclude
`strapon-runtime`, the MCP client, and native search/process libraries. CI verifies
these trees and checks that only the requested root feature is enabled. Keep the
dependency exclusions current as native tools and MCP gain dependencies; the SDK
must stay usable without either implementation.

## CI and packaging

[Checks](../.github/workflows/checks.yml) runs on macOS 15 ARM64 and Ubuntu 24.04
x86_64 with Rust 1.100.0 and 1.89.0. It verifies the runner architecture, builds
and tests the workspace, and checks the client and SDK configurations. Formatting,
Clippy, and rustdoc use the development compiler. The small dependency and
package inspectors use the hosted runner's Python 3 standard library.

Every crate inherits `publish = false`. CI inspects resolved package metadata,
checks version requirements on local path dependencies, and lists each package's
files. It requires source targets, README, and the MIT license, and rejects files
outside the declared source/test and package-metadata paths. To inspect the same
inputs locally:

```sh
cargo metadata --locked --no-deps --format-version 1
cargo package --workspace --list --locked --allow-dirty
```

`--allow-dirty` permits content inspection during development; it does not
publish or build an archive. These checks do not prove that the crates build
independently after packaging. A later gate will stage their versioned
dependencies in a temporary local registry and build the packaged artifacts in
dependency order. Do not run `cargo publish` or enable publication without the
user's authorization.

Crate packages currently include their own `src/` and `tests/` directories.
Repository-level fixtures are not included. Tests that depend on those fixtures
will need fixture staging or a separate nonpublished test runner for the package
rehearsal.

## Fixtures and live qualification

Use synthetic sessions and fake providers for automated tests. Keep temporary
runtime state outside the working tree or under ignored `.local/`; never point a
test at a live installation's state directory. The
[Pi baseline](baseline-parity.md) records the fixture source and expected
projection behavior. Its committed fixtures can be consumed without installing
Pi; recapturing them requires the pinned Pi and Node versions recorded there.

Model downloads, backend installation, live browser checks, long-context tests,
memory measurements, and NVIDIA qualification run separately from this workflow.
Passing CPU-only CI makes no claim about the Mac's 1M-token profile or Linux
inference support. Record hardware, versions, commands, and measured results for
those gates as the plan requires. Keep credentials, private chats, connection
details, model weights, and runtime databases out of Git and crate contents.
