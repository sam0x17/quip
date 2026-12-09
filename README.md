# <img src="assets/quip-textmark.svg" alt="Quip" width="160">

A local coding agent written in Rust, with a Pi-inspired terminal interface and daemon-owned sessions.

The daemon runs chats and goals after you close the terminal. Quip includes file, search and shell tools, a per-chat Lightpanda browser, configurable MCP servers, automatic context compaction, and on-demand loading of installed Codex and Claude skills.

## Run on a Mac

On Apple Silicon with macOS 15 or later, at least 96 GiB of unified memory, and Cargo on your PATH, install the development build from GitHub and start its user service.

```sh
cargo install --locked --git https://github.com/sam0x17/quip quip-cli && quip setup
```

Setup defaults to the 8-bit abliterated Qwen4 model. The download is about 62 GB. Quip can reuse verified qwen-pi weights at their existing location. The daemon loads the model on demand and unloads it after the configured idle timeout. Run `quip doctor` to check the installation.

The Git install checks for updates when you open a terminal chat. Use `quip update --wait` to check immediately, or turn off **Automatic Quip updates** in `/settings`.

## Try the Linux candidate

On x86_64 Linux with a 24 GiB GeForce RTX 4090, driver 570.124.06 or newer, and at least 60 GiB of system RAM visible to Linux, use the development build.

```sh
cargo install --locked --git https://github.com/sam0x17/quip quip-cli && quip setup --linux-candidate
```

Setup installs a private llama.cpp CUDA environment and a systemd user service. The default Q3_K_M weights and F16 projector total 30.6 GB. The candidate starts at 8,192 context tokens, 1,024 output tokens and one inference slot. GPU inference, the largest usable context and idle reloading still need real-hardware qualification. [Linux feasibility and measurements](docs/linux-feasibility.md)

## Chat

```sh
quip                         # New interactive chat in this directory
quip resume                  # Cross-project session picker
quip resume SESSION_ID       # Attach to a saved or running chat
quip continue                # Most recent root chat in this directory
quip --ephemeral             # Keep this chat in daemon memory
quip --print 'Inspect the failing tests'
quip --json 'Inspect the failing tests'
```

Attach files at launch with `quip "@notes for review.md" @screenshot.png "Compare these"`. In a chat, drop files into the editor or press Ctrl-V to paste from the clipboard. Quip sends the captured contents, including when you queue the message for later. Each file can be up to 4 MiB. Images can be PNG, JPEG, GIF, or WebP.

Inside a chat, use `/rename`, `/tree`, `/fork`, and `/clone` to manage its history. Use `/goal` to start or inspect ongoing work and `/agents` to see delegated tasks or send a reply. Coding agents use separate Git worktrees by default. While a turn runs, Enter steers after its current tool group, Alt+Enter queues a follow-up, and Alt+Up brings queued text back into the editor. Use Ctrl-X or `/copy` to copy the last assistant reply. Double Ctrl-C detaches the terminal. Type `/hotkeys` for the keyboard shortcuts.

`/export` saves the chat as a self-contained HTML page in the working directory, with every branch, a tree of entries, rendered Markdown, and the system prompt and tools. `/export chat.jsonl` writes a file that keeps every branch and attachment but not the captured environment. `/import chat.jsonl` asks for confirmation, then opens a Quip export or a Pi v3 session as a new chat bound to the current environment. If the recorded directory does not exist here, it offers to use the current one instead. Paths accept `~/` and `file://` as in Pi. Nothing in the file runs, and importing the same file again returns the same chat. From a shell, use `quip session export ID [PATH]`, `quip session import PATH`, or `quip --export FILE` to render a session file without the daemon. [Export and import](docs/development.md#export-and-import-chats)

Open **Agent permissions and coordination** in `/settings` to change file, shell, browser, and subagent access for all chats. Saved permissions take effect on the next tool call. The same panel sets the maximum number of active children per agent (default 4), the maximum nesting depth (default 2), and the workspace for new subagents.

Quip compacts context automatically as a chat fills up. In an idle chat, use `/compact` to summarize older messages now. You can tell it what to preserve, for example `/compact keep the failing tests and the attempted fixes`. The original messages and tool results stay in the transcript.

The development daemon also runs on x86_64 Linux with an existing Qwen-compatible endpoint. The macOS migration command supports explicit qwen-pi service cutover and rollback. Additional Pi interface controls are under development. [Development guide](docs/development.md) · [Implementation progress](docs/progress.md) · [Reviewed plan](docs/implementation-plan.md)

Quip uses oMLX on Apple Silicon, llama.cpp for the Linux CUDA candidate, and Lightpanda for browsing. Its pinned oMLX patch fixes a Qwen4 prefill cache leak.

MIT licensed. The crate author is [sam0x17](https://github.com/sam0x17).

The workspace pins Rust 1.100.0 and supports a minimum of Rust 1.89.
