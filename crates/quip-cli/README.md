# quip-cli

The CLI for Quip's local coding agent. Bare `quip` opens a terminal chat.
`quip resume [ID]` opens the session picker or attaches directly, and
`quip continue` attaches to the most recent root chat in the current directory.

`--print` waits for one turn and prints its final assistant text. Piped input
selects print mode automatically, and `--json` emits JSONL events and model
preview snapshots. The daemon owns execution after acceptance, so disconnecting
a client leaves work running. In print mode, Ctrl-C requests a durable pause.

`--model PATTERN`, `--provider NAME` and `--thinking LEVEL` choose the chat's
model and thinking level before its first turn, with Pi's matching rules and
messages. `--list-models [SEARCH]` prints Pi's model table, from the daemon or,
when none is running, from the saved settings.
With `[providers.claude] enabled`, both include the Claude models a chat in
the current directory would list, as `claude/<id>`, by label, or through
Claude Code's aliases with `--provider claude`. With `[providers.codex]
enabled`, they include the Codex models it would list, as `codex/<slug>` or
by slug.

`quip provider list`, `quip provider show claude|codex` and `quip provider
check [claude|codex]` report where a provider's endpoint, credential and
models come from, by label only, and check the endpoint with one free models
request. They exit 3 when the provider is unusable or off, 7 for a missing
directory or chat, 8 for an unreachable endpoint and 9 for a rejected
credential. A print-mode turn that
an unusable provider blocks exits 3 with a typed `provider_unavailable` error.

On Apple Silicon with macOS 15 or later and at least 96 GiB of unified memory,
run `quip setup` to prepare the default Qwen model, oMLX and Lightpanda, and
start the daemon. Check the service and settings with `quip doctor`.

To use an existing Qwen-compatible chat-completions endpoint, start a
foreground daemon with `quip daemon run --endpoint URL`. For a persistent
service, save the execution profile with `quip settings`, then run
`quip daemon install` and `quip daemon start`.

`quip start`, `quip stop`, and `quip restart` are aliases for the
corresponding `quip daemon` commands. To control only the managed inference
engine, use `quip engine start`, `quip engine stop`, or `quip engine restart`.
`quip engine status` reports the backend, automatic loading status, and
inference activity available to the daemon. You can also inspect a configured
external backend with `quip engine status`.

`quip agents SESSION_ID` manages the session's delegated agents. Run
`quip agents SESSION_ID spawn 'Review the parser' --workspace research` for a
read-only assignment. Coding assignments use an isolated Git worktree by
default. `list` and `status` show current assignments. `inbox` includes
questions and their mail IDs, which `send AGENT_ID 'Answer' --kind answer
--reply-to MAIL_ID` uses to correlate replies. `wait AGENT_ID` stays attached
until the agent settles, and `result AGENT_ID` reads the recorded report.
`follow-up`, `pause`, `resume`, `cancel`, `integrate`, and `cleanup` have
individual `--help` pages.

Part of the [Quip workspace](https://github.com/sam0x17/quip). See the
[development guide](https://github.com/sam0x17/quip/blob/main/docs/development.md)
for endpoint options, isolated state directories, terminal controls, and exit
codes. Author: sam0x17. MIT licensed. Publication is disabled.
