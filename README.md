<p align="center">
  <img src="https://raw.githubusercontent.com/sam0x17/quip/main/assets/quip-textmark.svg" alt="Quip" width="200">
</p>

<p align="center">
  A local coding agent written in Rust, with a terminal interface and daemon-owned sessions.
</p>

<p align="center">
  <a href="https://crates.io/crates/quip-cli"><img alt="crates.io" src="https://img.shields.io/crates/v/quip-cli.svg?label=crates.io"></a>
  <a href="https://docs.rs/quip-tools"><img alt="docs.rs" src="https://img.shields.io/docsrs/quip-tools?label=docs.rs"></a>
  <a href="https://github.com/sam0x17/quip/actions/workflows/checks.yml?query=branch%3Amain"><img alt="CI" src="https://github.com/sam0x17/quip/actions/workflows/checks.yml/badge.svg?branch=main"></a>
  <a href="https://github.com/sam0x17/quip/blob/main/LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-blue.svg"></a>
  <a href="https://github.com/sam0x17/quip/blob/main/docs/development.md"><img alt="MSRV 1.89" src="https://img.shields.io/badge/MSRV-1.89-orange.svg"></a>
  <a href="https://crates.io/crates/quip-cli"><img alt="Downloads" src="https://img.shields.io/crates/d/quip-cli.svg"></a>
</p>

Quip runs your chats in a local daemon, so work continues after you close the terminal. It ships its own file, search and shell tools, a per-chat Lightpanda browser, configurable MCP servers, native Rust extensions, automatic context compaction, and on-demand loading of installed Codex and Claude skills. `quip setup` installs and manages a local model: Qwen4 on oMLX on Apple Silicon, or a llama.cpp CUDA candidate on Linux.

## Install

```sh
cargo install --locked quip-cli && quip setup
```

This installs the `quip` command from [crates.io](https://crates.io/crates/quip-cli) and prepares a Mac for local inference. On Linux with an RTX 4090, run `quip setup --linux-candidate` instead, as described under Setup. If you do not have `cargo`, install Rust with [rustup](https://rustup.rs). Building Quip also needs a C compiler and linker, such as the Xcode Command Line Tools on macOS.

Run `quip doctor` to check the installation.

## Highlights

- **Daemon-owned chats.** The daemon owns every accepted turn. Use `/close` to leave saved work running and reattach later with `quip resume`.
- **Goals and agents.** `/goal` keeps working toward an objective across turns. Delegated agents ask and answer questions over agent mail, and coding agents use separate Git worktrees by default.
- **[Local images and music](https://github.com/sam0x17/quip/blob/main/docs/media.md).** Ask a saved, full-access chat to draw a scene or compose a song. Quip asks before installing Z-Image-Turbo or [ACE Music](https://acemusic.ai) v1 Flash on the daemon host and shows download progress in the terminal. Open image previews in the chat and save songs as FLAC. Use `quip mcp media` to connect services you already run.
- **Built-in tools.** File, search and shell tools are built in, and search runs in Rust without `fd` or `ripgrep`. Each chat can have its own Lightpanda browser and the MCP servers you configure, over stdio or Streamable HTTP.
- **Extensions and skills.** Native Rust extensions add model tools, slash commands and transcript panels. Installed Codex and Claude skills load on demand.
- **Local inference.** Setup downloads and verifies the model. The daemon loads it on demand and unloads it after an idle timeout.
- **Portable history.** Export chats as HTML or JSONL, import v3 session files from Earendil's coding agent, and move conversations to and from Claude Code and Codex.
- **Scriptable.** Use `--print` for a text reply, `--json` for native events or `--mode json` for session events. [`quip rpc`](docs/rpc.md) keeps a chat open over JSONL.

## Requirements

| Host | Requirements |
| --- | --- |
| Mac | Apple Silicon, macOS 15 or later, at least 96 GiB of unified memory |
| Linux candidate | x86_64, a 24 GiB GeForce RTX 4090, NVIDIA driver 570.124.06 or newer, at least 60 GiB of system RAM visible to Linux |
| Existing endpoint | x86_64 Linux or an Apple Silicon Mac, with a Qwen-compatible chat-completions endpoint you already run |

Building Quip needs Rust 1.89 or later with Cargo, and a C compiler and linker. Coding agents' worktrees and the Git install use Git.

## Setup

Interactive setup offers tab completion for `quip model download` in standard Bash, Zsh and Fish profiles. Press Enter at `[Y/n]` to accept, then open a new shell. For Bash login shells, make sure your login profile loads `~/.bashrc`. To load completions in your current shell, run `source <(quip completions zsh)`, `source <(quip completions bash)` or `quip completions fish | source`.

### Mac

On Apple Silicon with macOS 15 or later, at least 96 GiB of unified memory, and Cargo on your PATH, install Quip and start its user service:

```sh
cargo install --locked quip-cli && quip setup
```

You can also run setup over SSH on a Mac without a desktop login. Quip registers its service with launchd in your user account. If you previously installed Quip from the desktop, log in at the Mac or run `quip daemon install` followed by `quip start` over SSH to switch to a background service.

Setup defaults to the 8-bit abliterated Qwen4 model. The download is about 62 GB. Quip can reuse verified weights from the legacy Qwen harness at their existing location. The daemon loads the model on demand and unloads it after the configured idle timeout. Setup uses your existing measurements or estimates a context of up to 262,144 tokens from unified memory, model memory mode and instance count. You can start chatting immediately. Run `quip doctor` to check the installation.

If you have one installed model running entirely in memory, run `quip probe` to measure its limit. Then use `quip capacity plans` to see the saved choice and available measurements. If Quip has also verified the fixed plan `2x65536`, for example, `quip capacity use 2x65536` allows two concurrent requests with 65,536 tokens each. Return to automatic sizing with `quip capacity use automatic`.

In a chat running locally on the Mac, open `/settings` and select **Review measured capacity plans** to make the same choice. Save or discard any other edits first. The change affects every chat on this Mac.

The daemon waits for running turns to finish before switching plans. Add `--wait 2m` to limit the wait to two minutes, or `--at-request-boundary` to switch between model requests during a turn. A stopped engine stays stopped until you run `quip engine start`.

### Linux

On x86_64 Linux with a 24 GiB GeForce RTX 4090, driver 570.124.06 or newer, and at least 60 GiB of system RAM visible to Linux, use the Linux candidate:

```sh
cargo install --locked quip-cli && quip setup --linux-candidate
```

Setup enables and starts the Quip systemd user service. On first registration, Quip requests **user lingering** through `loginctl`. This lets enabled services for your account start at boot and keep running after logout. A fresh `quip daemon install` also requests lingering and leaves Quip stopped until you run `quip daemon start`.

If Quip needs your help to enable lingering, run `loginctl enable-linger` on the host and check with `quip doctor`. If you later turn lingering off, setup and updates respect that choice.

On a managed Linux host, including over `quip connect`, open **GPU Allocation** in `/model` to set the maximum VRAM Quip may use on each card. The preview shows how many 256K chats fit, then fills any remaining space with 128K chats. You can also see how many chats fit at 128K alone. Open **GPU memory limits** in `/settings` for the same controls. Drag a slider or use Left and Right. Set a card to 0% to leave it free for other applications. The limits follow the cards if their driver indexes change. The [GPU settings](docs/development.md#gpu-memory-limits) also work from the command line.

Setup installs a private llama.cpp CUDA environment. The default Q3_K_M weights and F16 projector total 30.6 GB. Quip estimates a context for the selected cards and installed model. With the default weights, expect 131,072 tokens on one RTX 4090 and 262,144 across two. If GPU memory is unknown the estimate falls back to 32,768. Explicit settings and compatible measurements still apply. After the idle timeout, Quip unloads the model so its llama.cpp process exits and frees the GPU. The next request loads it again.

On December 9, 2026, both Q3_K_M variants passed agent, vision, reasoning, long-context and idle-unload checks on an RTX 4090 at up to 184,320 context tokens. Quip asks llama.cpp for every layer on the GPU, so a model and context that do not fit fail to load instead of quietly moving tensors to the CPU. The Linux catalog entry stays unqualified until the shipped context is decided. [RTX 4090 qualification](https://github.com/sam0x17/quip/blob/main/docs/linux-feasibility.md#rtx-4090-qualification)

### Other models

Run `quip models` for separate tables of installed models and available downloads. Each download has a command you can copy, such as `quip model download qwen4-standard`. Use `quip models verify` to check all local models offline, or `quip models verify qwen4-standard` to check just one.

Open `/model`, highlight an available model with the arrow keys and press **d** to download it. The progress bar shows the transfer and verification. Choose **Switch this chat** after verification. If you already downloaded the model, select it under **Installed**. With `quip connect`, the remote host downloads and stores the files.

To change the default instead, highlight a model under **Model** in `/settings`. Press **d** if it needs a download. After verification, return to the list, choose the model and save. Your other draft edits stay in the panel.

The picker shows full local model names, including the weight format. Search by name or ID, press Enter to choose a model, then pick a reasoning level. The footer uses the short ID when space is tight.

**Muse Glimmer 1.5 and Mistral 5 Nano Preview** support text, image input and tools. Both start at **high**. Choose **low** for shorter reasoning or **xhigh** for the highest level (called **max** on Nano). These are experimental options. Qwen4 remains the default. Performance and context limits depend on the host and the specific weights.

| Model ID | Apple Silicon weights | Linux weights |
| --- | --- | --- |
| `muse-glimmer-1-5-standard` | QAD INT4 | INT4-Q4_K |
| `muse-glimmer-1-5-abliterated` | OpenUncensored 4-bit | OpenUncensored Q4_K_M |
| `muse-glimmer-1-5-qad-abliterated` | Abliterated QAD INT4 | Abliterated INT4-Q4_K |
| `mistral-5-nano-standard` | oQ4e | Q2_K |
| `mistral-5-nano-abliterated` | OpenUncensored oQ4e | OpenUncensored APEX-I-Mini |
| `mistral-5-nano-heretic` | Heretic oQ4e | Heretic IQ3_XXS |
| `mistral-5-nano-kitani` | Kitani oQ4e | Kitani APEX-I-Mini |

Allow about 17–21 GB of disk for Muse, 58–59 GB for Nano on Mac or 42–47 GB for Nano on Linux. The context cache needs additional memory. Use `quip models` on the engine host for the exact download. Read the license for each model before you install it. Modified weights can change refusal behavior and accuracy.

These families need managed oMLX 0.8.9 or llama.cpp b13805. Choosing a downloaded model in `/model` prepares the engine on the host and switches only this chat. If the engine needs an upgrade, Quip downloads it and restarts the idle service. Your default stays the same. If the host is busy, try again after the active work finishes. Esc cancels the chat switch. An engine upgrade already underway can finish in the background.

On Apple silicon, **Muse Glimmer 1.5 QAD** (standard and abliterated) supports [DFlash-2](https://huggingface.co/seudonym/Muse-Glimmer-1.5-30B-QAT-INT4-DFlash2-MLX-4bit). Existing selections use DFlash-2 by default. To change it for just one variant, open **/settings → Model**, highlight that variant, press **f** and save. The change applies when the service restarts. Turning it off keeps the draft files. When the managed engine has enough memory, it downloads a shared 1.87 GB draft model in the background and switches over after active requests finish. With `quip connect`, the remote Mac handles both downloads and runs the model. You can keep chatting with Muse if the draft download fails. Quip tries again on the next engine start.

On an older Quip installation, rerun setup with your **existing default** to refresh the engine. For example, to keep Qwen4 Uncensored, run `quip setup --model qwen4-abliterated` on the Mac or `quip setup --linux-candidate --model qwen4-abliterated` on Linux, then select Muse in `/model`. Use `quip probe` to measure a suitable context on the host.

To try [NVIDIA Nemotron Labs Cascade 3 30B A3B](https://huggingface.co/nvidia/Nemotron-Labs-Cascade-3-30B-A3B), select it under **Available** or run `quip model download nemotron-cascade-3`. This experimental option is text-only and offers **high** (thinking on) and **off**. Earlier images stay in the chat and appear as placeholders to Cascade. Allow about 33.6 GB of disk space for the Mac oQ8e weights or 19.9 GB for the default Linux Q3_K_M weights. Quip also recognizes the pinned Linux Q4_K_M weights (24.5 GB). Context requires additional memory. Qwen4 Uncensored remains the default.

To review a download first, press **Enter** on an available model or type `/model install ID` to see its size and license. You can close the screen while the service works. Open the row again to check progress or resume a paused install.

If you choose **Stop** before the service answers, Quip withdraws the request. It cancels a download only when the service can confirm that this request started it. If the outcome is unclear, reopen `/model` to check the current job.

After verification, **Switch this chat** uses the model for this chat when the engine can serve it. **Set as default** opens the Model row in `/settings`. Save there to change the default. Once the managed engine lists the new default, chats following it switch on their next turn. A running turn keeps its model, and chats with their own selection keep it until you change it. Requests for a newly installed model may wait for the current work to finish. If you haven't set up a managed engine, use `quip setup --model ID` on Mac or `quip setup --linux-candidate --model ID` on Linux.

In `/model`, highlight an installed model and press **x** or run `/model remove ID`. Check the host, location and estimated space freed, then choose **Yes** to remove it. **No** is selected initially. Over SSH this affects the remote host. Quip protects the default model, active work and shared files. To unregister a model and keep its files, run `quip model remove ID --keep-files`.

Run `quip model install ID` to follow a service job, or add `--detach` to leave it running. `quip model jobs` shows job IDs for `quip model pause JOB`, `quip model resume JOB` and `quip model cancel JOB`. Cancel keeps downloaded files. With no running service, an interactive install can download in the terminal. A detached install requires the service.

[Prepare model files](https://github.com/sam0x17/quip/blob/main/docs/development.md#prepare-model-files) · [Model install jobs](https://github.com/sam0x17/quip/blob/main/docs/development.md#model-install-jobs)

### When Hugging Face is unavailable

Models download from Hugging Face. If Hugging Face cannot be reached or refuses the download, `quip setup` and `quip model download` can continue from the [Pirate Face](https://pirateface.co) BitTorrent swarm. The Quip service's install jobs never use it: where it would apply, the job stops and names `quip model download ID` to run in a terminal. Quip shows a notice first, because trackers, DHT nodes and peers can see your IP address and which model you download, and on a terminal it waits five seconds so Ctrl-C can stop it. Every file must match the SHA-256 Quip pins before it is installed, and Quip stops sharing each torrent once all of its files are verified. Not every model is mirrored, and the swarm may have no seeders. To turn the fallback off, run `quip settings set pirate_face_fallback false`. [Model downloads and the Pirate Face fallback](https://github.com/sam0x17/quip/blob/main/docs/development.md#model-downloads-and-the-pirate-face-fallback)

### An existing endpoint

On x86_64 Linux or an Apple Silicon Mac, the daemon can use an existing Qwen-compatible chat-completions endpoint instead of a managed model. `quip daemon run --endpoint URL` starts a foreground daemon. For a persistent service, save the execution profile with `quip settings`, then run `quip daemon install` and `quip daemon start`. The [development guide](https://github.com/sam0x17/quip/blob/main/docs/development.md#development-chats) covers endpoint options and isolated state directories.

### Updates

After an update, look for **What’s new in Quip** in an idle chat. Press **F8** to dismiss the box or click **Dismiss** in fullscreen. Quip remembers your choice in the local profile, even over `quip connect`. Use `/changelog` to read the notes again.

A crates.io install checks for new releases when you open a terminal chat, in the background and at most once a day. It requests `https://index.crates.io/qu/ip/quip-cli` and sends only `User-Agent: quip/<version>` and the cache tag crates.io returned last time. When a newer release exists, the next chat asks whether to update now, ask again next time, or skip that version. **Update now** runs `cargo install --locked quip-cli@<version>`, restarts the daemon once no turn is active, and opens the chat on the new version. Turn the check off with **Automatic Quip updates** in `/settings` or `QUIP_NO_UPDATE_CHECK=1`; it is also off when `CI` is set. [Update check design](https://github.com/sam0x17/quip/blob/main/docs/update-check.md)

### Follow main

To track the latest development build instead of crates.io releases, install from GitHub:

```sh
cargo install --locked --git https://github.com/sam0x17/quip quip-cli && quip setup
```

The Git install checks for updates when you open a terminal chat and every five minutes while it stays open. All terminals share the same check interval. With `quip connect`, each machine uses its own settings. Quip builds in the background and switches between turns once all active work finishes. An untouched blank tab reopens automatically. Edited unsaved chats and temporary chats hold the update until saved or closed.

Type `/update` in a saved chat to check now, even with automatic checks off. Keep chatting while Quip builds. With `quip connect`, this requests an update on both machines and reports each result separately. An older host may leave the remote update unconfirmed. Use `quip update --wait` on that host to check directly.

You can also run `quip update --wait` in a second terminal. The new build takes over once all active turns and background jobs across chats finish. Closing a saved chat leaves its jobs running. Use `/ps` to check this chat or `/jobs` to check across chats. The in-chat `/reload` command refreshes settings and resources in the current build.

If you see **update recovery · daemon start failed**, Quip had trouble restarting the previous service. With `quip connect`, **Local** means the computer running the terminal and **Remote** means the SSH host. Check `quip daemon status` on that machine. See [resuming a failed Mac update](docs/development.md#resuming-a-failed-mac-update) before retrying. The version below the editor logo is the running terminal client’s version.

You can turn off **Automatic Quip updates** in `/settings`. Installs pinned to a tag, commit or another branch keep their selected source.

Run `quip update` in a second terminal to watch an update already in progress. Both terminals show elapsed build time and an estimated time remaining. The first estimate is ten minutes. Quip then uses the average of your last eight successful builds of the same kind (Git or crates.io). Closing the watcher leaves the original update running.

### Moving to a new machine

Run `quip clean` before a migration to clear cached builds in `~/.quip/target` and the managed oMLX inference cache. Quip keeps your models, chats and settings. On macOS, Quip marks both caches for exclusion from Time Machine. The next update and the first prompt after cleanup can take longer.

After a move to another Mac, Quip automatically rechecks copied oMLX models at startup if their verification receipts still match the paths and catalog entries. If a receipt is still stale, run `quip models verify ID` even if the daemon is down. Use `quip model download ID` to repair missing or damaged files.

## Quick start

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

Bare text such as `quip hello` shows the same help as `quip --help`. Type `/hotkeys` in a chat for the keyboard shortcuts.

## Using Quip

### Chats and attachments

When a long reply is streaming, press **Ctrl+O** or click **Show earlier output** to inspect it. Quip keeps up to 1 MiB of live content and tells you when an earlier part is unavailable. Once the reply is saved, choose **Show saved text** to read beyond the preview. This also works for long messages you sent. From the keyboard, press **Alt+O**, select the item with the arrow keys and press **Enter**.

Press **Esc** or use the collapse control at the top to return. If the expanded message is taller than the chat area, there's another collapse control at the bottom.

While you drag to select text in fullscreen, the footer tells you when releasing the mouse will copy the selection. With automatic copying off, it shows your configured copy shortcut when available.

A plain `quip` launch starts with a blank draft. Quip saves the chat when you send a message, start a goal or take an action that needs a saved chat, such as naming it. Terminals attached to the same saved chat share its timeline. Your unsent draft stays in your terminal.

Use `/anon` to keep a conversation in memory. In an existing conversation you can start empty or copy the current context. The original stays saved. An empty chat goes straight into anonymous mode. Closing or disconnecting discards the anonymous conversation. Changes to files and other tool effects persist. External tools and model providers may retain data.

Attach files in print mode with `quip --print "@notes for review.md" @screenshot.png "Compare these"`. In the terminal, drop files into the editor or press Ctrl-V to paste. Quip captures the contents when you paste, including when you queue the message for later. In a remote chat, transfer starts before you press Enter.

Quip accepts PNG, JPEG, GIF and WebP images. You can attach up to 16 files totaling 32 MiB. Quip keeps images that fit and shrinks larger pastes locally to fit both the 16 MiB per-image limit and the space left in the draft. It reserves space for documents first, then shares the rest among the new images. Resizing is limited to 40 megapixels. Drop a PDF or DOCX to attach its text. Extracted text must fit in 4 MiB. Scanned PDFs need a text layer. On Linux, PDF extraction uses `pdftotext` from poppler-utils and DOCX extraction uses Python 3.

In terminals with kitty or iTerm2 graphics, press Ctrl-V to preview a picture above the editor. Quip shows up to four of the latest pictures, depending on space. Every attachment whose label remains in the draft goes with the message. Delete a label to leave that file out.

While a message waits in the queue, small thumbnails show its last four pictures. They appear at the usual preview size in the timeline once sent. Over `quip connect`, both ends need an update for queue thumbnails to appear.

You can also view pictures in sent messages and ask Quip to show a chart or an image it made. Click a picture in fullscreen, or press Alt-I in either layout to enlarge the newest one on screen. Use the arrow keys to browse and Esc to return to your draft. The same controls work over `quip connect`.

`quip resume` shows chats from all projects immediately. Tab switches to the current folder. Inside a chat, `/resume` starts in the current folder.

Use `/rename` to edit the current chat's name or type `/rename NAME`. Use `/move` to set its working directory to the folder where you launched Quip. You can also give a destination, such as `/move ~/work/my project`. The folder must already exist. Your history and saved environment stay with the chat. Your files stay where they are.

Use `/tree`, `/fork`, and `/clone` to manage history. `/delete` deletes the current chat after a confirmation that defaults to No: only `y` deletes. In the resume picker, Ctrl-D asks the same question for the selected chat. Deleting archives the chat with its delegated agent chats and cancels any paused work; it refuses while the chat is still working. The transcript stays in the journal. List deleted chats with `quip session list --archived` and restore one with `quip session unarchive ID`. An ephemeral chat exists only in memory, so deleting it discards it and it cannot be restored.

While Quip works, press **Enter** or **Tab** to send a message. The agent gets your message after the current response and its tool calls finish. Quip also checks for new messages after automatic compaction and while preparing the next request, including after a wait for a busy model. **Esc** interrupts generation to send pending messages now. Use **Alt+Enter** to explicitly hold a follow-up for the end of the turn.

When the parent receives your message, it must reply in visible text before using a tool. This applies to a new prompt and to messages delivered during a task. It can reply and call a tool in the same response. If the model skips the reply, Quip discards the proposed calls and asks again within your retry limit. If it still skips the reply, the turn stops with an explanation.

On longer tasks, the default prompt asks the parent to give you a brief update every few tool calls. It should tell you what it found or changed and why the next step matters. During an investigation, it should explain which question it’s trying to answer. After four tool calls without an update, Quip reminds the parent on its next request. The reminder leaves the work running.

You can keep talking during a tool call. Quip can move a shell command into a free background slot. When a tool stays in the foreground, the model can answer in text while the tool runs. Actions wait for the real result. If the tool finishes before the reply, the model answers with the result available. Private entry and user shell commands keep their own controls.

With the editor empty, press **Shift+Left** to edit a queued message. If several are waiting, select one with **↑** or **↓** and press **Enter** to edit it. **Esc** leaves the queue untouched. **Alt+Up** brings back all of them. Use `/pause` to pause even with steering pending.

For a reminder or a recurring check, ask a saved chat to schedule one. For example, “Check the build every 14 minutes and report changes.” You can keep chatting or close the terminal. Quip saves the schedule and releases the model between checks. The daemon must be running to deliver a wake. If it misses several intervals, it delivers one catch-up check.

For a short watch, ask a saved chat to “Monitor request counts once a minute for 30 minutes. Show successes and failures for each account.” Quip runs the first check immediately. The chat shows how long ago the latest reading arrived and when the next check is due. You can keep chatting throughout.

Each nonblank output line is one monitor event. Consecutive events from the same job share one row showing the latest reading, UTC receipt time, job ID and event count. Click **[+]** to see the readings in order with individual timestamps. If long lines end in **…**, widen the terminal to see more. A chat step or another monitor starts a new group. Quip normally replies when a reading changes or a problem appears, then summarizes the watch at the end. You can also ask for a comment on every reading. A busy chat can respond to several readings together. Use `/ps` to find the monitor and `/stop JOB` to end just that watch.

Monitors last up to 30 minutes or 120 events. Closing the terminal leaves them running. A daemon restart interrupts them. For checks that need to survive a restart or run for longer, ask for a wake timer. Between turns, `quip status` shows which chats are monitoring, which have a wake scheduled, and which have a wake due.

Open `/timers` to see the next wake and cancel a schedule, or use `/timers cancel NAME`. A check that has already started continues. For a short wait that should end when a message or job result arrives, agents can still use `agent_wait`. **Esc** or `/pause` cancels that wait. **Ctrl+D** leaves it running.

Each named check starts a separate turn when the chat is available. The agent gets the timer ID, name and saved instructions. A check can run while the chat waits for a child, an answer or a one-time delay. The original wait keeps its deadline. If a recurring check misses several intervals, Quip runs it once and keeps the original schedule. When you copy a chat to another machine, its schedules stay on the source machine. You can set new timers after resuming the copy.

For a Gent dashboard, ask the publishing chat to schedule refreshes with `gent_wake_schedule`. Publishing alone sets no schedule. For other reminders and recurring checks, Quip prefers its own timers. Gent jobs stay separate from `/timers`. To move one, ask the chat that created it to verify and remove the Gent job before setting the Quip timer. A reminder already queued in Gent may still arrive.

An older chat may show **[Quip update]** in the timeline on its next step. If the chat previously scheduled a recurring Gent reminder, you may also see a one-time suggestion to keep dashboard refreshes in Gent and move other reminders to Quip on request. Quip uses saved tool results for the suggestion, so it can’t confirm that the reminder is still active. These notices go to the model as system guidance. They don’t wake the chat, grant permissions or change schedules.

Quip’s `bash` tool uses the chat’s saved `$SHELL`, defaulting to `/bin/sh`. In zsh, an unmatched glob can stop a command. Quote patterns, as in `rg --files -g '*.yml' .github`. Keep commands in the foreground inside that shell and reserve the tool’s `background=true` for long jobs that can run independently. When the shell exits Quip stops remaining members of its process group and briefly drains buffered output. Give the program inside a terminal recording its own deadline. A descendant that starts a separate session can survive.

Quip asks the agent to run scoped searches in the foreground with `rg` for text or `rg --files` for file names. It recommends setting the shell tool’s `timeout` to 10 seconds and narrowing or changing a slow or empty search. If a new message moves a search to the background, its timeout still applies.

On Apple Silicon and x86_64 Linux, `quip setup` checks for ripgrep and jq. When a command is missing, Quip downloads the official release from GitHub, checks the pinned size and SHA-256 digest, and puts a private copy under the profile’s state directory. When a Git check activates a new build, the new daemon checks for missing ripgrep after the launcher switches. The download runs in the background on the machine that runs the chat, including over `quip connect`. If activation resumes separately or a download fails, the next Git check can retry missing tools once Quip is current. Downloads are optional. If a tool is unavailable, setup and updates can still finish.

Chat shells and monitors search your saved PATH first, then the verified tool directories. Quip leaves shell profiles and saved chat environments alone. An empty or unset PATH stays unchanged. The terminal you use outside Quip needs its own installation of these commands.

Before each model request with room for a reminder and access to `background_jobs`, Quip shows the agent its oldest running jobs, their ages, whether they are shells or monitors, and which have no timeout. The agent can inspect the full list and review obsolete jobs before finishing. Job age alone never stops a command or a requested watch.

Watch a background build in the chat. The line below each **Background**
entry shows the latest output, such as the package Cargo is compiling.
Click a job heading to expand up to 12 recent lines. Ctrl+O toggles
detail across the chat. These live previews stay out of the model prompt.
If the daemon restarts, Quip withholds previews for reattached commands
because their original filter is no longer available.

Every 30 minutes, Quip reminds the agent about each shell job that is
still running. An idle chat wakes for the reminder. A busy chat gets
it through its usual queue, with at most one unread reminder per job.
A reminder reports an observation at that time. A later exit takes
precedence. Quip never stops a job just because it has run a long time.
In `/settings`, go to **Agent permissions and coordination** and set
**Background job reminders** in minutes. Enter **0** to turn reminders
off. Exit notifications still arrive. The interval applies to running
jobs within a minute. Monitors keep their own schedules.

The **Working** line shows elapsed time and the number of background terminals. Use `/ps` to list this chat's jobs. You can also ask Quip what’s running. In a saved chat with shell access, it can check the job IDs shown in the footer, a short description and elapsed time. Each agent sees only its own jobs. Agent capacity and wake timers are separate. To leave them running, type `/close` or press Ctrl-D with an empty message box. Return with `quip resume`. To stop just one job, use `/stop <job-id>`. **`/stop` by itself stops every background job in this chat.**

Click **[+]** in fullscreen to see a change and **[-]** to collapse it. From the keyboard, press **Alt+O**, move with the arrow keys, and press **Enter** to toggle a row. **Esc** returns to the editor.

Sent messages and replies render Markdown. Add a language such as `rust`, `python` or `json` after the opening code fence for syntax highlighting. The system theme uses violet for headings, bold text and code keywords. Links, inline code and function names use magenta. Tables follow the Markdown column alignment and wrap long cells to fit the terminal.

In fullscreen, drag across the table or code block to copy its Markdown, including the pipes, alignment markers and fences. Use `/copy` in either layout to copy the last reply with its original indentation and line breaks. Your terminal’s own selection copies what it sees on screen.

Select draft text with **Shift** and **Left**, **Right**, **Home** or **End**, or drag in fullscreen. The footer shows the Cut shortcut during a drag when there’s room. Cut with **Ctrl+X** or, if your terminal forwards it, **Cmd+X**. Undo with **Ctrl+Minus** (**Alt+Z** on WSL).

Quip removes the selection only after the desktop clipboard accepts it. A terminal clipboard alone (OSC 52) can’t confirm a cut. If you press **Enter** while waiting, press it again after the cut succeeds. If the text stays selected, retry the cut or move the cursor to keep the text before sending.

With nothing selected, **Ctrl+X** or `/copy` copies the last assistant reply. With automatic copying off, **Ctrl+X** also copies a transcript selection. In the fullscreen chat, Ctrl-Shift-F searches the transcript and Ctrl-Up or Ctrl-Down jumps between prompts. To pause the work and close, press Ctrl-C twice within half a second.

### Give a local command a secret

Run `quip private CHAT` with the exact name or full ID of a saved top-level chat, for example `quip private "My project"`. The chat must be idle with full permissions, an empty queue and no active goal. Use the installed Quip client and daemon on the same machine, in a local fullscreen terminal with focus reporting and enhanced keyboard support (CSI-u). Private entry is unavailable over SSH or `quip connect`.

1. Wait for **F10 enable secret review**, press **F10** and wait for the review shortcut to appear.
2. Type `/secret` and press **Enter**. Wait for the red, masked **Secret** field before typing or pasting a single line. Press **Enter** to put a label like `{{SECRET_ID=...}}` in the draft.
3. Explain which program should read the value on standard input. Press **Enter** to review the chat and labels, then **a** to approve the whole turn or **Esc** to cancel.

You can also enter a value inline as `` secret`sample` ``. Use three backticks on each side for multiple lines. Line breaks inside them count. Always check for the mask before typing a value. Keep secrets out of ordinary chat text and command arguments.

The chat stays saved. The model and history receive labels. Quip holds the values in memory for this connection, and each later turn needs fresh approval. **An approved program can save or send a value.** Unsubmitted values expire after two minutes. Press **F7** in the editor or disconnect to forget all values. See [private input](https://github.com/sam0x17/quip/blob/main/docs/development.md#private-input-for-local-commands) for limits, generated secrets and sharing with a child agent.

### Give a chat a key through Gent

In a saved chat registered with Gent, tell Quip what the key is for. **Keep the value out of the chat.** If your Gent installation supports private entry, Quip shows the request, the host and any receiving chat. Check the destination before authorizing a transfer with **F6** and confirming with **Enter**.

When Quip can confirm that this local terminal has focus, press **F10** to open Gent. Wait for Gent’s masked prompt, then press **Enter** to submit or **Esc** to cancel. When Quip invites you to resume typing, press **Esc**. If the terminal stops reporting its cursor position, **Esc** retries the check and **Ctrl+D** detaches and discards your draft.

With `quip connect`, or if Quip only offers manual entry, run the displayed `gent secret enter REQUEST_ID` in another terminal on the named host. Press **F8** in Quip to check the result. Requests expire after five minutes. Quip never reopens the helper automatically.

Gent saves the value in a private file on the receiving host. The chat receives a file path on installation. **Programs running as the same OS user, including full-access tools, can read that file.** A delivery receipt alone doesn’t establish that the application accepted the key.

### Goals and agents

Start a goal in a chat with `/goal` followed by an objective. Quip continues across turns. To add acceptance criteria, use Shift+Enter or Ctrl+J to insert a newline and start each criterion with `- `.

```text
/goal Fix the failing parser tests
- The parser accepts quoted values
- The full test suite passes
```

You can enter goal commands while Quip is thinking. In an ordinary chat,
Quip saves a new objective with the daemon and can start it after the
current reply or tool group finishes. It keeps the results of running
tools. If the goal is waiting, use `/goal clear` or `/goal cancel` to
withdraw it without stopping the chat. These commands also remove unsent
objectives in the current branch when there is no active goal.

During a goal, `/goal pause` and `/goal clear` let the next tool call or final response finish. Clear cancels the selected goal and keeps the chat. A queued goal can then start. To interrupt immediately, press **Ctrl+C**. This pauses the running goal and keeps your draft and queued messages. A text selection still takes priority for copying. When a response hits its output limit, Quip automatically tries smaller steps and includes queued steering. If the model still runs out of room after two retries, or an older version already stopped here, use `/goal resume`.

You can keep chatting while a goal is paused or blocked. Pending steering goes to the next turn that can take it in this chat. When you resume the goal, it sees the conversation since it stopped.

If Quip lost a tool result, send a message with **Enter** or use `/goal resume`. Quip tells the model to check what happened before trying the action again. It skips any remaining calls in the interrupted group. If a recorded process may still be running, Quip keeps your draft so you can try again after it stops.

Use `/goal` on its own to check progress. Use `/goal pause`, `/goal resume` or `/goal clear` (also `/goal cancel`) to control the goal, and `/goal queue <objective>` to line up another one. A new objective entered with `/goal` while a goal runs also joins the queue. Expand a **Goal report** row to inspect the model's checks and limitations. Use `/goal help` for all controls. By default the daemon resumes eligible goals after a restart. You can change **Resume goals after restart** in `/settings`.

Use `/agents` to see delegated tasks or send a reply. Quip draws names at random from a pool of 45 philosophers, scientists and computing pioneers. Each chat and its descendants share one pool, even after reopening. Once every name has been used, Quip reshuffles and adds a number, as in `Turing 2`. Coding agents use separate Git worktrees by default.

A **research** agent can inspect files with the available search and read tools. It cannot run shell commands, even for read-only checks such as `git status`. For command work, use a **worktree** for an isolated checkout or **shared** for the current directory. The parent's permissions and tool selection still apply. A question stays in the pending area until answered. You can let the parent answer or use `/agents reply` yourself.

Ask the parent “What is Turing working on?” It can check a direct child’s state, search its messages and see recent tool activity without sending a question or waking it. The parent can also look back after the assignment ends. Tool activity shows names and outcomes. Arguments, raw tool output, private reasoning and mail stay out of the history view.

The first page of `/agents` can also show how many more agents can work in parallel and how many you can add in total. For example, **2 can run now · 7 total including queued** means five may have to wait. These estimates use the default window for new agents and refresh when you open the list.

Finished agents move to **Agent history** and disappear from the working count. Ask the parent to stop an agent or use `/agents kill NAME` to close its assignment and unfinished descendants. Their history stays available. For a temporary stop, ask to pause or use `/agents pause NAME`. Once stopped, paused agents count only while answering a question. Resuming work needs a free slot.

`quip resume` lists top-level chats only. Inside a chat, use `/agents` or press **Right** on a folded group in `/resume` to see its agents. Use `/agents ask NAME QUESTION` for one reply or `/agents follow-up NAME OBJECTIVE` to give the agent a new task.

The activity line names up to three working agents. With four or more it shows a count. It also shows what they're doing, elapsed time, model, effort and context size when known. When an agent waits for a model, **wait** measures the current wait and **total** measures the whole run. For multiple agents, **oldest** gives the age of the longest-running one. A label like `2x 6.3 Astra High 256K` means two agents share the same model, effort and context size. A third agent using 64K appears separately. `Default` means the child has no explicit effort selected.

Press **Down** with an empty draft or click **[+]** in fullscreen to see each agent’s name, activity and elapsed time grouped by model, effort and context size. Choose an agent with the arrow keys and press **Enter** to open its timeline. Use `/agents parent` to return. Each chat keeps its own draft.

**Esc** closes a newly opened agent list. Move with **↑** or **↓** to select a child. When the row says **esc cancel**, press **Esc** to cancel that agent and its descendants, or **Left** to close the list. You can also use `/agents cancel NAME` or `/agents kill NAME`, including for a paused agent.

When **Esc** interrupts a chat, it also cancels its active agents. This works while the parent waits for them. Press **Ctrl+C** twice to stop the work and close, or **Ctrl+D** with an empty draft to leave it running. Scheduled reminders survive either choice. If the daemon stops responding, Quip waits up to five seconds for confirmation. Press **Ctrl+C** once more to detach immediately. If the stop or delivery is unconfirmed, check the chat and queue when you reconnect.

You can talk to the parent while its child edits the shared checkout or runs a background command there. Quip tells the parent which children hold the advisory write lock. The parent keeps its usual tools and decides whether to coordinate edits, work in a separate worktree or write in the same checkout. Simultaneous edits can conflict.

**Sending** means the terminal is waiting for confirmation. If another chat’s agent holds the directory or all run slots are busy, a queued message stays with the daemon. You can edit it with the shortcut under the queue or disconnect. Quip delivers saved messages in order.

To request an independent review, try “Ask Fable Max for a cold read of the plan.” The model must be available in `/model`. Agents are instructed to use a different model family only when you explicitly ask. With full access Quip skips the extra confirmation. With restricted access, use `/agents allow CODE` or `/agents deny CODE` in the parent chat when prompted. A decision applies to one request. If the selected model is unavailable, Quip won’t silently replace it.

Agents have full access by default. `/permissions` switches all chats between the `full`, `no-shell` and `read-only` presets, as `quip settings permissions` does from a shell. **Agent permissions and coordination** in `/settings` sets file, shell, browser and subagent access individually. Changes take effect at the next tool call and model request. A tool already running can finish.

The same panel sets the workspace, nesting depth (default 2) and active child limits. By default, a root chat can start two children per inference slot, with a minimum of 4 and a maximum of 32. Each child can start up to 4 children of its own within the depth limit. [Agent permissions](https://github.com/sam0x17/quip/blob/main/docs/development.md#agent-permissions)

**Encourage use of side agents** is on by default in **Agent permissions and coordination** in `/settings`. To change just this chat, choose a model in `/model`, move down to **Encourage use of side agents** and use **Left** or **Right** to select **Use default**, **On** or **Off**. Press **Enter** to save. The choice stays with the chat when you switch models.

When the main chat can start side agents, Quip adds a capacity estimate beside the request time. It shows how many more agents could generate alongside the chat, how many could generate while it waits, and how many more it could start in total. The total includes agents that would take turns using the same worker. For example, if one more agent can generate alongside you and seven more can start in total, the other six may have to wait for model time.

Quip asks the main chat to handle focused tasks directly and use spare parallel capacity for independent work. Children get no automatic capacity hint. They can check capacity and delegate a substantial independent task when needed. A child can report its result and finish without an extra turn to acknowledge delivery. If its own agents are still working, it waits for them. You can keep chatting with the parent.

On a shared local model, the number of agents that can generate together depends on their context sizes. Each request reserves its full window until it finishes. Ask Quip to check capacity before starting parallel work. For example, a parent using the largest window can wait for several smaller review agents to run together. Give writers separate worktrees for parallel edits.

A single model can split its layers across two GPUs. In that layout, the parent and its agents share one pool of memory. Five request slots can still mean just one request at a time if it reserves the entire pool. Use `quip status` to see how much each active request reserves. Choose a smaller context in `/model` if you want more requests to run together.

### Models and context

In a Git checkout, the directory line shows the branch and the first eight digits of the current commit, for example `~/workspace/app (main • 7c05d140)`. It follows new commits and branch switches. A new repository shows the branch until its first commit. A detached checkout shows `detached` and the commit. With `quip connect`, these details come from the host running the chat. On a narrow screen the commit disappears first, then the branch.

The ten-column bar and percentage show how much of the context window the latest prompt and reply used. `(auto-compact)` means Quip will compact the chat as it fills. You can pin the window to `512K` and still use automatic compaction. The window size appears next to the model. Quip makes room for the speed, bar and window size before adding the compaction label.

After a successful compaction, the footer shows `Compacted · awaiting count` until the next reply reports prompt usage. If a reconnect loads only part of the history and that page has no measurement or checkpoint, the footer shows `Awaiting context count`. The chat’s cumulative counters stay visible.

The token counters add up across the chat. `↑` counts uncached input, `↓` output, `R` tokens read from the prompt cache and `W` tokens written to it. For example, `R162M` means about 162 million cached tokens reused. The same prompt can count on every request. `CH` shows the percentage of the latest prompt served from cache. Open `/statistics` or `/session` for details.

Thinking entries that fit in one or two lines stay open. Quip checks how the text wraps at your current terminal width. Longer entries show `[+] Thinking...` when collapsed. Press **Ctrl-T** to show all of them, or click a saved entry in fullscreen to open it.

Completed steps show how long they took and when they finished. For example, `Thinking... (4m 32s, finished 3 hours ago)` uses the end of the thinking step. For older replies Quip uses the time it saved the reply. After a week, Quip shows the local date instead. Older messages without a recorded duration keep their original labels.

The large Q and the Q beside the editor use the same Braille dots in every terminal. Dot spacing depends on your terminal and font. The compact two-row header uses blocks. Apple Terminal and iTerm2 use a continuous context bar. Ghostty keeps its rounded bar. With `quip connect`, the local terminal determines the bar style.

**Generation speed** appears in the footer as `tok/s` when Quip has measured a streamed reply. It averages replies for the current model, reasoning level, context window, backend and hardware. A change starts a fresh average. On reconnect, Quip can show the average from matching replies in the newest page of chat history. It makes room for speed before expanding the model name or adding the unload timer. Narrow terminals may still hide the speed. With `quip connect`, the remote daemon times the stream, so a slow terminal or SSH link won’t slow the reading.

Once a working child has a measured reply, the footer switches to **tok/s combined** for the current chat and its active direct children. It uses up to 32 recent timed replies per active run, starting when the first active child joined. Two workers each decoding 100 tokens in the same second give 200 tok/s combined. If they take turns over two seconds, you see 100 tok/s combined. Prompt processing and gaps between replies are excluded. When the children finish, the footer returns to the chat’s own average. The totals and `/statistics` always cover the current chat alone.

Use `/statistics` to compare configurations across the chat, including earlier branches and messages before compaction. Check the number of timed replies alongside the minimum, average and maximum. Compare the same model, level and window on each machine. Quip shows the backend and, when verified, the hardware assigned to the reply. A worker split across two cards shows `2× RTX 4090`. Two workers using one card each both show `RTX 4090`. On a Mac you might see `Apple M4 Max`. The label omits machine names and device IDs. Older replies and unverified hardware have no hardware label. Other active chats and prompt lengths can also affect speed.

Quip divides the generated tokens after the first token by the time from first output to completion, summed over timed replies. Time to first output is separate. The estimate uses the provider’s token counts and includes streamed reasoning and tool calls. Providers can buffer output. Earlier messages, interrupted replies and single bursts can contribute to token totals without a speed reading.

Open `/model`, `/effort` or `/permissions` during a response. Model and effort changes apply to the next model request. Saved permissions apply at the next permission check. An operation already in progress keeps its current settings.

In `/model`, type to search or use **↑** and **↓** to browse. The checkmark marks the active model. Press **Enter** to pick a model. Its name stays above the list of reasoning levels. Choose a level with **↑** or **↓** and press **Enter** to apply both choices. **Esc** goes back to the model list. Press **Esc** again to cancel.

To change only the active model’s reasoning level, open `/effort` or set it directly with `/effort high`. To adjust the context window, press **End** from the level list to reach **Context**, then use **←** or **→**. Where **GPU Allocation** is available, **Tab** switches to it from either step without applying your choices.

On a managed model, the picker shows **Chat window** and **Agent window** together when space allows. A child normally uses the parent’s model with its own context size. The size beside its name is its window limit. A request for `full` can give the child a larger window than the parent, so they may need to take turns. Use `/agents` to check how many more agents can run.

Press **Enter** to save a window change. Quip shows the old and new sizes in the chat. A response already streaming or a tool already running can finish. The next model request uses the new window, even after a tool call in the same turn. Quip also resizes requests still waiting for a slot. A smaller window may trigger compaction.

For local Qwen, open **Context policy** in `/settings` to adjust how much of each response can go to thinking. You can keep `/effort xhigh`. By default Quip asks its managed engines to spend at most 75% of the output limit on thinking. With a 32,768-token limit that leaves 8,192 tokens for an answer or tool call. Set the percentage to 0 to remove the thinking cap.

On managed llama.cpp, the **loop guard** also asks Qwen to finish thinking when it keeps repeating itself. It watches two successive windows of reasoning, each 8,192 bytes by default. If it steps in too soon, increase the window or turn the guard off. Save changes to apply them on the next model request.

Automatic sizing follows the ordinary limit for the model, backend and host. Hardware probing is optional. Setup and updates skip it by default. To choose a larger window for one chat, open `/model` and select **Context**. A small probe result sets the automatic recommendation. You can still choose a larger size that fits the running engine’s memory estimate and settings. A successful `quip probe` or `/probe` can confirm more room. On Mac, if an explicit sizing run hits the memory reserve, Quip tests intermediate sizes and reports any range it did not finish checking. Repeating a slow search can take up to 45 minutes, including time to verify the previous result. `quip doctor` explains the limit and `quip status` shows it with any running probe.

On Linux x86-64 with two qualified RTX 4090s running managed Qwen4 Q3_K_M, `quip probe --overlap` checks whether two 32K requests decode together. It waits for running turns to finish, temporarily stops the serving engine and reports the results of two rounds. It leaves your context and concurrency settings unchanged.

Run `quip status` in a terminal to watch GPU usage, chats and model downloads. When requests queue, the dashboard shows what the first one needs. A chat can wait for shared context even when a slot is free. The chat shows its own reason when available. Scroll down for paused installs and the commands to resume them. Press **q** to close the dashboard. Use `quip status --json` for one snapshot.

If a managed model is stuck, check `quip engine status` on the machine running the chat. Type `/engine restart` in chat to open a confirmation. **Cancel** is selected by default. **Restart engine** interrupts active and queued inference for **every chat using that engine**. With `quip connect`, this affects the remote machine.

If the result is unclear, check `quip engine status` again before retrying. If Quip cannot confirm that a worker exited, check the GPU driver. If the driver is stuck, save work and reboot the GPU host. On Linux, Quip tries to restore the engine once after that reboot. An explicit `quip engine stop` stays in effect.

If `quip engine status` still shows the engine stopped after the driver recovers, run `quip engine start` on the host. Reopen `/context` to see any larger windows the running engine supports. Once the engine is running, use `/run-resume` in each interrupted chat. Leave saved messages in the queue to avoid sending them twice.

The Q beside the editor turns while the chat or one of its agents is active. The footer shows when a managed model is loading. When the model is idle and there’s room, the footer counts down to the next unload check. A request from another chat can reset the countdown. On macOS, **Idle timeout reached** means the engine's timer has elapsed and Quip has no confirmation that the weights have left memory. Change the idle period under **Unload after idle** in `/settings`.

**For a 1M local chat**, check **Context** in `/model`. If the running engine already offers 1M, press **End** then **Enter**. Otherwise, run `quip probe --full-context` on the host running the model. Allow time for a real recall test. Quip leaves the ordinary limit in place. After a successful check, select 1M in the same menu. The 1,048,576-token window includes room for the reply. Other requests may queue while Quip loads and uses this window. To return the chat to automatic sizing, press **Home** then **Enter** on the same row.

At launch, `--model PATTERN`, `--provider NAME` and `--thinking LEVEL` choose the chat's model and level before the first turn, in a new chat, `resume`, `continue` or `--print`. An unknown model prints an error and exits before the chat opens. `--list-models [SEARCH]` prints a table of the available models, from the saved settings when no daemon is running. [Launch flags](https://github.com/sam0x17/quip/blob/main/docs/development.md#terminal-controls)

With `[providers.claude] enabled`, `/model`, `--model` and `--list-models` also offer the Claude models a chat in the current directory would list, as `claude/<id>`, by label, or through Claude Code's aliases with `--provider claude`. With `[providers.codex] enabled`, they offer the Codex models it would list, as `codex/<slug>` or by slug. Configured Claude and Codex logins also add their models to `/model`, listed by default but never selected: a chat stays on its model until you pick another, and `enabled = "off"` hides a provider. `/login` shows each provider's state and credential source and rechecks it. `quip provider list`, `quip provider show claude|codex` and `quip provider check [claude|codex]` report where a provider's endpoint, credential and models come from, by label only, and check the endpoint with one free models request. They exit 3 when the provider is unusable or off, 7 for a missing directory or chat, 8 for an unreachable endpoint and 9 for a rejected credential. A print-mode turn that an unusable provider blocks exits 3 with a typed `provider_unavailable` error. [Claude models](https://github.com/sam0x17/quip/blob/main/docs/development.md#claude-models-in-chats), [Codex models](https://github.com/sam0x17/quip/blob/main/docs/development.md#codex-models-in-chats) and [provider commands](https://github.com/sam0x17/quip/blob/main/docs/development.md#provider-commands)

Quip compacts context automatically as a chat fills up. Use `/compact` to summarize older messages when the chat is idle or the turn is paused, blocked or interrupted. You can tell it what to preserve, for example `/compact keep the failing tests and the attempted fixes`. The original messages and tool results stay in the transcript. Automatic compaction keeps unanswered messages together, including steering and attached images. Summaries contain only text.

After a turn stops, `/compact` leaves it stopped and keeps queued messages in order. Use `/run-resume` to continue the turn. If only a paused or blocked goal remains, use `/goal resume`. If a tool may already have changed something, resolve its outcome first.

When a summary comes back empty or requests a tool, Quip gives the model up to two chances to correct that segment. A request to read the current chat’s `MEMORY.md` can receive a short, read-only preview when permissions and space allow. Quip never executes commands from a summary.

In `/settings` → **Context policy**, **Reconstruction target** sets a hard limit on the estimated tokens in the summary and retained history together. Auto uses one eighth of the chat window (32,768 tokens at 256K). Quip caps a custom target at one quarter. The system prompt, tool definitions and next reply count separately. Changes apply to all chats on the host at their next turn. Clear the field to restore Auto.

Quip uses spare room for quotes and observations. If a shorter summary could make the handoff fit, Quip retries up to three times, asking for less each time. If required messages and notices still won’t fit, Quip leaves the previous checkpoint and chat history intact. Raise **Reconstruction target** or choose a larger window in `/model` and try again.

If you press **Enter** to send a message while `/compact` is finishing, check the editor. If it says **Draft not sent**, press **Enter** again when the chat is ready. Quip keeps the draft until you send or change it.

Quip asks the summarizer to list each unfinished request under **Pending work**. A follow-up adds work unless you cancel or replace an earlier request. Quip can carry a listed task across later summaries that omit it, subject to the available space. If the full list is too long, Quip reserves room for task keys first. When a long recap crowds out those keys, Quip can ask for a shorter summary of the same messages. It gives the active task first claim on the remaining space for details, including the last verified result and the next unfinished step. If an open task description exceeds 1,024 bytes or would crowd out other tasks, a reminder to check `read_history` can take its place. The summarizer should close a task only after checking the result or when you explicitly cancel or replace it. To remove a task during compaction, Quip checks that your cancellation matches a standalone message. This keeps a line in a pasted transcript from cancelling earlier work. If you mix a cancellation with other instructions, the task may stay on the list. Quip keeps reported outcomes for review when space permits. A summary can miss a task or get its status wrong.

Quip asks the summarizer to keep established project decisions under **Project facts**, including what each integration handles and where to verify it. When space permits, Quip carries these short entries forward if a later summary skips them. A correction replaces the entry for that use, and a retirement removes it. The summary can still be wrong. When quoting earlier messages, Quip preserves their order and favors the first short message even if the chat starts with a large paste.

If a report sounds wrong, try “Find the original monitor reading and show me which command produced that result.” The agent can use `read_history` to search the current branch back to its first saved message, across any number of compactions. It can look up individual readings even when the terminal groups them, match calls with results, page through saved text output and reopen attached images. Looking up a command never runs it again. Hidden reasoning, deleted content and other chats stay outside this search.

You can ask the chat to remember a standing rule, such as “Always include the test command in reports.” The handoff keeps **Standing user instructions** separate from project facts. Give corrections or ask the chat to drop a rule in ordinary language. Quip checks for exact wording at the start of your message. Put new or corrected rules before unrelated tasks. To withdraw a rule, send the withdrawal on its own. This helps Quip distinguish instructions from pasted examples. A rule stays in this chat and grants no extra permissions. The original messages remain in its history.

Quip also tries to keep recent exchanges intact. At 512K and above, the default budget for recent messages is 32,768 tokens, including up to three tool calls with their results. Smaller windows keep less. Change **Context policy** in `/settings` to adjust the budgets. Quip can summarize more of the exchange to recover from a memory error.

Existing saved chats get a one-time **Quip update** on their next ordinary step. It explains the new handoff and scheduling guidance. Opening a chat does not start a turn or change its timers.

Quip adds the current date, local time and numeric time zone offset to each chat and summary request. It uses the clock on the machine running the chat, including when you use `quip connect`. On macOS, Quip uses your explicit 12-hour or 24-hour preference when set, then the regional format. On Linux, it uses the daemon’s time locale. If the clock format is unavailable it uses 24-hour time. It keeps the original messages intact. When space permits, a checkpoint records its observation time. With full permissions and the read and shell tools enabled, it can also include recent tool results from this chat and a local Git snapshot. Quip checks the working directory or a project beneath it identified by recent successful work. It skips home itself. The snapshot includes short status, up to three dated commits and divergence from the locally cached upstream when available. It does not fetch. It omits submodule changes and can differ from your usual Git status because it skips custom filters and global configuration. Checkout changes alone cannot identify who made them.

In `/settings`, use **Tab** to reach **Prompt & skills**. Inspect the system prompt and the skills advertised to the model. Quip labels the latest request on this branch or a reconstruction from saved state. Token counts depend on the available tokenizer. If the chat has no prompt yet, send a message and refresh.

### Observer

Open `/observer` in a saved parent chat to turn on a second reader. Use
the arrows or click the slider to choose its share of the context window
(1–50%, initially 10%). Press Enter to save. The setting starts off and
applies only to this chat. Child agents have no observer.

Ask `/observer Which requests are still open?` to get a second opinion.
Use plain text. If you attach a file, paste more than fits inline, or
connect to a daemon without observer support, Quip keeps the draft.
The observer uses the current model in a separate request. Its percentage
limits the size of that request, including room for the answer. Your main
chat keeps its whole window. Reviews take extra inference time.

The observer sees a short version of the conversation with tool names,
counts and recent outcomes. It also sees progress from the parent’s saved
Thinking entries, even when you collapse them. This helps it recognize
useful research between replies. It checks tool outcomes to tell whether
an edit succeeded. It can ask for more parent context and search this
chat’s memory when file access permits. It cannot run a command, expand
tool output or start another agent. Provider-sealed entries stay private.

Observer checks progress after three groups of tools finish and reviews
the proposed final answer. If the parent repeats itself or misses a
task, the observer can leave a visible note or ask the parent to
revisit its answer.
Quip waits for the current group of tools to finish and resumes the same
turn with the note. Running tools keep their results. Each progress
review can raise a new concern, even on long tasks. Quip skips consecutive
duplicate notes. Advice or an intervention at the final review can
reopen the answer once.

After advice or an intervention, the parent must also reply in visible
text before using another tool. An intervention asks it to pause and
change course. After the next tool result, Quip reminds it once to
address any remaining concern. If the parent
missed a question, it should answer you before calling more tools and
explain what it still needs to check.
Automatic compaction keeps the latest unread advice for the parent.
The observer cannot grant permission or override your instructions.

Replies and interventions appear under **Observer** in the timeline.
Accepted edits appear on the compaction card or in a short memory note.
Reviews that leave everything unchanged stay quiet.

The observer gets a final pass on summaries and changes to `MEMORY.md`.
If a step edits memory and starts a wait, the observer can review the
edit without restarting the parent.
It can flag a missing request using your original words. With memory
editing enabled, it can remove a duplicate, shorten repeated wording or
drop a fact that a later note in the same section explicitly replaces.
Use a heading like `## Pending work` or `## Rules` to protect a section
and its subsections from automatic edits. Issue numbers such as `#123`
and headings inside examples or list items leave that protection in place.
It can suggest larger rewrites in the timeline. Quip checks each change
against the saved and working copies and keeps newer edits. If a review
fails or the selected model cannot limit its reply, Quip keeps the
original summary or memory edit.

### Chat memory

Ask Quip to remember a project decision, why it was made, or where to verify it. For example, “Remember which service handles historical reads and when to use the local node.” Ask it to correct or forget a note when circumstances change.

Each saved chat has its own `MEMORY.md` under `memory/<chat-id>/` in the daemon's state directory. Branches in a chat share the notes. A new chat in the same directory starts independently. A parent can give a child a one-time copy with `inherit_memory: true` on `agent_spawn` or `--inherit-memory` on the CLI. Later edits stay separate. Anonymous chats (`/anon`) have no saved memory.

Each chat can save up to 1 MiB of UTF-8 Markdown. When permissions and context space allow, Quip supplies the model with the temporary path and a preview of up to 4 KiB of notes. For long files, Quip keeps the opening and can show matching lines from deeper in the file. It searches locally using the current request, recent assistant text and the latest compaction summary. A new request gets priority. For pending work, Quip searches first for the task marked active, then falls back to the oldest unblocked task. A blocked task can still guide the search when all tasks are blocked. The line numbers help the model check the current file before editing. If the preview would crowd out a request, Quip tries to keep the path and guidance without the preview.

Quip asks agents with write access to put standing preferences and stable environment facts first, ahead of any index. They should search the relevant topic before relying on an old decision, check recent corrections and update the existing entry in place. Routine progress belongs in chat history. These instructions apply as the agent works. Quip does not automatically reorganize existing files.

The agent can search and edit the rest on demand with ordinary file tools. An oversized edit leaves the last saved copy intact. Shorten the temporary file during the same turn to save the change.

A saved chat keeps the same private working path across turns while the daemon is running. Quip refreshes it from the saved notes at the start of each turn. A restart, a missing directory or a rejected edit can give the chat a new path. Use the path Quip supplies in the current context. A path change alone does not mean the notes were lost.

During a turn the daemon listens for filesystem notifications on Linux and macOS, including when an editor replaces the file. It validates changes and saves them atomically outside the checkout. It also checks at tool completion and turn end, even if a watch is unavailable. Edits made to the working copy while the chat is idle are discarded on the next turn. If another writer changed the saved copy, Quip refuses to overwrite it. Keep secrets out of memory. As with other tool use, explicit reads and edits can remain in saved history even after a note is removed.

Older chats offer an optional memory review. Press **F9** or click the offer to see the exact assignment. **Later** dismisses the preview. **Skip** declines the migration for this chat. Opening the chat starts no review.

**Run** starts a dedicated child using the chat's model. It starts at the beginning of the approved branch and reads the visible messages in order, oldest first, across earlier compactions. It updates the parent's `MEMORY.md` as it goes and reconciles earlier notes with later corrections. Long user and assistant messages continue across pages. The reviewer can open longer tool results by ID. Quip records each page it delivers. When the reviewer’s own context compacts, its next history request continues from that position. Searches and individual lookups leave the position unchanged. A long review can take many model requests.

The reviewer keeps a short account of its own unfinished work, including unsaved findings and corrections. Quip discards any summary cut off mid-answer. When a long previous summary needs a rewrite, Quip can use the space freed by splitting the input for the next reply. If the model still cannot finish, the chat keeps its previous context and any notes already saved. A new review starts at the beginning with those notes available.

Only a child approved for this task can submit a parent summary with `finish_memory_review`. Once the overview has reached the end and the reviewer finishes, Quip installs its summary as a compaction checkpoint when the chat is idle. Quip uses the parent chat’s current model and context window to decide how much recent history to keep. This includes any messages that arrived during the review. If the selected external model is unavailable, Quip keeps the previous context and the notes already saved. You can still search the full saved history. If the branch changes, earlier text is edited, or the new messages would no longer fit, Quip leaves the context alone. Cancel the reviewer from the parent chat with `/agents cancel NAME` to keep saved notes without applying the handoff. Use `/reload` to check for a new offer after an incomplete review.

### Connecting over SSH

Use `quip connect workstation` to pick a remote chat. Replace `workstation` with an SSH config alias or `user@host`. Both computers need compatible Quip versions. The remote daemon must be running. SSH must allow Unix socket forwarding. Follow OpenSSH’s usual prompts for host keys, passwords, passphrases or a security key.

When the remote host updates, an automatic Git installation on your computer checks for an update early. Each machine follows its own settings. The footer shows which machine is checking, building or installing. Once a compatible local update is installed, Quip reopens the same saved chat over SSH between turns. It restores your draft and attachments. You may need to sign in again.

If the new client cannot confirm compatibility, the current connection stays open. A new connection checks for protocol differences before opening the chat. Older installations without this check may need a manual update. When you close a remote chat, Quip prints a `quip connect` command with your SSH options and the chat ID. Copy it to return to the same chat, even if you started with `--new` or switched chats.

```sh
quip connect workstation --chat 'release checklist'
quip connect workstation '~/work/my project' 'release checklist'
quip connect -p 2222 -i ~/.ssh/work workstation --dir '~/work/my project'
quip connect workstation --new --dir '~/work/my project' --chat 'design review'
```

Quote paths starting with `~` so the remote machine expands them. A directory alone opens its most recent chat or creates a new one there. A chat name must match exactly. When names repeat, supply the directory or use the full session ID.

The remote account runs tools and keeps the chat. Your terminal handles the mouse, clipboard and file attachments locally. Anything you attach travels to the remote daemon over SSH. If the connection drops, keep the terminal open. Quip retains your draft and reconnects to the same chat. Press **F6** during an outage if SSH needs you to sign in again. Interrupted uploads retry with the original data. After a retry, press **Enter** again to send. Press Ctrl-D with an empty message box or type `/close` to disconnect. Use `quip connect --new` to start another chat. Run Quip directly on the host for `/anon`, `/permissions`, `/move` and environment changes.

In a connected chat, `/settings` opens the **remote host’s global settings** over the same SSH connection. Check the host shown in the panel before editing. Preferences marked as immediate save on that host as you change them. Use **Save and apply changes** for the rest. Your local configuration and terminal layout stay the same. If a save loses its connection or someone else edits the settings, reopen `/settings` to check the current values before retrying.

Both installations need support for remote settings. Run Quip directly on the host to start a hardware probe, review measured capacity plans or edit a long system prompt in an external editor.

Shell commands use the environment saved when the chat started. If an OpenSSH agent restarts, Quip can use a single matching replacement socket on the same host. If SSH works in your shell but fails in a chat, run `quip session refresh-env CHAT_ID` from that shell on the machine running the chat. The new environment applies on the next turn.

### Chat flags

These flags open a chat or set it up, in the terminal and with `--print`. All but `-c`, `-r`, `--session`, `--session-id`, `--fork` and `--ephemeral` also follow `quip resume` and `quip continue`. You can repeat resource paths and prompt additions in order. For single values, the last one wins.

| Flag | Effect |
| --- | --- |
| `-c`, `--continue` | Continue the most recent chat in this directory |
| `-r`, `--resume` | Open the cross-project picker (terminal only) |
| `--session ID\|PREFIX\|FILE` | Open a chat by its ID, the start of one, or a session file, which is imported first |
| `--session-id ID` | Open or create a chat by UUID or a label scoped to this directory, such as `review-1` |
| `--fork ID\|PREFIX\|FILE` | Copy a chat's active path into a new chat in this directory |
| `-n`, `--name NAME` | Name the chat the command opens |
| `--ephemeral`, `--no-session` | Keep the chat in daemon memory only |
| `--model PATTERN[:LEVEL]` | Start the chat on a model, optionally with a thinking level |
| `--provider NAME` | Search for `--model` in one provider |
| `--thinking LEVEL` | Set the thinking level: `off`, `minimal`, `low`, `medium`, `high`, `xhigh` or `max` |
| `--models PATTERNS` | Save the models Ctrl+P cycles in this chat, with an optional `:LEVEL` each |
| `--list-models [SEARCH]` | Print the daemon's models and exit |
| `-t`, `--tools LIST` | Enable only these tools, or with `+name` and `-name` entries add or remove built-in tools |
| `-xt`, `--exclude-tools LIST` | Turn these tools off, MCP tools included |
| `-nt`, `--no-tools` | Turn every tool off unless `--tools` names it |
| `-nbt`, `--no-builtin-tools` | Turn the built-in tools off and keep agent, Git, MCP, browser and extension tools |
| `--skill PATH`, `-ns`, `--no-skills` | Add a skill file or directory, or skip automatic skill discovery |
| `--prompt-template PATH`, `-np`, `--no-prompt-templates` | Add a template file or directory, or skip automatic template discovery |
| `-e PATH`, `--extension PATH`, `-ne`, `--no-extensions` | Add a native extension or directory for project approval, or skip automatic extensions |
| `-nc`, `--no-context-files` | Skip project instruction files and the project addendum |
| `--system-prompt TEXT_OR_FILE`, `--append-system-prompt TEXT_OR_FILE` | Replace the base prompt or append instructions from text or a file |
| `--offline` | Skip automatic updates on this launch. Providers and tools can still use the network |
| `--no-mcp` | Start no MCP servers and offer none of their tools |
| `-a`, `--approve` | Start the folder's current project MCP servers and extensions in each chat the command opens, for that chat only |
| `-na`, `--no-approve` | Start none of the folder's project MCP servers and extensions in each chat the command opens |
| `--theme PATH` | Load a theme file or directory for this run (terminal only) |
| `--use-theme NAME` | Use a theme for this run without saving it (terminal only) |
| `--no-themes` | Load no themes from the saved theme paths or the theme directories; `--theme` paths still load (terminal only) |

`load_skill` stays on while `read` or `bash` does, so `--tools read` offers it too, unless `--exclude-tools` names it. A sub-agent, and a chat that can start sub-agents, always keeps the agent tools that carry messages between them, whatever the tool flags or `tools.exclude` say.

A prompt after `-c`, `-r`, `--session`, `--session-id` or `--fork` is sent to that chat once it opens: `quip -c 'Run the tests again'`. An unknown option, a flag's invalid value, an unknown model or a chat that cannot be found is reported on stderr, and the command exits 1 before the terminal changes. Two of `-c`, `-r`, `--session` and `--ephemeral` (`--no-session`) given together keep the parser's own error and exit 2.

Resource flags apply to the root chats you open on this launch. For example, `quip -ns --skill ./review.md` loads only the named skill if settings allow it. Explicit extensions still need approval. The model receives prompt text and saved chats can retain it. Keep secrets out of prompts.

The tool flags save a selection with the chat, so its later turns, goals and sub-agents keep it, and sub-agents cannot widen it. Opening a chat without tool flags keeps its saved selection and says so; `quip session tools ID` shows it, replaces it or, with `--reset`, clears it. `[tools]` in `settings.toml` narrows every chat: `tools.default` sets the built-in tools each root chat starts from and `tools.exclude` turns tools off everywhere. A change to either reaches running chats at their next tool call, without a restart. A tool selection never widens the agent permissions. [Saved tool selections](https://github.com/sam0x17/quip/blob/main/docs/development.md#saved-tool-selections)

### Export and import

`/export` saves the chat as a self-contained HTML page in the working directory, with every branch, a tree of entries, rendered Markdown, and the system prompt and tools. `/export chat.jsonl` writes a file that keeps every branch and attachment but not the captured environment. `/import chat.jsonl` asks for confirmation, then opens a Quip export or a v3 session file as a new chat bound to the current environment. If the recorded directory does not exist here, it offers to use the current one instead. Paths accept `~/` and `file://`. Nothing in the file runs, and importing the same file again returns the same chat. From a shell, use `quip session export ID [PATH]`, `quip session import PATH`, or `quip --export FILE` to render a session file without the daemon. [Export and import](https://github.com/sam0x17/quip/blob/main/docs/development.md#export-and-import-chats)

### Claude Code and Codex

Quip can also import a selected [Antigravity CLI conversation](https://github.com/sam0x17/quip/blob/main/docs/interchange.md#antigravity-cli) or prepare a private Markdown file to attach in Antigravity. Use a trusted workspace for import because the external client can run hooks even during a preview.

`quip session external list --from claude` lists the Claude Code sessions recorded in the current folder, newest first; `--from codex` lists Codex threads. Add `--all` for every session, `--include-archived` for archived Codex threads, or `--json` for scripts. It reads `$CLAUDE_CONFIG_DIR` or `~/.claude` and `$CODEX_HOME` or `~/.codex` directly, without the daemon, and exits 7 when the store is missing. [Claude Code and Codex sessions](https://github.com/sam0x17/quip/blob/main/docs/development.md#claude-code-and-codex-sessions)

`quip session import --from claude --latest` imports the newest Claude Code session recorded in the current folder as a new chat; use `--session-id ID` or a file path instead, and `--from codex` for Codex threads, including compressed `.jsonl.zst` rollouts. A Claude Code or Codex file passed without `--from` is recognized. Add `--dry-run` to see what the chat would hold without creating it, and `--yes` to import without the confirmation prompt, which scripts need. The history is fitted to the new chat's context: older turns are summarized and the newest kept, within half the usable window unless `--fill` or `--budget-tokens` says otherwise. Nothing from the transcript runs, a call that never got a result is marked as not run, and the values of credential variables in your current environment are redacted from it. The chat runs in the current folder unless `--cwd` or `--use-recorded-cwd` says otherwise. Importing the same file again returns the same chat; a session that has grown since becomes a new chat. [Importing a session](https://github.com/sam0x17/quip/blob/main/docs/development.md#importing-a-session)

`quip session export CHAT --to claude` writes a chat as a new Claude Code session recorded in the current folder and prints the `claude --resume` command that continues it; `--to codex` writes a new Codex thread for `codex resume`. Quip sizes the history for the model your Claude Code or Codex would use there, keeps the newest turns and summarizes the rest within half its usable window (`--fill` and `--budget-tokens` change that), and writes tool calls and their output as text. A Codex thread is stamped with the provider Codex is configured to use; if your recent threads use another, Quip warns and `--codex-provider ID` picks a configured one. Credential values from the chat's environment are redacted, and an existing file is never overwritten. Add `--dry-run` to see the plan and `--yes` to write without the confirmation prompt. [Exporting a session](https://github.com/sam0x17/quip/blob/main/docs/development.md#exporting-a-session)

In a chat, ask Quip to bring in a Claude Code or Codex conversation, or to hand the chat over to one. The built-in `conversation-transfer` skill runs these commands, reports how much of the history fits, and asks before it writes anything. Processes Quip starts for a chat, such as its shell commands, find the chat's id in `QUIP_SESSION_ID`, and its daemon's directories in `QUIP_HOME` and `QUIP_CONFIG_HOME`. Set `disabled_skills = ["conversation-transfer"]` under `[skills]` to turn this skill off, or `builtin = false` to turn off all of Quip's built-in skills. [Moving conversations](https://github.com/sam0x17/quip/blob/main/docs/interchange.md)

You can also ask Claude Code or Codex to import a Quip chat. Quip installs
[companion skills](docs/interchange.md#from-claude-code-or-codex) in existing
profiles. Run `quip skills companion status` to check them.

### Extensions

Native extensions add model tools, slash commands, and transcript panels. Add one under `[extensions.NAME]` in `~/.quip/settings.toml`, then turn it on in **Extensions** under `/settings` or with `quip extension enable NAME`. [Native extensions](https://github.com/sam0x17/quip/blob/main/docs/development.md#native-extensions) explains the settings, [hello-extension](https://github.com/sam0x17/quip/tree/main/examples/hello-extension) is a small example, and the [`quip-tools` SDK](https://docs.rs/quip-tools) documents the protocol.

## Documentation

- [Development guide](https://github.com/sam0x17/quip/blob/main/docs/development.md): settings, services, terminal controls, agents, interchange, and checks
- [Moving conversations](https://github.com/sam0x17/quip/blob/main/docs/interchange.md) between Quip, Claude Code and Codex
- [Linux feasibility and measurements](https://github.com/sam0x17/quip/blob/main/docs/linux-feasibility.md)
- [Implementation progress](https://github.com/sam0x17/quip/blob/main/docs/progress.md) and the [reviewed plan](https://github.com/sam0x17/quip/blob/main/docs/implementation-plan.md)
- [Changelog](https://github.com/sam0x17/quip/blob/main/CHANGELOG.md)
- API documentation on docs.rs, starting with the [`quip-tools` extension SDK](https://docs.rs/quip-tools)

## Status

Quip is pre-release software. Version 0.1.0 reserves the crate names and publishes the current build; 1.0 will follow once the release gates in the [implementation plan](https://github.com/sam0x17/quip/blob/main/docs/implementation-plan.md) pass. Until then, settings, the journal format and the library APIs may change between releases. More terminal controls are under development. The macOS migration command supports an explicit cutover from the legacy harness's service, and rollback. [Implementation progress](https://github.com/sam0x17/quip/blob/main/docs/progress.md) records what has been verified so far.

Quip uses oMLX on Apple Silicon, llama.cpp for the Linux CUDA candidate, and Lightpanda for browsing. The current oMLX release includes the Qwen4 prefill cache fix. Quip keeps the compatibility patch for verified 0.8.5 installations.

## Development

The workspace uses the latest stable Rust and supports a minimum of Rust 1.89. The [development guide](https://github.com/sam0x17/quip/blob/main/docs/development.md) lists the checks CI runs, and [releasing](https://github.com/sam0x17/quip/blob/main/docs/releasing.md) describes how versions reach crates.io and GitHub.

| Crate | Purpose |
| --- | --- |
| [`quip-cli`](https://crates.io/crates/quip-cli) | The `quip` command |
| [`quip-tui`](https://crates.io/crates/quip-tui) | Terminal interface |
| [`quip-runtime`](https://crates.io/crates/quip-runtime) | Daemon, local client transport and managed engines |
| [`quip-agent`](https://crates.io/crates/quip-agent) | Turn execution, context, compaction and goals |
| [`quip-tools`](https://crates.io/crates/quip-tools) | Native tools, MCP client and the extension SDK |
| [`quip-models`](https://crates.io/crates/quip-models) | Model transports, catalogs and backend adapters |
| [`quip-store`](https://crates.io/crates/quip-store) | SQLite session journal |
| [`quip-types`](https://crates.io/crates/quip-types) | Shared protocol and journal types |
| [`quip-external-session`](https://crates.io/crates/quip-external-session) | Claude Code and Codex session formats |
| [`quip-external-config`](https://crates.io/crates/quip-external-config) | What Claude Code and Codex configuration selects |
| [`quip-codex-pipe`](https://crates.io/crates/quip-codex-pipe) | Client for the user's Codex app-server daemon |
| [`quip-secrets`](https://crates.io/crates/quip-secrets) | Secret redaction |

## License

MIT licensed. The crate author is [sam0x17](https://github.com/sam0x17).
