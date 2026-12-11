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

### Changed

- The transcript is decluttered. A successful tool call is one collapsed row,
  such as `Edited src/x.py (+3 -1)` or `Ran <cmd> (13 lines) · exit 1`, and
  consecutive calls share a row that counts them, such as `Read 3 files, ran
  2 commands`. Agent tools and agent mail have rows in words instead of JSON.
  Ctrl+O shows or hides every call's box, and in fullscreen a click shows or
  hides one item; Alt+O does the same from the keyboard. Thinking is hidden by
  default, and Ctrl+T shows or hides it. The `Pi 1.8` transcript preset in
  `/settings` and the `[appearance.collapse]` switches bring back Pi's boxes.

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
