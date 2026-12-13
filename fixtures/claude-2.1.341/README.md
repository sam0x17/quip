# Claude Code 2.1.341 fixtures

Observed behaviour of Claude Code that Quip's Claude resolver and the fake
`claude` CLI (`fixtures/fake-cli/claude`) reproduce. Every credential here is
synthetic.

The files were captured with 2.1.340 (`captured_with` in the JSON files) and
are pinned to 2.1.341, the installed version Quip's tables were last checked
against (`claude_code`, which `TESTED_CLAUDE_VERSION` must match). On
2.1.341 the alias table resolved every alias and the unset model exactly as
on 2.1.340, in the offline check of December 11, 2026, and the
Claude-session transport's calibration passed; the fake CLI reports
2.1.341. The `auth status` outputs and settings layers below were not
captured again.

## How they were captured

The real 2.1.340 binary ran once per case, offline, in a macOS sandbox
(`sandbox-exec`) that denied all non-loopback network, every write outside one
temporary root, the Keychain services, and reads of the user's own Claude
Code and Codex folders. Each run had a fresh `HOME`, `CLAUDE_CONFIG_DIR`,
`TMPDIR` and project folder, `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`, and
a loopback request logger as `ANTHROPIC_BASE_URL` and as the HTTP and HTTPS
proxy. The logger answered every request with a 404, so no model ran and no
tokens were used. Only the parsed stdout, the exit status, the names of files
written and the method, path and header names of logged requests were kept.

## Files

- `auth-status/*.json`: `claude auth status --json` output, with the config
  folder written as `/home/u/.claude`. The fake CLI prints the file named by
  `FAKE_CLAUDE_AUTH`.

  | File | Credential | Exit |
  | --- | --- | --- |
  | `none.json` | none | 1 |
  | `api-key.json` | `ANTHROPIC_API_KEY` | 0 |
  | `auth-token.json` | `ANTHROPIC_AUTH_TOKEN` | 0 |
  | `api-key-and-auth-token.json` | both | 0 |
  | `setup-token.json` | `CLAUDE_CODE_OAUTH_TOKEN` (same output as a bearer token) | 0 |
  | `api-key-helper.json` | `apiKeyHelper` in user settings (not run by `auth status`) | 0 |
  | `bedrock.json` | `CLAUDE_CODE_USE_BEDROCK=1` | 0 |
  | `anthropic-aws.json` | `CLAUDE_CODE_USE_ANTHROPIC_AWS=1` | 0 |
  | `claude-ai.json` | a claude.ai login in `.credentials.json`: `authMethod` is `claude.ai` | 0 |
  | `login-managed-key.json` | a Console key stored by `/login` (`primaryApiKey`): `apiKeySource` is `/login managed key` | 0 |
  | `force-login-console.json` | a bearer token with `forceLoginMethod: "console"` | 0 |

- `settings-layers.json`: user settings files and whether Claude Code applied
  the layer. A syntax error, a top level that is not an object, or a wrong
  type on `model`, `availableModels`, `apiKeyHelper` or `env` drops the whole
  file; other keys are lenient, and `env` values that are not strings are
  converted to strings (`null` becomes `"null"`, an object
  `"[object Object]"`). Quip rejects the same files, drops (and reports) the
  lenient keys it cannot use, and converts `env` values the same way,
  reporting null, objects and arrays.
- `managed-by-host.json`: what `CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST` does.
  Only a truthy value in the process environment counts. It makes Claude Code
  ignore the provider, endpoint, credential and model-name variables from
  settings files, and `apiKeyHelper`, but not the `model` key or
  `ANTHROPIC_BETAS`.

## Other observations

- `claude --version` wrote nothing to an empty config folder.
- `claude auth status --json` created `.claude.json` and a backup of it in a
  config folder that had none (or an incomplete one), even signed out; a
  second run wrote nothing. With an API key or a setup token and no
  `ANTHROPIC_BASE_URL` it also opened two connections to
  `api.anthropic.com:443` despite `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`
  (the sandbox's proxy refused them; the output did not change).
- `auth status` ignored project `.claude/settings.json` in the cwd, and did
  not run `apiKeyHelper`.
- Truthy values are `1`, `true`, `yes` and `on`; `0`, `false`, `2` and the
  empty string are not.
- The macOS managed-preferences domain is `com.anthropic.claudecode`
  (`/Library/Managed Preferences/com.anthropic.claudecode.plist`, and the
  per-user folder under it), and 2.1.340 also reads a `managed-settings.d/`
  drop-in folder next to `managed-settings.json`. Quip reads neither and
  reports when they exist.
