# <img src="assets/quip-textmark.svg" alt="Quip" width="160">

A local coding agent written in Rust, with a Pi-inspired terminal interface and daemon-owned sessions.

The daemon runs chats and goals after you close the terminal. Quip includes file, search and shell tools, a per-chat Lightpanda browser, configurable MCP servers, native Rust extensions, automatic context compaction, and on-demand loading of installed Codex and Claude skills.

## Run on a Mac

On Apple Silicon with macOS 15 or later, at least 96 GiB of unified memory, and Cargo on your PATH, install the development build from GitHub and start its user service.

```sh
cargo install --locked --git https://github.com/sam0x17/quip quip-cli && quip setup
```

Setup defaults to the 8-bit abliterated Qwen4 model. The download is about 62 GB. Quip can reuse verified qwen-pi weights at their existing location. The daemon loads the model on demand and unloads it after the configured idle timeout. Run `quip doctor` to check the installation.

The Git install checks for updates when you open a terminal chat. Use `quip update --wait` to check immediately, or turn off **Automatic Quip updates** in `/settings`.

An install from crates.io checks for new releases instead. When you open a terminal chat, Quip requests `https://index.crates.io/qu/ip/quip-cli` in the background at most once a day. The request carries `User-Agent: quip/<version>` and, after the first check, the `If-None-Match` tag that crates.io returned, and nothing else about you. When a newer release exists, the next terminal chat asks whether to update now, ask again next time, or skip that version. **Update now** runs `cargo install --locked quip-cli@<version>`, restarts the daemon once no turn is active, and opens the chat on the new version. A daemon that runs another Quip install's build is left as it is. To turn the check off, clear **Automatic Quip updates** in `/settings` or set `QUIP_NO_UPDATE_CHECK=1`. It is also off when `CI` is set. Git and path installs never contact crates.io. [Update check design](docs/update-check.md)

## Try the Linux candidate

On x86_64 Linux with a 24 GiB GeForce RTX 4090, driver 570.124.06 or newer, and at least 60 GiB of system RAM visible to Linux, use the development build.

```sh
cargo install --locked --git https://github.com/sam0x17/quip quip-cli && quip setup --linux-candidate
```

Setup installs a private llama.cpp CUDA environment and a systemd user service. The default Q3_K_M weights and F16 projector total 30.6 GB. The candidate defaults to 32,768 context tokens, 1,024 output tokens and one inference slot. After the idle timeout, Quip unloads the model so its llama.cpp process exits and frees the GPU. The next request loads it again. systemd stops the service at logout unless user lingering is on. Setup and `quip doctor` report it and print `loginctl enable-linger`; Quip never enables it. GPU inference, the largest usable context and idle unloading still need real-hardware qualification. [Linux feasibility and measurements](docs/linux-feasibility.md)

## Chat

```sh
quip                         # New interactive chat in this directory
quip resume                  # Cross-project session picker
quip resume SESSION_ID       # Attach to a saved or running chat
quip continue                # Most recent root chat in this directory
quip --ephemeral             # Keep this chat in daemon memory
quip --model ID:low          # Start with another model and thinking level
quip --list-models qwen      # Models matching qwen, with their limits
quip --print 'Inspect the failing tests'
quip --json 'Inspect the failing tests'
```

Attach files at launch with `quip "@notes for review.md" @screenshot.png "Compare these"`. In a chat, drop files into the editor or press Ctrl-V to paste from the clipboard. Quip sends the captured contents, including when you queue the message for later. Each file can be up to 4 MiB. Images can be PNG, JPEG, GIF, or WebP. Context sizing charges an image for its pixel dimensions, not its file size: a 1920 x 1080 screenshot counts as 2,042 tokens however it is encoded. Quip sends images at their original size. The oMLX and llama.cpp servers that Quip manages scale large ones down. An endpoint that Quip does not manage is charged as if it might not.

Inside a chat, use `/rename`, `/tree`, `/fork`, and `/clone` to manage its history. `/delete` deletes the current chat after a confirmation that defaults to No: only `y` deletes. In the resume picker, Ctrl-D asks the same question for the selected chat. Deleting archives the chat with its delegated agent chats and cancels any paused work; it refuses while the chat is still working. The transcript stays in the journal. List deleted chats with `quip session list --archived` and restore one with `quip session unarchive ID`. An ephemeral chat exists only in memory, so deleting it discards it and it cannot be restored. Use `/goal` to start or inspect ongoing work and `/agents` to see delegated tasks or send a reply. Coding agents use separate Git worktrees by default. While a turn runs, Enter steers after its current tool group, Alt+Enter queues a follow-up, and Alt+Up brings queued text back into the editor. Use Ctrl-X or `/copy` to copy the last assistant reply. In the fullscreen chat, Ctrl-Shift-F searches the transcript and Ctrl-Up or Ctrl-Down jumps between prompts. Double Ctrl-C detaches the terminal. Type `/hotkeys` for the keyboard shortcuts.

`/export` saves the chat as a self-contained HTML page in the working directory, with every branch, a tree of entries, rendered Markdown, and the system prompt and tools. `/export chat.jsonl` writes a file that keeps every branch and attachment but not the captured environment. `/import chat.jsonl` asks for confirmation, then opens a Quip export or a Pi v3 session as a new chat bound to the current environment. If the recorded directory does not exist here, it offers to use the current one instead. Paths accept `~/` and `file://` as in Pi. Nothing in the file runs, and importing the same file again returns the same chat. From a shell, use `quip session export ID [PATH]`, `quip session import PATH`, or `quip --export FILE` to render a session file without the daemon. [Export and import](docs/development.md#export-and-import-chats)

`quip session external list --from claude` lists the Claude Code sessions recorded in the current folder, newest first; `--from codex` lists Codex threads. Add `--all` for every session, `--include-archived` for archived Codex threads, or `--json` for scripts. It reads `$CLAUDE_CONFIG_DIR` or `~/.claude` and `$CODEX_HOME` or `~/.codex` directly, without the daemon, and exits 7 when the store is missing. [Claude Code and Codex sessions](docs/development.md#claude-code-and-codex-sessions)

`quip session import --from claude --latest` imports the newest Claude Code session recorded in the current folder as a new chat; use `--session-id ID` or a file path instead, and `--from codex` for Codex threads, including compressed `.jsonl.zst` rollouts. A Claude Code or Codex file passed without `--from` is recognized. Add `--dry-run` to see what the chat would hold without creating it, and `--yes` to import without the confirmation prompt, which scripts need. The history is fitted to the new chat's context: older turns are summarized and the newest kept, within half the usable window unless `--fill` or `--budget-tokens` says otherwise. Nothing from the transcript runs, a call that never got a result is marked as not run, and the values of credential variables in your current environment are redacted from it. The chat runs in the current folder unless `--cwd` or `--use-recorded-cwd` says otherwise. Importing the same file again returns the same chat; a session that has grown since becomes a new chat. [Importing a session](docs/development.md#importing-a-session)

`quip session export CHAT --to claude` writes a chat as a new Claude Code session recorded in the current folder and prints the `claude --resume` command that continues it; `--to codex` writes a new Codex thread for `codex resume`. Quip sizes the history for the model your Claude Code or Codex would use there, keeps the newest turns and summarizes the rest within half its usable window (`--fill` and `--budget-tokens` change that), and writes tool calls and their output as text. A Codex thread is stamped with the provider Codex is configured to use; if your recent threads use another, Quip warns and `--codex-provider ID` picks a configured one. Credential values from the chat's environment are redacted, and an existing file is never overwritten. Add `--dry-run` to see the plan and `--yes` to write without the confirmation prompt. [Exporting a session](docs/development.md#exporting-a-session)

In a chat, ask Quip to bring in a Claude Code or Codex conversation, or to hand the chat over to one. The built-in `conversation-transfer` skill runs these commands, reports how much of the history fits, and asks before it writes anything. Processes Quip starts for a chat, such as its shell commands, find the chat's id in `QUIP_SESSION_ID`, and its daemon's directories in `QUIP_HOME` and `QUIP_CONFIG_HOME`. Set `builtin = false` under `[skills]` to turn the skill off. [Moving conversations](docs/interchange.md)

Open **Agent permissions and coordination** in `/settings` to change file, shell, browser, and subagent access for all chats. Saved permissions take effect on the next tool call. The same panel sets the maximum number of active children per agent (default 4), the maximum nesting depth (default 2), and the workspace for new subagents.

Use `/model` to change a chat's model, reasoning effort and context ceiling in one panel. `/effort` opens it on the effort row, and `/effort high` sets the level directly. Each chat uses the largest context the daemon allows unless you choose a smaller ceiling. That limit is the smallest of the model limit, the backend limit and a capacity measurement for this host, when one has been recorded. `quip doctor` reports the limit and why it has that value.

At launch, `--model PATTERN`, `--provider NAME` and `--thinking LEVEL` choose the chat's model and level as Pi's flags do, before the first turn, in a new chat, `resume`, `continue` or `--print`. An unknown model prints Pi's error and exits before the chat opens. `--list-models [SEARCH]` prints Pi's model table, from the saved settings when no daemon is running. [Launch flags](docs/development.md#terminal-controls)

Native extensions add model tools, slash commands, and transcript panels. Add one under `[extensions.NAME]` in `~/.quip/settings.toml`, then turn it on with `quip extension enable NAME`. [Native extensions](docs/development.md#native-extensions) explains the settings, and [hello-extension](examples/hello-extension) is a small example.

Quip compacts context automatically as a chat fills up. In an idle chat, use `/compact` to summarize older messages now. You can tell it what to preserve, for example `/compact keep the failing tests and the attempted fixes`. The original messages and tool results stay in the transcript. A summary keeps text but not images, so automatic compaction never summarizes the message you just sent if it has images. If that message is too large to fit beside a summary, the turn stops and asks you to send fewer images.

The development daemon also runs on x86_64 Linux with an existing Qwen-compatible endpoint. The macOS migration command supports explicit qwen-pi service cutover and rollback. Additional Pi interface controls are under development. [Development guide](docs/development.md) · [Implementation progress](docs/progress.md) · [Reviewed plan](docs/implementation-plan.md)

Quip uses oMLX on Apple Silicon, llama.cpp for the Linux CUDA candidate, and Lightpanda for browsing. Its pinned oMLX patch fixes a Qwen4 prefill cache leak.

MIT licensed. The crate author is [sam0x17](https://github.com/sam0x17).

The workspace pins Rust 1.100.0 and supports a minimum of Rust 1.89.
