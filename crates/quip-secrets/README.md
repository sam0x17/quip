# quip-secrets

> Part of [Quip](https://github.com/sam0x17/quip), a local coding agent. To install Quip, run
> `cargo install --locked quip-cli`. This crate serves Quip's own crates, and
> its API may change in any 0.x release.

The one secret-redaction rule Quip applies to text that leaves a transcript:
imports, exports, the summaries Quip writes, and the titles `quip session
external list` prints.

- **Known values.** The values of environment variables whose names look like
  credentials are replaced wherever they occur with `<redacted:NAME>`.
- **Token shapes.** API keys, GitHub and Slack tokens, AWS access key ids,
  JWTs and private key blocks are replaced with `<redacted>` in all text.
- **Generic patterns.** `Bearer …` and `api_key = …` are replaced only in text
  Quip generates.

A text cut from a longer one can also lose a tail that may be a secret cut
short. The crate depends only on `regex` and `aho-corasick`, so the runtime
client and the TUI can use it without the server crates; `quip-agent`
re-exports it as `quip_agent::secrets`.
