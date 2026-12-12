# Codex 0.175.0 fixtures

Behaviour of Codex 0.175.0 that Quip's Codex resolver reproduces. Every
credential here is a placeholder that the tests replace with a synthetic
sentinel.

## Files

- `providers.json`: provider and credential resolution, one case per
  provider-table field and credential source (`name`, `base_url`,
  `openai_base_url`, `chatgpt_base_url`, `env_key` with
  `env_key_instructions`, `experimental_bearer_token`, `auth`, `aws`,
  `gateway_oauth`, `wire_api`, `query_params`, `http_headers`,
  `env_http_headers`, `requires_openai_auth`, `stream_idle_timeout_ms`,
  Quip's `credential_env`, `CODEX_API_KEY`, the built-in `openai`, `ollama`,
  `lmstudio`, `amazon-bedrock` and `gcp` providers, `CODEX_OSS_PORT` and
  `CODEX_OSS_BASE_URL`), the destination guards, FedRAMP keys, provider
  tables in `requirements.toml`, and the files and keys Codex refuses to
  start with (a syntax error in any layer, a key of the wrong type, and an
  invalid table that is not the selected one). The expectations follow the
  0.175.0 source: `model-provider-info/src/lib.rs` (built-in providers, the
  table merge, `validate`), `model-provider/src/auth.rs` (credential order,
  `uses_fedramp_api_key`), `model-provider/src/provider.rs`
  (`resolve_api_provider`), `config/src/config_toml.rs` (reserved ids, empty
  names, `aws`), `config/src/loader/mod.rs` (fatal parse errors),
  `config/src/model_provider_requirements.rs` (required tables replace the
  layers'), `http-client/src/chatgpt_hosts.rs` (the ChatGPT hosts) and
  `core/src/config/mod.rs` (`openai_base_url`, `chatgpt_base_url`). They
  were not observed with a real credential: no model call was allowed. The
  refusals that a `config.toml` alone can show were also run offline against
  the real binary, which exited with a configuration error for each, and
  accepted a negative `model_context_window`, an empty
  `experimental_bearer_token` and a Bedrock table that sets only `aws`.
  `quip-external-config/tests/codex_credentials.rs` runs every case.
- `profiles.json`: how Codex reads profiles (EP §15 Q19), observed with the
  real 0.175.0 binary. `--profile <name>` reads
  `$CODEX_HOME/<name>.config.toml`; Codex refuses to start while the user
  config has `profile = "<name>"` or, for the selected profile, a
  `[profiles.<name>]` table; a `[profiles.<other>]` table is never read; a
  syntax error in the user or selected profile file, a provider key of the
  wrong type and a reserved provider id each stop Codex, while an `openai`
  table at Codex's default values does not. `tests/codex_credentials.rs`
  checks Quip against every case, and the opt-in
  `real_codex_reads_profiles_as_the_fixture_records` re-runs them against a
  real `codex` named by `QUIP_TEST_REAL_CODEX`. `checked_with` lists the
  versions that gate passed on, 0.175.0 and 0.177.3, and must equal
  `codex::TESTED_CODEX_VERSIONS`. The gate runs a newer patch of one of
  them, as an auto-updated Codex brings, with an "untested version" note on
  stderr, and fails for any other version until it passes there and the
  version joins both lists. The offline tests keep using these 0.175.0
  cases.

## How `profiles.json` was captured

The real 0.175.0 binary ran `codex [--profile <name>] debug prompt-input hi`
once per case (`--profile` applies only to runtime commands, and
`debug prompt-input` loads the full configuration without a model call).
Each run had a fresh `HOME`, `CODEX_HOME`, `TMPDIR` and working folder, a
cleared environment, every proxy variable pointing at a closed loopback
port, and, on macOS, a `sandbox-exec` profile that denied all outbound
network except Unix sockets. The `CODEX_HOME` held only the case's files and
no credential. Only the exit status and the first line of stderr were kept;
where that line starts with a temporary path, `stderr_contains` keeps the
part after it.
Codex wrote `installation_id`, `.sandbox_migration` and its bundled skills
into the throwaway home. On December 12, 2026 the gate ran the same cases
against the installed 0.177.3, which gave the recorded exit status and
stderr for every one.
