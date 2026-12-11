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
short.

A resolver hands the credential values it holds, whatever their names, to
`KnownSecrets::with_credentials` in a `Credentials` set. Values go in and
never come back out: the set has no accessor, its `Debug` output shows only
names, and its values are zeroed on drop. `is_credential_header` decides which
custom header values count: a header whose name has a credential segment
(`x-api-key`, `helicone-auth`) or whose value is a scheme word before a token
or a token shape. A routing header such as `x-portkey-provider: anthropic` is
left alone, because tool output can hold a file the model edits next.

The crate depends only on `regex`, `aho-corasick` and `zeroize`, so the
runtime client and the TUI can use it without the server crates;
`quip-agent` re-exports it as `quip_agent::secrets`.
