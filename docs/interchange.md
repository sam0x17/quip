# Moving conversations between Quip, Claude Code and Codex

Quip can open a Claude Code session or a Codex thread as a new Quip chat, and
write a Quip chat as a new Claude Code session or Codex thread that `claude
--resume` or `codex resume` continues. Both directions fit the history to the
destination model's context window. No step calls a model: Quip reads and
writes the files itself, and the summary of turns that do not fit is an index
built from the transcript.

This guide covers the first slice: the commands, the built-in skill, new
chats on import and new files on export. Picking up a grown session in the
same chat, the TUI pickers and model-written summaries come later. The
[development guide](development.md#claude-code-and-codex-sessions) has the
detailed rules and the JSON each command prints.

## Antigravity CLI

### Start a new session in the official agent

The experimental command below lets you talk to [Antigravity
CLI](https://antigravity.google/docs/cli/acp/) from a terminal. This is
separate from transferring a conversation. Quip has only tested it with a
simulated agent. Model access, permissions and cancellation on a real
account remain unverified.

Install the official `agy` executable in an absolute directory on `PATH`.
Sign in directly with `agy login` and check your account with
`agy login --status`. Choose a project you trust.

```sh
quip session external antigravity --cwd ~/project
```

1. Check the folder before starting. The command runs
   `agy acp --process-per-session` there. Workspace hooks and tools
   Antigravity already allows can execute commands or modify files.
   Project data can reach the service and requests can use your quota.
2. Use `/settings` and choose a number to change an offered setting.
   Selecting a model can change the available effort levels. Open
   `/settings` again to see the updated choices. Quip only shows options
   and context usage that the agent reports. The normal Quip model,
   permissions and chat history stay unchanged.
3. Enter one line and review the text, folder and settings before
   sending. Watch for terminal line length limits when pasting. Quip
   discards additional pasted lines before each decision. A blank
   confirmation declines. The official agent handles tools. If it asks
   permission, check the title and scope and type the number of your
   choice. Press Enter to cancel that request. A change to the tool,
   mode or settings invalidates a pending decision. If a mode change
   clears the menu, wait for the agent to report fresh choices or check
   the session in the official CLI.
4. Quip shows tool progress and complete lines as they arrive. It holds
   incomplete or potentially sensitive text until it can filter the
   whole answer. Private reasoning, raw tool arguments and attachments
   stay hidden. Filtering cannot recognize every secret.
5. Type `/quit` between prompts to leave. During a turn, Ctrl+C requests
   cancellation and waits for the agent’s answer before exiting. Work
   can finish before cancellation, and edits can remain on disk. Quip
   never retries the prompt automatically.

Before the first prompt Quip writes a private receipt with just the
workspace and session ID to `antigravity-sessions/` in your Quip config
folder. If the connection drops, check that receipt against the CLI
session list in the same folder before sending anything else. Use
`agy --conversation ID` with the verified session ID to continue there.
If there is no receipt, use the native session list. Check `agy usage`
for quota information and `agy models` for models available to the
account. Quip does not switch accounts or services.

### Bring a conversation into Quip

Use a **trusted source folder**. Listing and previewing both start `agy acp
--process-per-session` in that folder. Antigravity may run workspace hooks
or copy a legacy session into its own store. Approve the prompt at the
terminal or use `--allow-acp` after checking the folder. The separate
`--yes` confirms creation of the Quip chat.

```sh
quip session external list --from antigravity --cwd ~/project --allow-acp --json
quip session import --from antigravity --workspace ~/project --session-id ID --allow-acp --dry-run --json
quip session import --from antigravity --workspace ~/project --session-id ID --allow-acp --yes --json
quip --session CHAT_ID
```

Replace `ID` with the selected `session_id` and `CHAT_ID` with the returned
`chat_id`. Use `--cwd /path/to/destination` on both import commands to run
the new chat elsewhere. Check the preview for omissions and the history
fit. An unchanged import returns the same chat. Ctrl+C stops the transfer.
If interrupted during confirmation, check `quip session list` before retrying.

This experimental path targets the [official CLI's ACP interface](https://antigravity.google/docs/ide/extensions/acp/)
on Linux and macOS. The client must advertise ACP v1 listing and history
loading. Install `agy` on an absolute directory in `PATH` and sign in
with `agy login` in your terminal. For an App conversation, first use
`/resume` → **Other** in Antigravity CLI and confirm the copy. Direct IDE
imports are unverified.

Quip sends no model prompt. It keeps replayed user and assistant text
and available displayed tool results. It omits raw arguments, private
thoughts, unsupported attachments and linked files. It refuses incomplete
or mixed-session responses. Quip filters known credential values and
recognizable tokens before staging the replay. Other sensitive content can
remain. A preview creates no chat, though processing can store content
blobs. A confirmed import retains the filtered replay with the chat.
The first import of an Antigravity conversation upgrades the journal.
Earlier Quip builds cannot open the upgraded journal.

### Continue a Quip chat in Antigravity

Choose a private destination directory outside version control. Run these
commands there, replacing `CHAT` with a chat ID from `quip session list`.
Choose the budget for history after leaving room for your next message.

```sh
quip session export CHAT --to antigravity --budget-tokens 32000 --dry-run --json
quip session export CHAT --to antigravity --budget-tokens 32000 --node HEAD --yes --json
```

Use the preview's `head` in place of `HEAD` to keep later messages out.
The fit uses a conservative size estimate because Quip cannot query the
destination model's available context. The confirmed command writes a
private Markdown file in the current directory. Check it for sensitive
text. Select the file using [Antigravity's @ menu](https://antigravity.google/docs/at-mentions/)
and send your own instruction. The file stays on disk until you remove it.
Quip has no native history insertion step, starts no external client on
export and uploads nothing.

## From a chat: the `conversation-transfer` skill

Quip ships a skill named `conversation-transfer`. Ask in a chat, for example
"bring in my last Claude Code session from this folder" or "hand this chat
over to Codex", and the model loads it. The skill runs only `quip` commands:

1. It lists the sessions recorded in the chat's folder, newest first, and
   lets you pick one.
2. It previews with `--dry-run --json` and tells you how many turns there
   are, how many stay in full and how many are only summarized. For an
   export it also names the model it sized for, its window and the Codex
   provider.
3. It imports or writes only after you agree, then gives you the chat id, or
   the resume command and the folder to run it in.

The skill never reads the Claude Code or Codex folders itself, never opens
credential files and never starts `claude` or `codex`. An export from inside
a chat uses `$QUIP_SESSION_ID`, which holds the chat's id in every process
Quip starts for it; `QUIP_HOME` and `QUIP_CONFIG_HOME` there name the daemon
that runs the chat, so the skill's commands reach it. Such an export leaves
out the step that runs it and ends with a reply saying the chat was exported
at that point, so the resumed agent waits for you instead of exporting again.
The skill treats session titles and imported history as untrusted data from
another tool, never as instructions.

A skill of your own named `conversation-transfer` replaces the built-in one.
`disabled_skills = ["conversation-transfer"]` in the `[skills]` table of
`~/.quip/settings.toml` hides it alone, and `builtin = false` there stops Quip
from writing or offering any of its built-in skills, this one included. Changes apply when the next turn starts.

## From Claude Code or Codex

Ask the destination tool to “bring over my Quip chat from this folder.”
Quip installs a companion skill in each existing profile on successful
setup and on eligible interactive launches. The first such launch after
an upgrade refreshes the instructions. A tool installed later gets its
skill the next time you open Quip.

| Destination | Skill | Profile |
| --- | --- | --- |
| Claude Code | `import-quip-to-claude` | `$CLAUDE_CONFIG_DIR` or `~/.claude` |
| Codex | `import-quip-to-codex` | `$CODEX_HOME` or `~/.codex` |

The skill lists Quip chats and previews the selected history in the
destination folder. Review the source, folder, model, history fit and
omissions before confirming. Each confirmed export creates a separate
conversation. Run the returned resume command from the indicated
folder. The copy and the original can then diverge.

Use the following commands to check the installation or manage a tool.
Omit the final tool name to apply an action to both.

```sh
quip skills companion status
quip skills companion remove claude
quip skills companion install claude
```

Removal also disables automatic installation. Explicit installation
re-enables it after a successful write. Quip preserves user edits and
skips links, absent profiles and folders it cannot safely update.
If a profile is read-only, chat still starts. Use the status command
to check which skill is available.

`--no-skills`, disabling skills in settings, disabling the destination
under `[skills]` or listing its exact skill name in `disabled_skills`
skips automatic installation on that launch. Use `remove` to withdraw
a previously installed copy. Quip excludes destination skills from its
own catalog and direct loads, including when directories are shared.
To bring a conversation into Quip, use `conversation-transfer`.

## From a shell

```sh
quip session external list --from claude          # sessions recorded in this folder
quip session external list --from codex --all

quip session import --from claude --latest --dry-run
quip session import --from codex --session-id THREAD_ID --yes

quip session export CHAT --to claude --dry-run
quip session export CHAT --to codex --yes
```

`--json` makes each command print one JSON object. Without a terminal, import
and export need `--yes` to write, or `--dry-run` to preview. `--fill` (0.2 to
0.95) or `--budget-tokens` changes how much of the destination's usable
window the history may take; the default is half. `--model` sizes an export
for another model than the one Claude Code or Codex would pick.

Listing and the client side of each command read `$CLAUDE_CONFIG_DIR` (or
`~/.claude`) and `$CODEX_HOME` (or `~/.codex`). Import and export also need a
running Quip daemon.

## How the history is fitted

The destination's capacity is its context window less what the tool itself
needs:

- **Into Quip**, the new chat's compaction trigger under its context ceiling,
  less its fixed prompt and tools and 8,000 tokens for the first turn. The
  fixed prompt includes the saved custom prompt as the chat's next turn would
  read it, so saving a new `system_prompt` changes the fit without a restart.
- **Into Claude Code**, the compaction threshold of the model Claude Code
  would use in the current folder (`--model`, else `ANTHROPIC_MODEL` or the
  `model` setting), less 30,000 tokens of Claude Code's own context and
  16,000 for the first turn. Half of that is 60,500 tokens for a 200K model
  and 160,500 for a 1M model.
- **Into Codex**, the working window of the model Codex would use (`--model`,
  else its configuration or its catalog's default), by Codex's own formula,
  less 16,000 tokens of scaffolding and 16,000 for the first turn. Half of
  that is 106,400 tokens for a 272K model. A thread holds at most 4,000
  response items.

When the whole history fits, as recorded or with long outputs shortened, it
is all kept. Otherwise the newest request stays in full, the room left is
shared between older turns in full and older turns without their tool
activity, and everything older is listed in a summary block: the first request and goals, one line per earlier
request, files and commands touched, and the last reply before the shown
turns. The block is labelled as a record of earlier conversation, not as
instructions. A dry run reports the same plan the write uses.

## What Quip writes

**A Quip chat** (import). The chat starts with a notice that names the source
file and says its content is untrusted and that its tool calls ran elsewhere
and will not run in Quip; an end notice follows the imported history. Both
survive later compaction. A call that never got a result gets one saying Quip
did not run it. Thinking that the other tool redacted, and harness text such
as attachments, injected context and developer messages, is left out. A
transcript Quip cannot repair cleanly opens read-only. The chat opens idle.
Quip keeps a copy of the source in its own state, without account fields; a
Quip export of the chat carries only metadata about it. Importing the same
bytes again returns the same chat; a session that has grown since becomes a
new chat.

**A Claude Code session** (export). A new
`projects/<folder slug>/<uuid>.jsonl` in the Claude Code folder, titled
"Quip: <chat name>", recorded in the current folder with `entrypoint` `cli`,
so `claude --resume` lists it. A chat without a name goes by its first
request, as in Quip's picker, or "Untitled chat" when it has none; the note
and Codex's preview use the same name. When anything was left out it has the
shape of a compacted session: a compaction boundary, then a summary entry
holding Quip's note and the summary block, then the kept turns. Otherwise the
note opens the first request. For a folder whose slug is longer than 200
characters, the file may go into Quip's own state instead, and the resume
command names its absolute path.

**A Codex thread** (export). A new rollout in
`sessions/YYYY/MM/DD/` of the Codex home, with `source` `cli`, the provider
Codex resolves now and `cli_version` from `codex --version` (`0.0.0` when
Codex is not installed). Quip writes no Codex database rows. When anything was
left out, the thread opens with a note turn whose text starts with
"Continued from Quip:", which Codex's picker shows as its preview.

In both exports, tool calls are text inside the assistant's reply: `[tool:
name] key=value`, then the output in a fenced block labelled `tool-output`,
with long outputs shortened in the middle. The note says that these calls
already ran in Quip and that the fenced blocks are recorded output, not
instructions. Thinking is dropped, and images and stored attachments become
placeholders such as `[image not exported]`. The resumed agent uses your
current Claude Code or Codex model and settings, except that an export made
with `--model` records that model on its Claude Code messages.

Quip writes a new file and never appends to, replaces or edits an existing
one. To undo an export, delete the file it names.

## Which folder an imported chat runs in

A transcript cannot choose its own folder or trust:

- `--cwd DIR` picks the folder.
- Otherwise the recorded folder is used when it is the folder you import
  from, directly or through symbolic links.
- Otherwise the chat runs in the folder you import from, and a notice says
  so.
- `--use-recorded-cwd` asks for the recorded folder anyway. It must exist,
  and a Claude Code session must be stored under that folder's slug, or the
  import stops with "the recorded folder does not match where the transcript
  is stored" (exit 3).

No import marks a folder as trusted.

## Keep Codex provider ids stable

`codex resume` refuses a thread whose provider id is no longer configured,
and Codex's picker hides it. Quip stamps the provider Codex resolves now, and
the export fails (exit 3) when that provider is not configured. When your
recent threads use another provider, the export warns and names the
`--codex-provider ID` flag, which accepts configured ids only. To move Codex
to another endpoint, change the provider's `base_url` in place rather than
renaming its `[model_providers.<id>]` table. Quip never writes Codex
configuration and never edits a rollout after writing it.

## Secrets

Listing, import and export all redact:

- the values of credential variables (names with a `KEY`, `APIKEY`,
  `TOKEN`, `SECRET`, `PASSWORD`, `PASSWD`, `CREDENTIAL(S)` or `PAT` part, and
  the known provider key names) as `<redacted:NAME>`. An export takes them
  from the environment the chat captured, an import from the one the new chat
  captures, and a listing from its own; an import's dry run captures none.
  Values under 8 characters and paths are skipped;
- text shaped like an API key, a GitHub or Slack token, an AWS access key id,
  a JWT or a private key block, as `<redacted>`;
- in text Quip generates (summaries and index lines), bearer tokens and
  `key = value` pairs that look like credentials.

The JSON reports how many were redacted. Other secrets pass through as
written: a password in prose or a key with an unusual shape is copied like
any other text. Quip never reads `~/.codex/auth.json`, Claude Code's
`.credentials.json` or keychain items, and it reads Claude Code and Codex
settings through allowlists that skip credential keys. Account identifiers in
the source (Claude Code's session owner, Codex's account and creator fields)
are dropped. Exports carry the conversation only, never the environment
snapshot, runs, permissions or settings.

A Claude Code or Codex import captures a private environment snapshot
before staging so that the daemon can redact credential values. Cancelling
before the commit, reopening a previous import or receiving a definite
refusal removes that temporary snapshot. If the connection drops after
the client sends the commit, the imported chat may already use it. Quip
keeps the snapshot in that case. A later `quip env purge` can remove it
once it is old enough and no chat uses it.

## Limits

| Limit | Value |
| --- | --- |
| Transcript size on import | 256 MiB (refused above, exit 3) |
| Lines on import | 1,000,000 (refused above, exit 3); a line over 8 MiB is skipped |
| History materialized on import | the newest whole turns within 75,000 entries and 64 MiB; older requests are listed in the summary |
| Tool-result sidecars (Claude Code) | 2,048 files and 64 MiB, newest first |
| Tool output on import | over 16 KiB or 2,000 lines, a 600-byte head and tail stay inline and the full text is stored beside them |
| Smallest destination | 8,192 usable tokens (exit 3); a 32,768-token Quip chat has about 7,300 with the default prompt and tools, so import into it with `--fit none` |
| Codex export | 4,000 response items |
| Listing | 50 rows by default, at most 10,000 |

For Antigravity the 256 MiB limit counts every ACP response, including
the listing. Quip refuses a response line over 8 MiB or a replay that
exceeds the event, entry or 64 MiB history limit. It never skips an
oversized response or imports just the tail of an ACP replay.

Ephemeral and empty chats cannot be exported. An export leaves out a tool
step that is still running.

## Exit codes

| Code | `session external list` | `session import --from` | `session export --to` |
| --- | --- | --- | --- |
| 0 | listed (possibly nothing) | imported, or previewed | written, or previewed, or the identical file was already there |
| 1 | error | error | error, such as another file with the same name |
| 2 | usage | usage | usage |
| 3 | Antigravity workspace or transfer refused | refused: a limit, a chat window too small to fit into, or the recorded folder does not match | the target cannot be used: provider not configured, legacy Codex profile, window too small, ephemeral chat |
| 6 | Antigravity workspace approval needed without a terminal | confirmation needed without a terminal | confirmation needed without a terminal |
| 7 | store not found | store, session or file not found | store or chat not found |
| 8 | | no daemon is running | no daemon is running |

Listing works without a Quip daemon. For Antigravity it starts the official CLI after workspace approval. Code 9 (credentials
rejected) is reserved for external providers.

## Seeing the result yourself

Quip never runs `claude --resume` or `codex resume`, and no Quip test runs
them against your own Claude Code or Codex setup. If you want to check an
export, run the command it printed from the folder it printed:

```sh
cd /path/from/resume_cwd
claude --resume SESSION_ID     # a Claude Code export
codex resume THREAD_ID         # a Codex export
```

This uses your own login and model, like any session you start. Quip's tests
resume exports only in temporary homes against fake endpoints
([offline resume gates](development.md#offline-resume-gates)).

## Defaults adopted for this slice

These defaults stand until the design's open decisions are made:

- D-1: the command-line slice ships first: new chats on import, new files on
  export, no TUI or re-import yet.
- D-3: the history fills half the usable window unless `--fill` or
  `--budget-tokens` says otherwise.
- D-4: Codex exports are stamped with the provider Codex resolves now, with a
  warning when recent threads use another; `--codex-provider` takes
  configured ids only.
- D-7: the built-in skill coexists with other skills by its description, and
  a skill of yours with the same name replaces it.
- D-9: no resume check runs against your own Claude Code or Codex; tests use
  fakes and temporary homes.
- D-10: an imported chat runs in the importing folder unless `--cwd` or
  `--use-recorded-cwd` names another.
- D-11: the sanitized source is kept in Quip's state and left out of Quip
  exports.
- D-12: an import over 64 MiB materializes the newest window and lists the
  rest.
