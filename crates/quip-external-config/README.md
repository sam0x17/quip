# quip-external-config

> Part of [Quip](https://github.com/sam0x17/quip), a local coding agent. To install Quip, run
> `cargo install --locked quip-cli`. This crate serves Quip's own crates, and
> its API may change in any 0.x release.

Pure resolvers for what the user's Claude Code and Codex would pick up.

Every function works over injected inputs: an `Fs` for file reads, an
`EnvView` snapshot of the environment, and a `Spawner` for the only commands
Quip may run (`claude --version`, `codex --version` and
`codex debug models --bundled`, each with a fresh, empty, owner-only temporary
home). The crate has no Tokio, no HTTP, no clock and reads no environment of
its own.

- Claude Code: the config directory, the user and managed settings layers, the
  effective environment (settings `env` beats the shell, an empty string
  removes a variable), model aliases and `[1m]`, and the working window and
  compaction threshold.
- Codex: `CODEX_HOME`, the system, user, managed and trusted
  `.codex/config.toml` project layers, the legacy `profile` error, the
  effective provider, the model catalog, the default model and Codex 0.175's
  context-window formula.

Settings and TOML files are read through allowlists: keys that can hold
credentials are never deserialized, whether or not the `credentials` feature is
enabled. Parse errors become `ConfigError` values that carry a file label, a
line, a column and a kind, never the library's message, because those messages
can quote the offending line.

The `credentials` feature is reserved for the external providers and adds no
code yet. Clients (the runtime's `client` module and the TUI) must not enable
it; CI checks that.
