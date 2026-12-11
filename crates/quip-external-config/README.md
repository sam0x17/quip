# quip-external-config

> Part of [Quip](https://github.com/sam0x17/quip), a local coding agent. To install Quip, run
> `cargo install --locked quip-cli`. This crate serves Quip's own crates, and
> its API may change in any 0.x release.

Pure resolvers for what the user's Claude Code and Codex would pick up.

Every function works over injected inputs: an `Fs` for file reads, an
`EnvView` snapshot of the environment, and a `Spawner` for the only commands
of these CLIs Quip may run (`claude --version`, `codex --version` and
`codex debug models --bundled`, each with a fresh, empty, owner-only temporary
home). One more command, `claude auth status --json`, runs with the user's
real configuration, so a spawner runs it only when built with
`allow_explicit_queries`. Explicit checks such as `quip provider check` and
doctor build one, and so does the settling of an Anthropic profile on disk,
which Claude Code puts after its claude.ai login
(`ClaudeCredentials::settle_profile`). Its stderr is scrubbed with the
resolution's known secrets (`Scrubber`) and cut to 512 bytes.
The crate has no Tokio and no HTTP and reads no environment of its own; only
process timeouts and the credential cache (below) read a clock.

- Claude Code: the config directory, the user and managed settings layers as
  Claude Code 2.1.340 reads them (a wrong-typed `model`, `availableModels`,
  `apiKeyHelper` or `env` drops the whole file, and an `env` value that is not
  a string becomes the string Node's `process.env` makes of it), the
  effective environment (settings `env` beats the shell, an empty string
  removes a variable, and `CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST` keeps
  settings from choosing the provider), model aliases and `[1m]`, the working window and compaction
  threshold, each model's output limit, efforts and image tier,
  `availableModels`, the 200K/400K/1M context choices, the effort, output and
  caching knobs, the `auth status` parser and the transport rule (direct
  Messages API, the Claude-session transport, or guidance).
- Codex: `CODEX_HOME`, the system, user, managed and trusted
  `.codex/config.toml` project layers, the legacy `profile` error, the
  effective provider, the model catalog, the default model and Codex 0.175's
  context-window formula.

Settings and TOML files are read through allowlists: keys that can hold
credentials are never deserialized, whether or not the `credentials` feature is
enabled. Parse errors become `ConfigError` values that carry a file label, a
line, a column and a kind, never the library's message, because those messages
can quote the offending line.

The `credentials` feature adds credential selection for the external
providers. The credential, endpoint and transport `env` entries of the user and
managed settings are read straight into `Secret` values, which zero their
buffer on drop and have no `Display`, `Clone` or `Serialize`; their `Debug` is
`Secret(<redacted>)`. The resolver fills `Authorization: Bearer` and
`x-api-key` independently, refuses a slot or custom header value holding
`sk-ant-oat` from any source, answers everything else with an EP §4.5 reason
code, and names the credential, endpoint and transport variables that come
from user settings, for which a Claude-session transport loads them. Only `quip-models`'
external HTTP layer may call `Secret::expose`; the workspace `clippy.toml`
refuses it elsewhere. Clients (the runtime's `client` module and the TUI) must
not enable the feature; CI checks that, and the tests run with it on and off.

The feature also adds the credential commands (`command`): Claude Code's
`apiKeyHelper`, which fills each header slot the environment leaves empty, a
Codex provider's `[auth]` command, and `ant auth print-credentials
--access-token` for an Anthropic profile. Resolution only describes them as
a `CredentialValue::Command`; the HTTP layer runs one when a request needs
its value. A run gets stdin from `/dev/null`, its own process group, which
the timeout kills whole, `PATH` without empty, `.` or relative entries and a
fixed working directory (`$HOME`, or the Codex table's `cwd`, else
`CODEX_HOME`). Standard output, at most 64 KiB, goes straight into a
`Secret`; standard error is scrubbed and cut to 512 bytes, and only one line
of it reaches an error. `CredentialCache` keeps each command's value for its
TTL, refresh interval or JWT `exp`, runs it again after a rejection, runs one
process at a time per command and environment, stops a helper after three
failed runs, and remembers the last four values for redaction.
