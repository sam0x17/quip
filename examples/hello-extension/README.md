# quip-hello-extension

A minimal native extension for [Quip](https://github.com/sam0x17/quip). It is a
workspace example and is not published. It depends only on the SDK feature of
`quip-tools`:

```toml
quip-tools = { version = "0.1.0-alpha.1", default-features = false, features = ["sdk"] }
```

The extension offers:

- the model tool `greet` (seen by the model as `ext__hello__greet` when the
  extension is configured as `hello`), which takes a `name` and an optional
  cancellable `delay_ms`;
- the slash command `/hello [name]`;
- the panel `status`, which `/hello` returns with the greeting count, the last
  name, and the chat's working directory.

Quip runs one process per chat, so the greeting count is per chat. The process
starts the first time the chat uses it and stops after 60 idle seconds, when its
settings change, or when the daemon stops.

## Try it

Build the binary, add it to the global settings file (`~/.quip/settings.toml`,
or the `--config-dir` you pass to Quip), and enable it:

```sh
cargo build --release -p quip-hello-extension
```

```toml
[extensions.hello]
command = "/absolute/path/to/target/release/quip-hello-extension"
```

```sh
quip extension enable hello
quip extension status hello
```

Open a chat and type `/hello Ada`, or ask the model to greet someone. Quip shows
the command output and the panel in the transcript. They do not enter the
model's context.

## Fault modes

Tests start the binary with `--fault=crash-on-tool`, `--fault=hang-on-tool`,
`--fault=malformed-on-tool`, `--fault=undeclared-panel`, or
`--fault=hang-on-command` to check how a host handles a broken extension. Do
not pass them in a real configuration.

## Tests

```sh
cargo test -p quip-hello-extension
```

The tests drive the binary through `quip_tools::native::extension`, the host
that the daemon uses. The runtime's daemon tests in
`crates/quip-runtime/tests/turn_execution/extensions.rs` build this example and
run it through real chats.
