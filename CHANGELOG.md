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
- The `immediate` apply class, for `[agents.permissions]` and `lightpanda`, in
  save receipts and `quip settings show --json`.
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
- `quip probe`, and `/probe` in chat, measure the largest context the managed
  engine holds on this host, with recall checked at each size, and save it as
  a capacity receipt. `--dry-run` keeps the result as a candidate that
  `--apply RUN` installs later; `--status`, `--cancel` and `--unpin` report,
  stop a run and remove pins earlier setups wrote. Setup runs the probe
  unless a measurement already matches or `--skip-probe` is given, and
  `quip doctor --probe` runs it before the report.
  [Saved settings and capacity](https://github.com/sam0x17/quip/blob/main/docs/development.md#saved-settings-and-user-services)
- Capacity receipts under `capacity/` in the state directory, one per host,
  backend build, model, weights and instance count. A managed engine applies
  the matching receipt each time it launches, so a new measurement takes
  effect at the next engine start. `/session`, `/model`, `quip status` and
  doctor name the ceiling in use and why it has that value, and the daemon
  holds the ceiling below a receipt that keeps meeting capacity errors.
- A `[capacity]` settings table: `auto_probe` (`prompt`, the default, `idle`
  or `off`) says whether a missing or stale receipt is only reported or also
  measured once the daemon has been idle for 10 minutes, and
  `allow_partial_offload`, on managed llama.cpp, keeps a load that spilled
  part of the model to the CPU. Both apply when the daemon next starts.
  Builds before the table refuse a file that has it; `quip daemon rollback`
  names the commands that remove it.
- `quip --version` and doctor's `version` check name the source commit, as in
  `quip 0.1.0 (7a1ba8403e19)`. A build from crates.io has no Git checkout and
  says `unknown` unless the packager sets `QUIP_BUILD_COMMIT`. The update
  check accepts a new release that prints either this form or the bare
  `quip 0.1.0`.
- Doctor's `engine` check reads the `inference-engine` intent file with the
  daemon's own parser: an engine `quip engine stop` left stopped is a warning
  that names `quip engine start`, and a file the daemon would refuse fails
  with the daemon's error. Its `capacity` check replaces the `context` check
  and reports the receipt, its health and the automatic probe.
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
- The local protocol is now 7, for turns that wait while `settings.toml`
  cannot be read and for environment bindings. Run `quip restart` after
  updating; until then the client reports a version mismatch with the running
  daemon.
- The first environment refresh or directory override moves the journal to
  schema 17 and saves a backup of the previous schema. Earlier builds refuse
  the journal after that; roll back by restoring the backup.
- A turn, `!` command or goal step whose directory or environment snapshot is
  gone, or whose snapshot cannot be read, is refused before anything is
  committed, never run with the daemon's own environment. The message names
  the fix, and a typed detail lets clients act on it. A goal refused this way
  waits, and runs again once a refresh or directory override fixes its chat.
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
- On Linux, Quip asks llama.cpp for every layer on the GPU with its fit logic
  off, so a model and context that do not fit fail to load instead of
  quietly moving tensors to the CPU and running slower.
  `[capacity] allow_partial_offload` brings the spill back for those who
  want it.
- An unmeasured Mac's automatic context is now a conservative fallback,
  262,144 tokens with 128 GiB of unified memory or more and 131,072 below,
  instead of the model's 1,048,576, which a 128 GiB Mac cannot hold. A chat
  above the fallback compacts at its next turn until `quip probe` measures
  the Mac; a `context_tokens` pin keeps its value.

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
