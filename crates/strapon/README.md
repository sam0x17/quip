# strapon

The CLI for strapon's local coding agent. Bare `strapon` opens a terminal chat;
`strapon resume [ID]` opens the session picker or attaches directly, and
`strapon continue` attaches to the most recent root chat in the current directory.

`--print` waits for one turn and prints its final assistant text. Piped input
selects print mode automatically, and `--json` emits JSONL events and model
preview snapshots. The daemon owns execution after acceptance, so disconnecting
a client leaves work running. Ctrl-C explicitly requests a durable pause.

Start a development daemon with `strapon daemon run --endpoint URL`, where `URL`
is a full Qwen-compatible chat-completions endpoint. Managed setup and autostart
are not implemented. Goals, global settings, coordinated subagents, MCP, and
migration remain pending.

Part of the [strapon workspace](https://github.com/sam0x17/strapon). See the
[development guide](https://github.com/sam0x17/strapon/blob/main/docs/development.md)
for endpoint options, isolated state directories, terminal controls, and exit
codes. Author: sam0x17. MIT licensed. Publication is disabled.
