# The Claude-session transport

Quip can use the login your Claude Code CLI already has, such as a Claude subscription, by running each model
request as one `claude -p` process. Quip's system prompt, tools and loop drive every request. Claude Code
supplies only its login and the model call. It runs no tools, keeps no history and loads no project settings.
This page covers setup, what the transport changes in your Claude Code, Anthropic's published text about such
use, and troubleshooting. The design is `claude-cli-transport.md` (CT).

## When Quip uses it

Quip first resolves Claude as a `claude` started in the chat's directory would (`quip provider show claude`).
The transport then follows the login:

| What Quip finds | `transport = "auto"` (the default) |
| --- | --- |
| A custom gateway with only `ANTHROPIC_AUTH_TOKEN` | Claude Code handles the first request and subsequent turns |
| An API key, mixed credentials, a helper, an Anthropic profile or other direct credentials | Direct to the Messages API unless the gateway requires a Claude session |
| A Claude subscription (claude.ai sign-in), which only Claude Code can use | The Claude-session transport, on by default |
| `CLAUDE_CODE_OAUTH_TOKEN`, a subscription token from `claude setup-token` | The Claude-session transport, on by default, with a config dir of Quip's own |
| An API key Claude Code keeps in its own credential store | Opt-in: `[providers.claude.session] enabled = "on"` |
| Signed out, Bedrock, Vertex or Foundry, a subscription token in a generic variable | Not used; `quip provider check claude` says why |

When Quip finds no credential of its own, it asks Claude Code which login it uses with `claude auth status
--json`, which reads only labels (the login method and key source). The answer is kept for ten minutes per
`claude` binary, config dir and environment, and asked again after a request was refused for its login.

Every step passes two gates. Before a `claude` binary's first request for a model, Quip calibrates it against
a loopback server inside Quip, with a dummy key and no tokens; and after each request Quip compares what Claude
Code sent with what Quip asked it to send. A failed calibration blocks the route
(`claude.session_calibration_failed`), and so does a request Claude Code changed (`claude.session_drift`).
Quip never falls back to another transport or model on its own. While a block stands, or while Claude Code is
older than the transport's minimum (`claude.session_version`), Claude is unavailable rather than ready:
`/login`, `/model`, `quip provider show`, `list` and `session` and `quip setup` give the code, and `quip
provider check claude` fails with exit 3.

If an earlier build blocked Claude only because the tool list changed,
Quip repeats its local checks the next time you use Claude, provided the
model checks and resend probe had passed. This recovers from differences
such as an ellipsis in a browser tool description that Claude Code writes as
three periods. You can keep your existing login. A new mismatch still
blocks the transport. With the default request audit, Quip checks the model,
system prompt and tools again if Claude Code resends a request. A tool
mismatch reports which part changed, such as a description or input
schema, without printing the tools or their contents.

## Setup

1. Sign in to Claude Code as usual: run `claude` in a terminal and follow its sign-in.
2. Claude models are on in Quip by default. If you turned them off, set `[providers.claude] enabled = "auto"` (`quip settings edit`).
3. Open `/model` in Quip. The detail line of a Claude model names the transport and the login, such as
   `via Claude session, Claude subscription`, and `/login` shows `ready: Claude subscription via Claude
   session`.

The first time a chat routes through the transport for a config dir and login kind, Quip shows a one-time
notice: in the TUI transcript, as a `Warning:` line on stderr in print mode, as a `notice` record in JSON
mode (`{"version":1,"type":"notice","run_id":...,"text":...}`), and as a `notice` record in `quip rpc`'s event
stream (`{"type":"notice","level":"warning","text":...}`). The request goes ahead; the notice never blocks
it. It says what the transport does, that its requests count against your plan's usage limits, the terms
consideration below with its two policy links, and how to turn the transport off. It counts as shown once the
daemon has handed a client the turn preview that holds it: requests nobody watches, such as a summary or a
subagent's, carry it again on the next request. Quip keeps only the fact that the notice was shown, as a digest
in the owner-only file it shares with the Codex pipe (`provider-notices.json` under its state directory). A new
notice version shows again.
`quip provider show claude`, `quip provider session claude` and `quip provider doctor claude` repeat it, and
`quip setup` shows it before asking whether to show Claude's models.

## Settings

```toml
[providers.claude]
enabled   = "auto"            # auto | on | off (default auto)
transport = "auto"            # auto | direct | claude-session

[providers.claude.session]
enabled         = "auto"      # auto: on for subscription logins | on | off
setting_sources = "none"      # none | user
max_concurrent  = 0           # 0: 2 for subscription logins, 4 otherwise
audit           = "records"   # records | debug-log
```

- These keys are read from Quip's user settings only (`quip settings edit`). A change applies at the chat's next
  model request, even inside a running turn, and never cuts off a request in flight. An older Quip refuses the
  `[providers.claude.session]` table as it refuses any unknown key.
- `[providers.claude.session] enabled = "off"` is the off switch. Quip then never runs `claude -p` for a chat,
  and asks `claude auth status` only to tell whether an Anthropic profile on disk or a claude.ai login is the
  one Claude Code uses, as it does with the switch on. Since it doesn't ask which login Claude Code has, a
  chat shows Claude's plain reason (`claude.no_usable_credential`) until an explicit check, `quip provider
  check claude` or `/login`'s Recheck, names a subscription login and adds the sentence "The Claude-session
  transport, which can use your Claude Code login, is off". `quip provider session claude` says the
  transport is off and how to turn it on.
- `enabled = "on"` also serves an API key Claude Code keeps in its credential store, which `auto` leaves to
  guidance until a release records its live check.
- `transport = "direct"` never uses the transport. `transport = "claude-session"` forces it, even for a
  credential Quip could send itself, for testing.
- For a token-only gateway in automatic mode, Quip uses the installed Claude Code
  CLI without first probing the gateway directly. If the CLI is missing or fails
  its integrity check, `quip provider session claude` explains the problem.
  Turning off sessions also stops these gateway requests, including checks.
  Automatic mode never tries direct HTTP for these credentials. A gateway
  intended for direct bearer access can use explicit `transport = "direct"`.
- Under `transport = "auto"` the transport also stands in for a gateway that refuses Quip. Some gateways serve
  only Claude Code, and answer Quip's direct requests with a 503. When a custom endpoint answers that way
  with `retry-after` or `x-should-retry: true`, Quip follows its retry policy. Otherwise a message naming
  Claude Code indicates a client restriction. The provider code `service_unavailable_error` without that
  restriction indicates an outage and uses the normal retry delay. For an ambiguous 503 from a gateway
  that has never served Quip, Quip tries once more after half a second. An explicit restriction or a
  repeated ambiguous 503 sends the request through `claude -p` with your configuration, as
  the forced transport would run it, once a step permit is free. If that step fails before any output, the
  turn shows the gateway's error. Once the step is answered, Quip keeps the choice for 24 hours in
  `claude-gateway-routes.json` under its state, as labels only, shows "Claude gateway <host> refuses Quip's
  direct requests; using the claude CLI session instead." once, and sends that configuration's requests
  through the transport first. A 503 from a gateway that has served Quip is an outage, not a refusal. Another
  endpoint, credential source or config dir does not use the entry; a `/login` Recheck, signing out or `quip
  provider check claude`, which reports it, starts over with the direct path. `quip provider list` and `show
  claude` name a standing entry without resetting it.
- `setting_sources = "user"` loads your Claude Code user settings in each step, with an overlay that turns all
  hooks and every enabled plugin off. Quip does this on its own, and says so once
  (`claude.session_user_settings`), when a credential, endpoint or transport variable comes from the `env`
  block of your user settings, so the step uses the same login and endpoint as your `claude`.
- The default of 2 concurrent requests for subscription logins keeps agents and goals from draining a plan's
  limits quickly. Goals, subagents and summaries share them.

## What it changes in your Claude Code

Each step runs `claude` with your own config dir (or, for `CLAUDE_CODE_OAUTH_TOKEN`, a config dir under Quip's
state), an empty working directory under Quip's state, and a step directory of its own that Quip removes when
the step ends, however it ends. The conversation goes to Claude Code in a temporary session file in that
directory; it never appears in `claude --resume`. While a step runs:

- Claude Code updates `.claude.json` in its config dir as for any run: a project entry for Quip's working
  directory and its counters, and it keeps the five newest `backups/.claude.json.backup.*`.
- It registers the running process in `sessions/<pid>.json` and `sessions/<pid>.<hash>.key`, where your other
  Claude Code sessions can see it, and removes them when it exits. A step that had to be killed leaves both
  until Claude Code next starts with that config dir. Quip never edits or deletes anything in your config dir.
- Requests carry Claude Code's own identity, as Agent SDK traffic. Your managed (organization) settings always
  load; if they define hooks, those run in every step, and `quip provider check claude` says so.
- Claude Code's messaging socket for the step goes in a scratch directory of Quip's (`/tmp/quip-cs-<uid>/`),
  which Quip removes with the step.
- Your `cleanupPeriodDays` is kept, so Claude Code's own transcript housekeeping doesn't change.

If Quip ends while a step runs, the next Quip daemon start ends that step's processes and removes its
directories, whatever the settings say, the off switch included. `quip provider check claude` shows such
leftovers until then.

## Anthropic's published text

This is the public text that bears on the use; Quip doesn't decide the question for you.

- [Claude Code legal and compliance](https://code.claude.com/docs/en/legal-and-compliance), "Authentication and
  credential use": "OAuth authentication is intended exclusively for purchasers of Claude Free, Pro, Max, Ultra,
  Team, and Enterprise subscription plans and is designed to support ordinary use of Claude Code and other
  native Anthropic applications." "Developers building products or services that interact with Claude's
  capabilities, including those using the Agent SDK, should use API key authentication through Claude Console
  or a supported cloud provider. Anthropic does not permit third-party developers to offer Claude.ai login into
  their own applications, or to route requests through Free, Pro, Max, or Ultra plan credentials on behalf of
  their users. Moreover, developers may not collect, store, or intermediate Claude.ai credentials or session
  tokens — sign-in to a Claude account must complete through Anthropic's own flow." It also says this doesn't "prevent an end user from signing in to the unmodified Claude Code
  binary with their own Claude subscription", that "Advertised usage limits for Pro, Max, and Ultra plans
  assume ordinary, individual usage of Claude Code and the Agent SDK", and that "Anthropic reserves the right
  to take measures to enforce these restrictions and may do so without prior notice."
- [Agent SDK overview](https://code.claude.com/docs/en/agent-sdk/overview): "Unless previously approved,
  Anthropic does not allow third party developers to offer claude.ai login or rate limits for their products,
  including agents built on the Claude Agent SDK."
- [Consumer Terms](https://www.anthropic.com/legal/consumer-terms),
  [Commercial Terms](https://www.anthropic.com/legal/commercial-terms) and
  [Usage Policy](https://www.anthropic.com/legal/aup).

The facts of this transport: Quip offers no Claude login and never collects, stores or intermediates a
credential or session token; you sign in to the unmodified Claude Code binary through Anthropic's own flow.
Claude Code runs on your machine, under your account, for your own requests, and each request identifies
itself as Claude Code Agent SDK traffic. Quip is a third-party application whose prompt, tools and loop drive
each request, and the requests draw on your plan's limits. Agents and goals can send many requests
unattended. An API key in Claude Code's store bills the key's owner.

## Checking and troubleshooting

`quip provider show claude` names the transport, the login, the profile and the `claude` binary, with `--json`
under `session`. `quip provider check claude` adds the calibration record of the binary, a Claude Code version
the transport isn't tested with, managed hooks and leftovers of an ended daemon. `quip provider session claude`
gathers all of it with the settings, the permits, the notice and how to turn the transport off or on. Once
Claude Code reports the plan's usage, `/login` and the `/model` line of a Claude model add it after the login,
such as `plan 62%/40%` (the five-hour window, then the most used weekly one); the footer doesn't show it. A
warning that usage is close to a window's limit is shown once per window: "Claude usage is at 81% of your
weekly limit; resets in 2 h 5 min."

| Code | Meaning and fix |
| --- | --- |
| `claude.session_notice` | The one-time notice (above); nothing to fix. |
| `claude.session_user_settings` | A credential, endpoint or transport variable comes from your user settings, so steps load them with hooks and plugins off. |
| `claude.session_available` | Claude Code keeps an API key Quip could use through the transport; set `[providers.claude.session] enabled = "on"`. |
| `claude.session_off` | The transport is off (`[providers.claude.session] enabled = "off"`). |
| `claude.cli_missing` | The transport would serve the login, but `claude` isn't on the chat's `PATH`. Install Claude Code, or start Quip from a shell whose `PATH` finds it. |
| `claude.session_not_signed_in` | Claude Code refused the request for its login. Run `claude` and sign in; Quip asks `claude auth status` again before the next request. |
| `claude.session_token_refused` | Claude refused `CLAUDE_CODE_OAUTH_TOKEN`, which may have expired or been revoked. Run `claude setup-token` for a new one and set it, or unset it so Claude Code uses its own login. |
| `claude.session_credential_refused` | With `transport = "claude-session"` forcing the transport, the endpoint refused the credential Claude Code sent. Check it with `quip provider check claude`. |
| `claude.session_calibration_failed` | Calibration of this `claude` binary failed, for example a version that changes the conversation Quip sends; its requests are blocked. An updated Claude Code calibrates again. |
| `claude.session_version` | Claude Code is older than 2.1.299, the oldest the transport runs. Update Claude Code. A version newer than those Quip was tested with runs once it passes calibration, with a one-time notice. |
| `claude.session_drift` | Claude Code changed the conversation it sent even after a fresh calibration, or sent a system prompt or tools other than Quip's. The binary is blocked until it changes. |
| `claude.session_state` | The Quip daemon couldn't prepare the transport's directories under its state. |

A step that hits a usage limit fails as `QuotaExhausted`, with the time the window resets when Claude Code says
it; Quip never retries it on its own.
