# The Codex pipe

Quip can use the login your Codex CLI already has, a ChatGPT sign-in, an API key in Codex's credential store or
an access-token login, by running its model steps through your own Codex app-server daemon. Quip's system
prompt, tools and loop drive every request. Codex supplies only its login and the model call, and runs nothing:
no shell, no patch, no MCP tool, no Codex instructions of its own. This page covers setup, what the transport
changes in your Codex, OpenAI's published text about such use, and troubleshooting. The design is
`codex-pipe-transport.md` (CP).

## When Quip uses it

Quip first resolves Codex as a `codex` started in the chat's directory would (`quip provider show codex`). The
transport then follows the login:

| What Quip finds | `transport = "auto"` (the default) |
| --- | --- |
| A credential Quip can send itself: an `env_key`, a bearer token, `CODEX_API_KEY`, an `[auth]` command, a gateway such as codex-lb, a provider without auth | Direct for ordinary Responses models. See GPT gateways below for models that require the pipe. |
| Codex's own login, which only Codex can use: a ChatGPT sign-in, an API key in Codex's store, an access-token login | The Codex pipe, while the daemon runs |
| Codex's default provider with no credential Quip can see | Codex's models are listed as a ChatGPT login lists them, without connecting; the chat's first request for one reads the login through the daemon (`account/read`, which never refreshes a token), then Quip decides as above |
| Signed out, Amazon Bedrock or Google Cloud, a ChatGPT-hosted backend | Not used; `quip provider check codex` says why |

Every step also passes two gates: a Codex version Quip hasn't tested is calibrated once against a private
app-server with no credentials before the pipe uses it, and before each request goes out Quip compares what
Codex recorded with what Quip sent. A difference refuses the turn (`codex.pipe_purity`) before anything reaches
the model.

## GPT gateways

If your custom provider selects a GPT from the Codex catalog, `/model` also shows the other GPTs
that Codex lists for API use. Quip reads their names, reasoning levels and context sizes from that
catalog. The list cannot tell you which models your gateway account can access.

With `transport = "auto"`, ordinary Responses models keep their direct connection. Models such as
GPT-6.3 Astra and GPT-6.2 Sol require a different request format. Quip can run those through your
existing Codex daemon using the same provider ID. Your gateway must have its bearer configured in
Codex or require no login. A profile, environment credentials, environment headers or an auth command
can differ between the daemon and the chat, so Quip keeps those configurations on the direct path.
A project's model setting alone cannot enable automatic routing. The daemon uses its own network
environment. If your gateway relies on a proxy or custom certificate roots, configure them for the
daemon too or select `transport = "direct"`. The catalog reports request formats. Actual access
depends on the gateway and on the daemon's configuration when a request starts.

If you only see the ordinary models, check `quip provider show codex` and confirm the Codex daemon
is running for that home. The picker labels the models that use the pipe. Choosing one does not
change the connection for other models. With a forced pipe, even manually added models must be
present in the active Codex catalog.

## Setup

1. Sign in to Codex as usual, for example with `codex login`.
2. Start Codex's daemon: `codex app-server daemon start`. Quip never starts, stops or restarts it.
3. Open `/model` in Quip. Codex's models are listed with `via Codex pipe` and the login, for example
   `Model Name: GPT-5.5 via Codex pipe, ChatGPT login (plus).`

The first time a chat routes through the pipe for a `CODEX_HOME` and login kind, Quip shows a one-time notice:
in the TUI transcript, as a `Warning:` line on stderr in print mode, as a `notice` record in JSON mode
(`{"version":1,"type":"notice","run_id":...,"text":...}`), and as a `notice` record in `quip rpc`'s event stream
(`{"type":"notice","level":"warning","text":...}`). The request goes ahead; the notice never blocks it.
It counts as shown once the daemon has handed a client the turn preview that holds it: requests nobody watches,
such as a summary, `/compact`, a subagent's or a run that ended before its client looked, carry it again on the
next request. Quip keeps only
the fact that the notice was shown, as a digest in an owner-only file under its state directory
(`provider-notices.json`). A new notice version shows again.

## Settings

```toml
[providers.codex]
enabled   = "auto"            # auto | on | off (default auto)
transport = "auto"            # auto | direct | codex-pipe

[providers.codex.pipe]
enabled          = true       # false turns the pipe off
max_concurrent   = 0          # 0: 2 for ChatGPT logins, 4 otherwise
max_live_threads = 4          # session threads held open per Quip daemon
idle_ttl         = "10m"      # release an idle session thread after this long
session_threads  = true       # false: a fresh thread for every step
service_tier     = "default"  # default | inherit | fast | flex
```

- These keys are read from Quip's user settings only (`quip settings edit`). A change applies at the chat's next
  model request, even inside a running turn, and never cuts off a request in flight.
- `[providers.codex.pipe] enabled = false` is the off switch. Quip then never connects to the daemon, and a
  login only the pipe could use shows Codex's reason with the sentence "Quip can use your Codex login through
  the Codex pipe; set `[providers.codex.pipe] enabled = true` to allow it."
- `transport = "direct"` never uses the pipe. `transport = "codex-pipe"` forces it for any Codex provider, for
  testing; with the pipe off that is `codex.pipe_off`.
- `[providers.codex] profile` keeps the pipe off: Codex's daemon takes no profile per thread, so its threads
  would ignore the profile's provider and base URLs. A login only the pipe could use shows Codex's reason with
  a sentence saying so; forced, it is `codex.pipe_profile`.
- The default of 2 concurrent requests for ChatGPT logins keeps agents and goals from draining a plan's limits
  quickly.

## What Quip changes in your Codex

Quip writes nothing under `CODEX_HOME` and never edits Codex's configuration. Each step runs on an ephemeral
thread that leaves no rollout, history line or thread-list entry; Codex's own log database keeps a few rows per
thread with no content, and prunes them after 10 days. The catalog Quip gives its threads lives in Quip's state
directory under `codex-pipe/catalog`, one small file per set of listed models; Quip removes those no chat has
used for 7 days.

Quip connects to the daemon only when a chat sends a request to a Codex model (the first such request that
goes through the pipe carries the one-time notice), when you run `quip provider check codex`, `quip provider doctor codex` or `/login`'s
Recheck, and when the Quip daemon starts while threads an earlier Quip left are still leased. Listing models,
attaching a chat and requests to other models never connect. Once Quip has connected:

- your other Codex clients may see Quip's threads start and close (with empty previews);
- your own Codex requests may carry `(quip; <version>)` in their user agent until another client connects;
- if Quip is the first client after the daemon starts, it becomes the daemon's originator, which Quip can't
  undo; `quip provider check codex` and `quip provider doctor codex` say when this happened;
- your global `$CODEX_HOME/AGENTS.md` (or `AGENTS.override.md`) reaches the model as Codex adds it to every
  thread; `quip provider show codex` names its path, size and digest;
- an `[otel]` exporter in your Codex configuration sees Quip's threads like your own; doctor names the table;
- the daemon holds up to `max_live_threads` histories in memory.

If Quip ends while a thread is open, the thread is released the next time Quip connects, when the Quip daemon
starts, or on demand with `quip provider doctor codex --release`.

## OpenAI's published text

This is the public text that bears on the use; Quip doesn't decide the question for you.

- [Codex app-server](https://learn.chatgpt.com/docs/app-server): "If you've built a local or open-source
  application using Codex app-server authentication, you can continue using it"; "we recommend migrating to Sign
  in with ChatGPT so users have greater control over and visibility into their usage."; "App-server
  authentication has never been permitted for commercial or hosted services."; "We launched Sign in with ChatGPT
  to support these use cases".
- [Sign in with ChatGPT, token sharing for open-source apps](https://developers.openai.com/siwc/token-sharing-open-source/)
  is a preview for "open-source and locally hosted apps".
- [OpenAI Terms of Use](https://openai.com/policies/terms-of-use/) and
  [Usage Policies](https://openai.com/policies/usage-policies/).

The facts of this transport: Quip never requests, reads or forwards a ChatGPT token, and Codex alone refreshes
it. Codex runs unmodified, as your own daemon on your machine, for your requests; Quip is open-source and runs
locally. Quip's prompt, tools and loop drive each request, and the requests draw on your plan. An API key in
Codex's store bills the key's owner.

## Checking and troubleshooting

`quip provider show codex` names the transport, the daemon socket's state, the login once read, the AGENTS.md
block and any `[otel]` table, without connecting; with `--json` they are under `pipe`. `quip provider check codex` connects to the daemon: its Codex
version and whether Quip has tested it, the originator, and the login. `quip provider doctor codex [--release]`
adds leftover threads and releases them. Once Codex reports the plan's usage, `/login` and the `/model` line
of a Codex pipe model add it after the login, such as `plan 12%/40%`; the footer doesn't show it.

| Code | Meaning and fix |
| --- | --- |
| `codex.pipe_daemon_not_running` | No daemon for this `CODEX_HOME`. Run `codex app-server daemon start`. Under `enabled = "auto"` Codex is hidden meanwhile; Quip looks again at most every 10 seconds. |
| `codex.pipe_socket_untrusted` | The daemon socket fails a check Codex's own clients make (a link copied from another home, a directory not owned by you or not mode 0700). Restart the daemon yourself. |
| `codex.pipe_home_mismatch` | The daemon serves another `CODEX_HOME`. |
| `codex.pipe_off` | `transport = "codex-pipe"` with `[providers.codex.pipe] enabled = false`. |
| `codex.pipe_profile` | `transport = "codex-pipe"` with `[providers.codex] profile` set, which the pipe can't apply. Remove `profile`. |
| `codex.pipe_version` | Codex is older than 0.175.0. Update Codex. |
| `codex.pipe_calibration_failed` | Calibration of this Codex version failed; the message names the check. |
| `codex.pipe_calibration_unfinished` | Calibration couldn't run; it is retried after a minute, doubling up to an hour. |
| `codex.pipe_purity` | Codex recorded something other than what Quip sent; the turn was refused before any request. |
| `codex.pipe_item_too_large` | One history item is over 12 MiB. |
| `codex.pipe_login` | Codex's login was rejected. Run `codex login`. |
| `codex.pipe_catalog` | Quip found no Codex catalog to give its threads (`models_cache.json` or `codex debug models --bundled`). |
| `codex.needs_codex_login` | Quip couldn't read the login through the daemon; the message says why. |
