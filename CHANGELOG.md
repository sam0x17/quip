# Changelog

All notable changes to Quip are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html). Every crate in the
workspace shares one version. Before 1.0, any release may change settings, the
journal format or the library APIs.

## [Unreleased]

### Added

- A crates.io install checks for a newer release in the background at most
  once a day and, at the next terminal chat, offers to update now, ask again
  next time, or skip that version. Updating builds the release, restarts the
  daemon once no turn is active, then reopens the chat on the new version.
  `QUIP_NO_UPDATE_CHECK=1` or **Automatic Quip updates** in `/settings` turns
  it off.
- Images in tool results show Pi's `[Image: [type] WxH]` line, sized from the
  stored image.
- `/debug` and Shift+Ctrl+D write Pi's debug log, including the terminal
  client's state.
- In fullscreen, dragging the mouse selects transcript text (double-click for a
  word, triple-click for a line) and copies it when the button is released.
  Ctrl+X flashes `Copied!`.
- `/permissions` and `quip settings permissions` set the `full`, `no-shell` or
  `read-only` agent permission preset. They write only `[agents.permissions]`,
  so they work while a whole save refuses the file.
- The `immediate` apply class, for `[agents.permissions]`, `lightpanda` and
  `[tools]`, in save receipts and `quip settings show --json`.
- A `[tools]` table in `settings.toml` sets the built-in tools each root chat
  starts from (`tools.default`) and the tools no chat or sub-agent may use
  (`tools.exclude`, which takes `*` patterns). Running chats follow a change
  at their next tool call or model request, without a restart. A file Quip
  cannot read whole never widens the table, and a table Quip cannot read
  holds turns until it is fixed. A settings import turns a `defaultTools`
  list that leaves out a built-in tool into `tools.default`. Earlier builds
  refuse a file with a `[tools]` table, even an empty one, so remove it
  before rolling back; unsetting its last key removes an empty table unless a
  comment sits on its header.
  [Saved tool selections](https://github.com/sam0x17/quip/blob/main/docs/development.md#saved-tool-selections)
- The chat flags `--tools` (`-t`), `--exclude-tools` (`-xt`), `--no-tools`
  (`-nt`), `--no-builtin-tools` (`-nbt`) and `--no-mcp` choose the tools a
  chat may use. A new chat keeps the selection; a later `--session`,
  `--continue` or `resume` with tool flags replaces it, and without them the
  chat keeps it. Print mode warns on stderr when it replaces a different
  saved selection or keeps one, and the terminal shows the same warnings
  after the chat, also when no chat flag is given, each once per chat. The
  terminal applies the chat flags, all but `--name`, to each root chat that
  `/new`, `/fork`, `/clone`, `/resume`, the picker or `/import` opens after
  the launch chat, and shows no chat until its tool selection is set. A
  `--tools` list that mixes names with `+name` or `-name` entries exits 1
  before any chat opens.
  [Saved tool selections](https://github.com/sam0x17/quip/blob/main/docs/development.md#saved-tool-selections)
- `quip session tools CHAT_ID` prints a chat's saved tool selection as JSON,
  with the selections of the ancestors that cap it. `--tools`,
  `--exclude-tools`, `--no-tools`, `--no-builtin-tools` and `--no-mcp`
  replace the whole selection, and `--reset` clears it. The chat and its
  sub-agents follow a change at their next tool call or model request,
  without a restart.
  [Saved tool selections](https://github.com/sam0x17/quip/blob/main/docs/development.md#saved-tool-selections)
- A refused tool call tells the model what was refused, why, and how the user
  can allow it. A call refused before it starts settles without starting.
- A goal whose work needs a permission that the settings turned off blocks on
  it instead of using up its attempts, and resumes by itself once the
  permission is turned on.
- When Hugging Face cannot be reached or refuses a model download,
  `quip model download`, `quip setup` and `/settings` continue from the
  Pirate Face BitTorrent swarm, after a privacy notice and, on a terminal, a
  five-second countdown that Ctrl-C ends before any swarm contact. Files are
  matched to Quip's own pinned SHA-256 values and verified before they are
  installed, nothing is seeded afterwards, and no Hugging Face token or user
  identifier is sent to Pirate Face. The new `pirate_face_fallback` setting
  (default `true`) turns it off. A model Pirate Face does not mirror exits 7,
  a licence-gated listing 3, and no reachable source or no peers 8.
  [Model downloads and the Pirate Face fallback](https://github.com/sam0x17/quip/blob/main/docs/development.md#model-downloads-and-the-pirate-face-fallback)
- `/env` shows the chat's environment snapshot and how many variables this
  terminal would add, remove or change, by count only. `/env refresh` and
  `quip session refresh-env CHAT_ID` bind the chat, and the agent chats that
  share its snapshot, to this terminal's environment; `--cwd` also moves the
  chat for good. A refresh applies from the chat's next turn, `!` command or
  goal step, and a running turn keeps its own snapshot and directory until it
  ends, extension processes included.
  [Skills and captured environments](https://github.com/sam0x17/quip/blob/main/docs/development.md#skills-and-captured-environments)
- When a chat's stored directory is gone, the terminal client asks Pi's
  `Session cwd does not exist` question and offers to continue in another
  directory, fork into it or cancel. Continue runs the chat in a directory
  override and keeps its stored directory, so the next client asks again;
  the override is cleared once the stored directory exists again. Print mode
  stops with Pi's error, or runs in an override that exists and says so on
  stderr.
- `quip env purge` deletes the snapshots that no chat names, and
  `quip env list` lists the snapshots with the chats that name each. Both work
  offline with `--offline`.
- `quip doctor` names the chats whose snapshot is gone, with the command that
  binds them again, counts the snapshots `quip env purge` would delete, and
  names the enabled MCP servers whose credential variable root chats'
  snapshots lack.
- `quip daemon rebind --offline` moves or copies a state directory, or gives it
  another config home. It can remove the previous binding's user service and
  move finished agents' worktrees. A daemon, print mode, a terminal chat and
  `quip doctor` on a moved directory print the rebind command.
  [Move a state or config directory](https://github.com/sam0x17/quip/blob/main/docs/development.md#move-a-state-or-config-directory)

### Changed

- Verified downloads (models, Lightpanda and backend files) retry DNS
  failures once and connection failures, timeouts, cut transfers and HTTP 5xx
  up to three times, and a transport error names its cause and host. Download
  progress shows sizes in decimal units (GB, MB/s).
- A change to the agent permissions, from `/permissions`,
  `quip settings permissions`, `/settings` or an editor, reaches running
  chats, goals and sub-agents without a restart: the next tool call is checked
  against it, and the next model request offers only the tools it allows. A
  tool that has already started is not stopped. Sub-agents follow the settings
  within the limits their parent gave them.
  [Agent permissions](https://github.com/sam0x17/quip/blob/main/docs/development.md#agent-permissions)
- The local protocol is now 8, for turns that wait while `settings.toml`
  cannot be read, for environment bindings, for each chat's saved tool
  selection, for the pause of an agent whose chat cannot run and for a turn
  that replaces a paused one. Run
  `quip restart` after updating; until then the client reports a version
  mismatch with the running daemon.
- The first environment refresh or directory override moves the journal to
  schema 17 and saves a backup of the previous schema. Earlier builds refuse
  the journal after that; roll back by restoring the backup.
- A turn, `!` command or goal step whose directory or environment snapshot is
  gone, or whose snapshot cannot be read, is refused before anything is
  committed, never run with the daemon's own environment. The message names
  the fix, and a typed detail lets clients act on it. A goal refused this way
  waits, and runs again once a refresh or directory override fixes its chat.
- Enter in a chat whose turn you paused, or a restart or an internal error
  interrupted, starts a new turn in its place instead of asking for
  `/run-resume`. The old turn ends cancelled with the reason `interrupted by
  the user; superseded by a new turn` and keeps what it wrote; tool calls it
  never ran get a `Not run` result, and queued input goes to the new turn.
  Goal turns, blocked ones such as a turn whose model request failed, and
  turns with a tool call still settling or of unknown outcome keep
  `/run-resume`; in a sub-agent's chat, Enter still sends guidance mail.
  [Terminal controls](https://github.com/sam0x17/quip/blob/main/docs/development.md#terminal-controls)
- Escape or `/pause` during a turn brings the messages queued for it back to
  the editor above your draft, steering first, then follow-ups, so Enter sends
  them as the new turn. Before, they stayed queued and ran when the turn was
  resumed. Goal and sub-agent turns, and turns on another branch, still keep
  their queue, and a queue too large for the editor stays queued.
  [Terminal controls](https://github.com/sam0x17/quip/blob/main/docs/development.md#terminal-controls)
- In fullscreen, Ctrl+Shift+F no longer opens transcript search over a
  question, the rename or delete dialog, a settings, model or permissions
  panel, or the tree, so Escape closes what is on screen instead of a search
  opened over it.
- A sub-agent whose directory or environment snapshot cannot be used pauses
  instead of failing, and its parent gets one message with the fix. It
  resumes on its own after a refresh or directory override, or within 30
  seconds of its directory coming back. Before, an agent that had not started
  failed, and one that had waited without a word.
  [Skills and captured environments](https://github.com/sam0x17/quip/blob/main/docs/development.md#skills-and-captured-environments)
- `/env` is a built-in command, so a prompt template or extension command
  named `env` no longer runs from the terminal client.
- A `settings.toml` that is removed while the daemon runs now means the
  defaults, full access, as a file missing at startup already did. Before,
  once the daemon had read a settings file, removing it left agents no tools.
  A file Quip cannot read now holds running turns until it is fixed, without
  taking their tools away, and a key this build does not know never widens
  the permissions.
  [Problems in settings.toml](https://github.com/sam0x17/quip/blob/main/docs/development.md#problems-in-settingstoml)
- Your own `!` and `!!` commands no longer check the agent permissions, as in
  Pi: you are the one running them.
- The transcript is decluttered. A successful tool call is one collapsed row,
  such as `Edited src/x.py (+3 -1)` or `Ran <cmd> (13 lines) · exit 1`, and
  consecutive calls share a row that counts them, such as `Read 3 files, ran
  2 commands`. Agent tools and agent mail have rows in words instead of JSON.
  Ctrl+O shows or hides every call's box, and in fullscreen a click shows or
  hides one item; Alt+O does the same from the keyboard. Thinking is hidden by
  default, and Ctrl+T shows or hides it. The `Pi 1.8` transcript preset in
  `/settings` and the `[appearance.collapse]` switches bring back Pi's boxes.
- A chat may sit at most 17 levels deep, root included, as deep as the
  deepest agent tree. `quip session new --parent` on a chat 17 levels deep
  exits 1 with `quip: InvalidRequest: invalid operation: chats nest at most 17
  levels deep, counting the root chat`; before, chats could nest without
  limit.

### Fixed

- At the shipped 32,768-token context with the Lightpanda browser on, a long
  turn compacts instead of blocking with "fixed prompt, tool and image costs
  leave no room for a summary". Quip charged the system prompt and tool
  schemas 1.125 tokens per byte, about 30,800 tokens, above the 24,576-token
  compaction trigger, where the Qwen4 tokenizer counts about 7,300. They are
  now estimated at two tokens per five bytes. With a `tokenizer_endpoint`,
  Quip counts them exactly when a compaction needs them, once per prompt and
  tool set. A context too small for them stops the turn before calling the
  model and names the context that fits, the browser's share and the
  tokenizer setting.
  [Development chats](https://github.com/sam0x17/quip/blob/main/docs/development.md#development-chats)
- `quip session import` into a 32,768-token chat now has about 12,500 usable
  tokens. It had about 5,300, below the 8,192 an import needs, so every import
  was refused.

### Fixed

- A settings save, or a step of a Quip update, could keep its lock for a
  moment after it finished if Quip was starting another process at the time.
  A `quip setup` or update right after it could then fail, saying that another
  operation held the settings lock or that another process was staging or
  applying a Quip update. Quip now unlocks these files before closing them.

## [0.1.0] - 2026-12-10

The first release on crates.io, published to reserve the crate names. It is a
pre-release of the current build;
[implementation progress](https://github.com/sam0x17/quip/blob/main/docs/progress.md)
records what has been verified and which release gates remain open.

### Added

- The `quip` command, installed by `quip-cli`: a terminal chat that follows
  Pi 1.8.0's layout, `quip resume` and `quip continue`, ephemeral chats, and
  `--print` and `--json` for scripts.
- A daemon that owns every session in a SQLite journal. Accepted work
  continues after the client disconnects and survives a restart. `quip daemon`
  installs and controls a launchd or systemd user service.
- Managed local inference. On Apple Silicon, `quip setup` installs oMLX and the
  8-bit abliterated Qwen4 model with verified, resumable downloads, and can
  reuse qwen-pi weights. On Linux, `quip setup --linux-candidate` installs the
  llama.cpp CUDA candidate for an RTX 4090. Models load on demand and unload
  after an idle timeout. `quip engine` and `quip doctor` report on both.
- Native `read`, `write`, `edit`, `bash`, `grep`, `find` and `ls` tools, a
  per-chat Lightpanda browser, MCP servers over stdio and Streamable HTTP, and
  native Rust extensions built with the `quip-tools` SDK.
- Automatic and manual context compaction, image attachments with
  image-aware context sizing, `/model` and `/effort`, and the `--model`,
  `--provider`, `--thinking` and `--list-models` launch flags.
- On-demand loading of installed Codex, Claude and Claude plugin skills, and
  the built-in `conversation-transfer` skill.
- Persistent goals with `/goal`, and delegated agents that work in their own
  Git worktrees and exchange questions, answers and updates over agent mail.
  Long shell commands move to background jobs when mail needs a reply.
- Chat history controls: `/tree`, `/fork`, `/clone`, `/rename`, and `/delete`
  with archive and restore.
- Export to HTML and JSONL, and import of Quip exports and Pi v3 sessions.
- Import from and export to Claude Code sessions and Codex threads, with
  credential redaction.
- Migration from qwen-pi: reviewed settings and chat import, and launchd
  service cutover with rollback.
- A Git install that follows `main` and updates itself with `quip update`.

[Unreleased]: https://github.com/sam0x17/quip/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/sam0x17/quip/releases/tag/v0.1.0
