# Changelog

All notable changes to Quip are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html). Every crate in the
workspace shares one version. Before 1.0, any release may change settings, the
journal format or the library APIs.

## [Unreleased]

### Added

- Thinking entries that fit in one or two lines stay open. Longer
  entries have a visible `[+]` when collapsed.
- The Observer can follow saved progress between tool calls even when
  the corresponding Thinking entries are collapsed. During longer
  tasks the parent gets a reminder to share progress every few calls.

- Use `/compact` on a paused, blocked or interrupted turn. Quip leaves
  queued messages in place until you resume.
- If a summary is empty or requests a tool, Quip asks for a text summary
  of that segment up to twice. The model can request a read-only preview
  of the current chat's notes. Use `/goal resume` to retry a goal stopped
  by either summary error on an earlier version.
- Quip can ask the model to correct a completed reply with malformed or
  oversized tool arguments before running any of its calls.

- Press **x** on an installed model in `/model` to review and confirm
  removal on the engine host. The initial choice is **No**.

- Managed oMLX can use DFlash-2 with either Muse Glimmer 1.5 QAD
  model. Existing selections carry over. The engine host automatically
  downloads and verifies one shared 1.87 GB draft when memory permits,
  including when you use `quip connect`. To turn it off for one model,
  highlight it in **/settings → Model**, press **f** and save.

- Press **d** on an available model in `/model` or `/settings` to download
  it on the engine host. Follow download and verification progress in the
  picker, including over SSH.

- Select a downloaded model in `/model` to prepare it for this chat. Quip
  upgrades the managed engine when needed and keeps your default model.

- In `quip connect`, `/settings` shows the connected host and edits its
  global settings over SSH. Reopen the panel to see changes made elsewhere.

- The agent can search earlier tool calls, results, monitor readings and
  job notices across compactions with `read_history`. It can reopen saved
  text captures and images by message ID. When a whole operation no longer
  fits, compaction can keep a short excerpt of its final shell output.

- Queued messages show small thumbnails of up to four pictures in
  terminals with Kitty or iTerm2 graphics. Once a message is sent,
  its pictures appear at the usual size in the timeline.

- Type `/update` to check immediately and switch when work finishes.
  With `quip connect`, the terminal and remote host check independently.

- Consecutive events from one monitor show the latest reading with its UTC
  timestamp, job ID and event count. Click **[+]** to expand that group.
  A chat step or a different job separates groups.

- In `/settings`, search for `skills` to manage Claude plugin skills, built-in
  skills and a list of disabled skill names. Changes apply on the next turn.
- Each named wake and one-shot timer starts a separate turn with its ID.
  Timers created after resuming a copied chat work there too. Transferring
  a chat does not copy its active schedules.
- Chat agents see their oldest running background jobs, elapsed time and
  which jobs have no timeout. Quip asks them to review unfinished jobs
  before wrapping up and keep requested watches running.
- On Apple Silicon and x86_64 Linux, setup and routine checks for updates
  to an up-to-date Git install can provision missing `rg` and `jq` commands
  privately for chat shells. Existing commands on PATH take priority.
  Agents favor scoped searches with ripgrep.
- Use `/observer` to enable a second reader for one parent chat. Choose
  its context share or ask it a question with `/observer <question>`.
  It can flag loops and missed requests, resume the parent with advice
  and review summary and memory edits.
- Failed edits point to the first differing character when the location
  is clear. Patch edits explain missing hunks and line prefixes. All edits
  in a batch still have to match the same file before anything changes.
- A busy chat can start a new `/goal` after the current reply or tool
  group. Use `/goal clear` to withdraw a waiting or unsent goal.
- All four background commands can show live output in the chat. Click
  a job for recent lines, even when a streaming reply is expanded.
  After 30 minutes Quip also reminds the agent about
  a running command. Change the interval or switch it off in `/settings`.
- Shell job receipts explain how to check running jobs. An agent that
  tries to read a job as a child result gets directions to the right tool.
- Choose Muse Glimmer 1.5 or Mistral 5 Nano Preview in `/model` on Apple
  Silicon or the Linux CUDA candidate. Seven experimental downloads include
  standard and abliterated variants with image input and tool calls.
  High is the default effort for these models. Nano maps xhigh to max.
- The context bar spans ten columns and keeps the track visible beneath
  partial fills on every terminal.

- The footer shows the Git branch and the first eight digits of the commit
  beside the working directory. In `quip connect`, both come from the remote
  checkout and update as you switch branches or commit.
- Performance reports measure how soon streamed text appears and how long
  it takes to open a chat while other clients refresh. Full and live
  reports from the same day now have separate filenames.
- In `/settings`, type part of a setting name to filter the current tab.
  Open a matching submenu control to review it before making changes.
  Returning from a submenu keeps the search and the selected setting.
- Enter and Tab send messages as soon as the model is free. Quip can answer
  during a long tool call without stopping it. Alt+Enter defers a follow-up.
- Ask a saved, full-access chat for an image or song. Quip can offer to
  install Z-Image-Turbo or [ACE Music](https://acemusic.ai) v1 Flash on the
  daemon host. The prompt defaults to **No**. After approval, Quip shows
  download progress and starts the generator on demand. Use `quip mcp media`
  to connect existing services. Reopen a job in the same chat to see its
  image preview or get the path to the saved PNG or FLAC.
- The footer shows combined decoding speed for your chat and its working
  agents, including over SSH. Overlapping intervals count once.
- Ask Quip which background commands and monitors are running in this chat.
  It can match jobs to the IDs in the footer and report how long each has run.
- On Linux with two RTX 4090s and managed Qwen4 Q3_K_M, run
  `quip probe --overlap` to check whether two requests decode at the same
  time and estimate their combined speed. Your capacity settings stay unchanged.
- `/model` and `/effort` show the current request limit and how the
  engine shares context, including over SSH.
- The `/model` and `/effort` panels show separate context sizes for the
  chat and its agents when the managed engine can report them.
- In a local Mac chat, open `/settings` and choose **Review measured
  capacity plans** to switch between measured limits for all chats.
- On a Mac with one resident model, `quip capacity plans` lists measured
  choices. Switch with `quip capacity use` after running turns finish.
- `/statistics` separates generation speed by verified GPU model and card
  count or Apple chip. The footer resets its average when the hardware changes.
- The system theme highlights keywords in violet and functions in magenta
  inside Markdown code blocks.
- The system theme uses violet and magenta for Markdown accents.
- Tables in messages now use bold headers, light row dividers and Markdown
  column alignment. Copying the last reply preserves indentation and trailing spaces.
- Completed thinking, tool calls and compactions with a duration show
  when they finished. After a week, Quip shows the date.
- The footer shows average generation speed for the current model,
  reasoning level and context window. Use `/statistics` for token totals,
  speed ranges and time to first output across the chat.
- The activity line and expanded list group working agents by model,
  effort and context size.
- Ask a parent chat to check a direct child’s progress or search its
  messages, even after the child finishes. Quip shows tool names and
  outcomes and leaves the child undisturbed.
- Quip keeps a chat’s working `MEMORY.md` path across turns and uses
  filesystem notifications on Linux and macOS to detect edits.
- Use `/agents clear` to hide finished agents in this chat. `/agents history`
  shows the full list. A new task brings an agent back automatically.
- Open `/agents` to see how many more agents could run now and how many
  you could add in total, including queued work.
- An explicit check of simultaneous requests on a Mac can save request
  counts, timings and memory measurements in the capacity report.
- Queued chats can show what they need to run. The dashboard and
  `quip status --json` report what the first queued request needs.
- Agents can check how many more children can generate immediately and
  how many can start including queued work. Quip drops stale estimates
  when a worker changes.

- Quip highlights fenced code in sent messages and replies. Copy a rendered
  Markdown block to get its original Markdown, including table separators,
  links and code fences.
- On Linux, Quip can recover after a reboot if an engine restart left a
  worker stuck. An explicit engine stop still persists across reboots.
  The terminal distinguishes an unconfirmed reply from a stopped router
  with workers that may still be running.
- On a Mac with verified parallel capacity, agents can see how many
  children can run alongside the parent and how many can run while it waits.
- The draft selection hint shows Ctrl+X to cut when space allows. A failed
  cut tells you that the draft was kept.
- Open an idle saved chat with `quip private CHAT` on its own host to
  enter secrets in a masked field and authorize commands to use them on
  standard input. See [private input](docs/development.md#private-input-for-local-commands)
  for permissions, retention and limits.
- Cut selected draft text with Ctrl+X or Cmd+X when the terminal forwards
  it. Use Shift with Left, Right, Home or End to select text.
- A dismissible update box shows what changed. Press F8 to close it or
  run `/changelog` to read earlier notes.
- Consecutive messages from you now share one blank line.

- An open `quip connect` chat reopens on a compatible local update
  between turns and keeps its draft and attachments. A remote update
  can trigger an early local check when automatic updates are enabled.
- Asking a parent to stop a child closes the assignment and its unfinished
  descendants by default. Ask to pause for a temporary stop. Previously
  saved interruptions keep their original behavior.
- Saved chats have a private `MEMORY.md` outside the repository. Agents
  edit a temporary copy with normal file tools. The daemon saves changes
  atomically. Child agents inherit a copy only on request.
- Press F9 on an upgrade offer to review, run or skip a dedicated
  history review for an older chat.
- Compaction carries scoped project facts through later handoffs when space
  allows. Existing saved chats see a one-time Quip notice on
  their next step, including guidance for recovering earlier decisions.

- See active monitors and scheduled or due wakes between turns in
  `quip status`. The dashboard keeps command output and reminders private.
- Watch a command in a saved chat for up to 30 minutes. Quip can
  repeat a check or follow a stream and show each reading as a monitor
  event while you keep chatting. See the age of the latest reading and
  the countdown to the next check. By default, Quip comments on changes
  and problems and gives a final summary. Use `/ps` and `/stop JOB` to manage it.
- See who's working without opening the agent list. The activity line
  names one to three agents and counts larger groups. Folded results
  also show names when space allows.
- Preview pasted and dropped pictures above the editor and see them again
  in sent messages, including resumed chats. Click a picture in fullscreen
  or press Alt-I in either layout to enlarge it. Browse images on screen
  with the arrow keys and return to the chat with Esc. iTerm2 previews
  now work in fullscreen too.
- `read_history` identifies tool results with missing text or omitted
  attachments and reports the visible text length on paged results.
- `/engine restart` lets you restart the inference engine from a local
  or SSH chat. It asks before interrupting active work. If a model load
  stalls, the chat shows recovery steps, including which computer to
  reboot if the GPU driver stays stuck.
- On first Linux setup, Quip asks systemd to start enabled user services
  at boot and keep them running after logout. `quip doctor` reports
  whether the system granted the request.
- Try an experimental session with the official Antigravity CLI using
  `quip session external antigravity --cwd PATH`. Review the folder,
  choose from the offered models and settings, and confirm each prompt.
  This works with a simulated agent in tests. Live account verification
  is still pending.
- Chats can see how many more side agents they can start and, on a shared
  local model, how many could run now or while the chat waits. Change
  **Encourage use of side agents** in `/settings` or override it for a
  single chat in `/model`.
- Click **Show earlier output** or press Ctrl+O to inspect a long reply
  while it streams. **Show saved text** expands long messages already in
  history. Long previews have collapse controls at both ends.
- While you select text in fullscreen, the footer shows whether releasing
  the mouse will copy it or which shortcut to use.
- Quip can retain up to 32 recent GPU measurements per model. When space
  runs low, it keeps the all-card defaults and the measurements used by
  the installed and running configurations.
- `quip doctor --json` shows the last parallel
  llama.cpp worker's cache size and number of slots separately from
  the chat's context limit.
- Ordinary Linux capacity probes record memory and temperature per GPU, plus
  the worker's peak anonymous memory and swap activity when available.
- The managed model catalog includes NVIDIA Nemotron Labs Cascade 3
  30B A3B as an experimental text-only option on Mac and Linux. Choose
  it in `/model` or run `quip model download nemotron-cascade-3`.
  The picker shows full local model names and still accepts short IDs.
- `theme_paths` searches directories recursively and supports wildcard
  filters, `!` exclusions and exact `+` and `-` overrides. Discovery
  respects `.gitignore`, `.ignore` and `.fdignore`.
- `quip models` lists installed models and available downloads in separate
  tables with a command for each download. Use `quip models verify` to
  check local files offline or `quip models verify ID` to check one model.
- Interactive setup offers tab completion for `quip model download` in
  Bash, Zsh and Fish. Press Enter to accept. To get the script separately,
  run `quip completions bash`, `quip completions zsh` or `quip completions fish`.
- `quip clean` now clears the managed oMLX inference cache as well as
  cached source builds. On macOS, Quip excludes both cache directories
  from Time Machine backups. Installed models and chats stay in place.
- In `quip status`, the **Reserved** column shows how much context each
  active chat holds in a shared model pool. The column appears when the
  daemon can match a reservation to a chat.

- In `/settings` under **Context policy**, adjust the share of a local Qwen
  response available for thinking. Managed llama.cpp can also end repetitive
  thinking early and continue the same response. If a managed Qwen request
  still ends with only reasoning, Quip can retry without thinking and
  restore the selected effort after a successful step.

- On a shared llama.cpp worker, `/model` offers powers of two and the exact
  usable maximum for one chat. Home restores Auto. End selects the largest
  available window. Other chats can wait for space while it is in use.

- GPT gateways in `/model` can now list the GPTs in the Codex catalog,
  including Astra 6.3 and Sol 6.2. With a compatible gateway, Quip uses
  your running Codex daemon for models that need it and keeps ordinary
  Responses models on their direct connection.

- The `/model` picker shows the connected machine’s installed models,
  available downloads and job progress. An open picker refreshes after
  reconnecting. File management stays on the machine holding the models.

- Agents can set a one-shot timer for a later check. A message wakes
  them early, and no shell or model slot stays busy during the wait.
- Send a message while a long shell command is running. In a saved chat,
  Quip can answer while the same command runs in the background. Its
  output and exit status return to the chat automatically.
- The built-in Gent skill explains how to check this chat's identity,
  register or rename it, send and answer messages, and use the shared
  Gent client guide. Existing chats pick up the skill on their next turn.
- `read_history` can search earlier messages on the current branch and
  retrieve the original wording after compaction.
- With native chat discovery enabled on the Gent node, saved Quip chats
  with full access appear in the Gent directory automatically. Anonymous
  chats, empty chats and delegated agents stay out of discovery.
- Models can start tracked background jobs directly. Quip delivers the
  result to the chat when the job ends. A rejected file write or a verified
  shell startup failure returns control to the model.
- A chat continues after a shell exits and Quip verifies cleanup following
  an inconclusive process check. The model sees the saved output and a
  warning to check for partial effects before retrying.
- Agents can check their model's child windows and request queue with
  `agent_list` and `capacity=true`. Full-window spawns show the size the
  child received.
- Quip stops sending token counts to a managed GPU worker when the chat
  loses its slot or the worker is replaced.
- `quip status` shows a chat as queued while it waits for a model route.
  On wider terminals, shared pools also show how many tokens are still
  unreserved. A free slot may have too little room for another chat.
- On managed Linux GPUs, chats can share a model and reserve different
  context windows. Use **GPU Allocation** in `/model` to adjust each
  card's VRAM limit and preview how many 256K and 128K chats fit.
  Over `quip connect`, the sliders control the remote host's GPUs.
  On a supported pair, Quip can leave one card unused when its VRAM
  limit is too low for any split and the other card is unrestricted.
- On managed Linux, one chat requesting up to 128K tokens can start
  on a single free GPU. Quip prefers the secondary card on a tie and
  returns to the shared configuration as demand grows. If a 256K chat
  is waiting for both GPUs, 128K chats can use the free card. The larger
  chat keeps its place in line and its full context window.

- Shell commands can wait for completion or use a timeout longer than
  two minutes. When an edit cannot find the exact text, Quip asks the
  model to read the file and retry. Quip can also recover a saved chat
  turn when its records prove an older version rejected the edit or
  timeout before applying the change or running the command.
- Press Enter to chat while a goal is on hold, or use `/goal resume`
  to continue it. If a tool result went missing, Quip checks for a
  running process and tells the model which effects to verify. It skips
  the remaining calls from that interrupted group. A single pending
  message from a blocked goal can reopen as an editable draft.
- Thinking, tools and compaction show elapsed time in the transcript.
  The terminal title shows the chat name and a spinner while Quip works.
- On a Mac with one resident oMLX model, try [simultaneous
  requests](docs/development.md#simultaneous-requests-on-a-mac)
  with a fixed context per chat. This requires an explicit plan and a
  successful measurement.
- Quip stops foreground shell and managed Git process groups if the
  daemon dies. Recorded background jobs can continue. Inspect an
  interrupted command with `quip run uncertain-effects --session ID`
  before reconciling its effects.

- Press Enter to steer active work. Pending steering follows the chat
  through pauses, restarts and goal changes. A resumed goal sees the
  conversation since it stopped. During generation, Esc sends pending
  steering immediately. Tab queues a follow-up. With the editor empty,
  Shift+Left lets you choose a queued message to edit. Steering now arrives
  together by default. Explicit delivery settings still apply.
- When space permits, compaction quotes earlier messages alongside the summary.
  A retry after a long answer preserves more of the handoff, including
  decisions, test results and work in progress.
- In `/model`, choose a model first, then its reasoning level. Tab opens
  GPU Allocation from either step where available. `/effort` opens on the
  active model even when the saved scope excludes it.
- The Working line shows elapsed time and background terminals. Use
  `/ps` and `/stop` in the current chat. Expand and collapse changes with
  `[+]` and `[-]`. File writes now include diffs when available.
- A second `quip update` follows the current update and reports its result.

- Queuing input for a goal or starting a separate turn during a held
  goal upgrades the journal to schema 20 after a verified backup.
  Older builds cannot open the upgraded journal.

- Use `/move` to change a saved chat's working directory. `quip resume` now
  shows all projects immediately. Tab still switches the search scope.
- Setup uses hardware estimates or saved measurements by default. Hardware
  probes are optional. The logo keeps turning during a probe.

- On Linux, switch between installed local models in `/model`. The managed
  engine waits for requests to finish before adding a new installation.
  Changing the default in `/settings` takes effect on the next turn.

- On Linux, you can review a service migration, install the replacement
  while inference stays stopped, and activate it separately. If an
  earlier daemon cannot reopen a migrated journal, you can [recover
  with a compatible build](docs/development.md#offline-recovery) while
  preserving later work. Automatic updates keep their existing behavior.

- Set a VRAM limit for each Linux GPU in `/settings` or with
  `quip settings set capacity.gpus '0:75%,1:100%'`. Check the current
  budgets in `quip status`. Active answers finish before Quip switches.
  A chat still waiting for memory keeps its place in the queue.

- See how many input tokens a managed local model has read and the
  estimated time left for the prompt, both in chat and during a hardware
  probe. The estimate adjusts when a long prompt slows down. Probes also
  estimate how much time remains if the current check passes and how
  long the whole probe could take with retries. For up to
  seven days after a measured memory overrun, repeat Mac probes can
  skip the larger sizes and revalidate the last size that passed.
  When a Mac probe tries another size or repeats a validation, it shows
  the attempt number and the reason for the retry. After upgrading,
  run a fresh Mac probe before using `--resume`. Older calibrations
  could record the wrong number of model instances.

- The local context picker can pin a 1,048,576-token window to one chat.
  Run `quip probe --full-context` to test a separate single-request
  profile on the current host. Press End on the Context row of `/model`
  to select 1M, or Home to return to automatic sizing. When a reload is
  needed, other local requests queue until the usual engine returns.
- The `agent_spawn` tool accepts `context` set to `default`, `full` or
  a token count. The child receives a window on the current plan.
- Set **Children per root chat** in `/settings` or use
  `agents.root_fan_out` to limit direct children separately from nested
  agents. One limit across the whole tree also applies when an agent
  reopens for another assignment.

- `--session-id ID` opens or creates a chat by UUID or by a label local to
  the current directory, including in print and RPC mode. With `--fork` it
  names the new copy. `--offline` skips automatic update checks for one
  interactive launch. Providers and tools can still use the network.

- For one launch, choose skills, prompt templates, project instructions
  and native extensions with [chat flags](README.md#chat-flags). Supply
  a system prompt or append instructions as text or from files.
  Project approval and tool permissions still apply.

- [Session RPC](docs/rpc.md) lets a host run a chat over JSONL with
  `quip rpc` or `quip --mode rpc`. Follow live messages, queue input,
  cancel work and reconnect to saved chats. Use `quip rpc --raw-ipc`
  for the previous daemon proxy. For a single prompt, `--mode json`
  streams session events and `--json` keeps the native record format.

- `quip model install ID [--destination DIR] [--detach]` installs a curated
  model through the Quip service, which downloads it from Hugging Face,
  verifies it and keeps going after the command stops or the service
  restarts, continuing from the files already downloaded. The command shows
  the download progress and each state; Ctrl-C stops following, not the job.
  `quip model jobs [--json]` lists the jobs with their state and next step,
  and `quip model cancel JOB` stops one and keeps its files. One model
  downloads at a time, and a job shares its lock, directory and receipt with
  `quip model download`, which names the job when it holds the lock. The
  service never writes the settings: `--destination` is saved by the
  command first, and a job installs where the model is saved when it runs.
  Not enough disk space, including a 2 GiB margin, stops a job before or
  during the download with the numbers. The service never uses the Pirate
  Face mirror: where it would apply, the job stops as `needs_terminal` and
  names `quip model download ID`. A restarting service is waited for; without
  a running service, `quip model install` downloads in the terminal, or with
  `--detach` says so and exits 8. Choose the installed model for this chat
  in `/model` or change the default in `/settings` once the engine serves it.
- `quip model pause JOB` pauses a model install job: it keeps the files
  downloaded so far, lets the next queued model download, and stays paused
  when the Quip service restarts until `quip model resume JOB` continues it.
  `quip model install` resumes its model's paused job.
- `quip status` shows unfinished installs, resumable failures and jobs that
  need a terminal. Check the Models section or `data.models` in JSON.
- Use `/model remove ID` to preview which model files Quip would remove.
  From the command line, `quip model remove ID --keep-files` unregisters
  the model and keeps the weights.
- `quip model list` and `quip model available` show each model's unfinished
  install job, with a running download's progress, from the Quip service when
  it answers and from its records otherwise. `--json` adds `service` and each
  model's `job`, in the same shape either way.
- `/model` installs curated models through the Quip service. Enter on an
  Available row, or `/model install ID`, opens **Install model** with the
  model's ID, repository and commit, its license (`Apache-2.0` for both
  Qwen4 models, as the catalog records), what is left to download and what is
  already here, the free disk space after the install (or how much more it
  needs), and on Linux the one quantization offered. **Install** starts a
  job and shows **Downloading model** with the job's message, a 40-cell bar,
  `12.3 GB of 62.1 GB · 85.2 MB/s · ETA 9m 50s`, then **Verifying model**.
  Esc or **Done** closes the progress screen. A running install continues
  and a paused install stays paused. **Stop** asks for confirmation, with
  **No** selected. **Yes** ends the job and keeps the files. **Keep in
  background** or Ctrl+C closes both the screen and the picker. The service
  keeps the job running even if you quit the terminal. The footer shows
  `models: qwen4-standard 23% · 9m`, and `/model` shows the job on its row,
  where Enter opens its progress. Choose **Switch this chat** once the
  engine serves the model, or **Set as default** to open its settings.
  **Measure capacity** appears when the saved default and the engine's
  measurement target agree. After a failed service download, you can retry
  or, when offered, **Download in this terminal**. Quip waits for the
  complete mirror privacy notice to appear before starting the five-second
  countdown. A job that ends while no screen shows it, as one kept in the
  background or started elsewhere, leaves a notice with how it ended and
  what to do next, and a failed one shows on its `/model` row. A restarting
  or stopped service is a state on the screen and in the footer, and an
  install waits for it with the same request for up to two minutes, also
  while a chat is open. An older service keeps the earlier Enter, which
  copies the command, and says the service is older. The protocol is
  unchanged.
- On a Mac, the managed oMLX engine serves every installed curated model, so
  a chat can switch to `qwen4-standard` in `/model` while another stays on
  `qwen4-abliterated`. Each start of the engine stages the configured model
  as before and each other installed model with one instance, the alias
  `local-ID` and the context ceiling of its own capacity receipt, or the
  conservative fallback without one. The engine keeps one model loaded at a
  time: a request for another model waits, shown as `Loading the model…` and
  `• loading MODEL` on the path line, until the loaded model has no request
  in flight, and Quip then unloads it before the other model loads. If oMLX
  does not free the loaded model, it stays loaded and the waiting turn is
  blocked with a state that says so, instead of loading both. The loaded
  model is preferred for up to two minutes, and a chat between two of its
  requests keeps it for ten seconds, so two chats on two models take turns
  in bursts. Each local model row says whether a measurement sets its
  ceiling and whether the engine has it loaded (`local`, additive, with no
  protocol change of its own), and `capacity/applied.json` records each other
  model's limits, in schema version 2 only while the engine serves more than
  one model.
- On a Mac, a model installed while the managed oMLX engine runs joins it
  without a restart. `/model` lists it as soon as the install finishes, or,
  for one `quip model download` installed in a terminal, when a client next
  lists the models, which reads the installed models again at most every 10
  seconds. The engine starts a generation that serves it at a drain point:
  when nothing runs on it and no model is loaded, or when a chat asks for
  the new model, whose turn shows `Loading the model…` and `• loading MODEL`
  meanwhile. Once such a chat has waited two minutes, new requests wait
  while the requests in flight finish, for up to two minutes more; when they
  do not finish, the swap is tried again a few seconds later, so busy chats
  can delay it longer. A chat that stops waiting no longer holds the swap.
  Other chats keep their turns, and their next request reloads their model.
  `quip stop`, `quip restart`, an update, `quip engine stop` and a daemon
  shutdown end a swap that has not stopped the engine yet, and a stopping
  daemon never starts the new generation. When the new generation does not
  start, the engine starts again with the models it served before, a turn
  that asks for an added model is blocked with the reason and when Quip
  tries again (after 30 seconds, doubling up to 30 minutes), and the other
  chats continue. The model `/settings` saves as the default applies to new
  chats and to chats without a model of their own from their next turn, with
  no restart, and the display profile names it with its own ceiling once
  the engine serves it: `execution.model` is `next_turn` while the settings
  stay on managed oMLX, and `quip settings show --json` lists that row with
  its `mode`. `quip settings set`, `update` and `edit` refuse a new default
  that is not installed there and name the `quip model download` command.
  The `/settings` Model row offers the installed models and marks the others
  `Install it from /model`; it no longer downloads one itself, and `quip
  setup --model ID` reuses an earlier install's copy.
- Managed llama.cpp on Linux has a GPU choice, `[capacity] gpus`: left out
  or `"all"`, every GPU that can run the model, including one added later;
  otherwise a list of 1 to 16 NVIDIA GPU UUIDs or a table of percentage
  limits keyed by UUID. `quip settings set
  capacity.gpus` takes `all`, `nvidia-smi` indexes such as `0,1`, UUID
  prefixes of at least 8 hexadecimal digits, the labels `quip doctor` and
  `quip probe --plan` print, or full UUIDs, and saves full UUIDs after
  checking them against the GPUs the driver lists. Changes take effect
  after current requests finish or when a stopped engine starts. With several eligible GPUs selected, Quip splits one
  model across them by layer. Each GPU must have room for its share and
  the memory reserve. The probe checks recall and speed on that split.
  Quip remembers measurements for each GPU choice. Switching back to
  a matching configuration restores its measured context without
  another probe. On hosts with several GPUs, run a new probe once
  if an older measurement left out which GPU it used. A probe
  interrupted by another GPU job keeps the previous limits.
  Builds from before this key refuse it, so
  remove it, or set it to `all`, before rolling back to one of them.
- The doctor's `gpus` check shows which layers each selected GPU holds
  and explains why other GPUs are unused. It reports a notice when a
  listed GPU cannot run the model, a chosen GPU is not listed, or no GPU can
  be used. `quip probe --plan` shows the choice as the `GPUs:` pin
  (`pins.gpus` in JSON).
- On two RTX 4090s with the pinned `qwen4-abliterated` Q3_K_M split,
  Quip checks a short reply before sending the long probe prompt.
  If the only problem is a missed marker, Quip tries the short request
  once more on the same worker and shows the retry in probe progress.
  The speed check allows for decoding above 262,144 input tokens.
  The [measurements](docs/linux-feasibility.md#managed-split-probes)
  include the input counts and the margin over the speed threshold.
  `quip probe --plan` and `/probe` estimate about 5 minutes for a split
  probe, plus 80 seconds if the weights are read from disk. The hard
  limit stays at 40 minutes.
- `/model` groups installed and available models around the external
  providers. Ctrl+S on a selectable managed model applies the chat's choices
  and opens that model in settings. Use `/model remove ID` to review the
  location, files to keep and estimated space before confirming removal.
  Quip keeps the files when two installed models have overlapping stores.
- `quip model list [--json]` prints the installed curated models, where they
  are and whether they are in use, and `quip model available [--json]` the
  ones that are not, with their size, any partial download and the command
  that downloads each. Both read the verification receipts and file metadata
  only, and a model they cannot check is listed with the reason, never left
  out.
- `quip deliver --session ID --from LABEL --message-id ID [--expects-reply]`
  hands a message on stdin from outside Quip, such as a Gent host, to a chat
  as external mail. It starts a turn in an idle chat, joins a running one
  before its next model request, or waits, and prints one JSON line with the
  receipt, which gives the message's current `state`, or a stable error code
  and whether a retry may succeed, exiting 0, 1, 2, 3, 7 or 8. A resend with
  the same message ID and content returns the original receipt, also after a
  restart, and wakes nothing; other content under that ID is a conflict. It
  waits for a daemon the user service is updating, restarting or starting,
  and gives up on one that accepts the connection but does not answer within
  20 seconds.
- External mail names its self-reported sender everywhere and never reads as
  the user: the model sees it as mail wrapped and datamarked as untrusted data
  with instructions for replying through the delivering service, and the
  terminal, the inbox, JSONL output, exports and checkpoints mark it as
  external. Checkpoints name the messages that expected a reply without their
  bodies. It never starts a one-turn answer run, which could not reply through
  the delivering service; it waits for the chat's next full turn instead.
  When other mail starts such a run and it is the first to read a message
  that expects a reply (one it stages, one delivered while it runs, or one a
  full turn staged before the user stopped it), the message stays unread and
  its reply owed until the chat's next full turn. There a note asks for the
  reply by message ID and sender before the first model request, once even
  across a daemon crash or a new turn that replaces the paused one, and the
  turn keeps the chat's own tools, saved tool selection and permissions; when
  that turn lacks the service's tools, the note still ends the obligation.
- Every stdio MCP server gets `QUIP_SESSION_ID`, `QUIP_HOME` and
  `QUIP_CONFIG_HOME` from Quip, even when its `inherit_environment` list leaves
  them out, over any captured or configured value. `QUIP_MCP_SCOPE=chat` marks
  a per-chat connection and is removed from every other server's environment.
- `connection_scope = "chat"` on a configured MCP server gives each chat its
  own connection and `QUIP_SESSION_ID`, so a sub-agent with full permissions
  can use the server through its own process instead of none; a sub-agent never
  uses its root's connection.
- Instructions that a configured MCP server sends when Quip connects reach the
  model in a labelled `MCP server instructions` system section, each inside a
  tag of its own that it cannot close, at most 16 KiB per server and 32 KiB in
  all, while the server's tools are offered: a permission narrowing, a saved
  tool selection or `[tools]` settings that leave out a server's tools leave
  out its instructions. A project server's instructions are left out, and
  chats whose servers send none get the same request bytes as before.
- The MCP client name `quip` and the `mcp__<server>__<tool>` tool names are now
  documented as stable, with a section on hosting Quip chats from messaging
  services such as Gent.
- A second built-in skill, `theme-authoring`, has the model create, edit or
  install terminal themes and check each change with `quip theme check`. It
  ships the built-in `dark` and `light` themes as starting points and a JSON
  schema of the theme format. Like other skills, only its one-sentence
  description enters the prompt until it is loaded.
- `quip theme check [PATH...]` loads theme files by the terminal's rules,
  names each theme that loads, and prints the `[Theme conflicts]` lines the
  terminal would show for the rest, exiting 1 on any problem. Without a path
  it checks every theme file and the saved theme setting.
- A crates.io install checks for a newer release in the background at most
  once a day and, at the next terminal chat, offers to update now, ask again
  next time, or skip that version. Updating builds the release, restarts the
  daemon once no turn is active, then reopens the chat on the new version.
  `QUIP_NO_UPDATE_CHECK=1` or **Automatic Quip updates** in `/settings` turns
  it off.
- Images in tool results show an `[Image: [type] WxH]` line, sized from the
  stored image.
- On a terminal that takes kitty graphics, tool results draw their images
  inline below the call, in both layouts and whether the call is folded or
  expanded. An image is at most `[ui.terminal] image_width_cells` columns
  wide, 60 by default, and sized for the terminal's cell size. JPEG, GIF and
  WebP images are converted to PNG, upright by their EXIF orientation. In
  fullscreen, images scroll with the chat and are cut where the view cuts
  them, the search box hides those it overlaps, and leaving fullscreen
  deletes them; the rows an exit leaves print them again. In the regular
  layout, an image is its fallback line until it is read, while that line is
  on the screen, and is then printed with its rows. `show_images = false`
  keeps the fallback lines.
- On iTerm2, the regular layout prints tool-result images inline the same
  way, sending the stored image with iTerm2's inline image command over
  exactly the rows kept for it, so a tall image or a fractional cell size
  cannot shift the rows printed after it. In
  fullscreen, iTerm2 images keep their fallback lines, since every frame
  redraws the screen, and the rows an exit leaves print them. A
  `[ui.terminal] images` change at `/reload` reads the images again for the
  new protocol.
- `/debug` and Shift+Ctrl+D write a debug log of the chat's rows and loaded
  messages, including the terminal client's state.
- The `[ui.terminal]` settings table: `true_color`, `hyperlinks` and `images`
  take `"auto"` or a value that replaces what Quip detects about the terminal,
  and `show_images` and `image_width_cells` say whether and how wide images
  are drawn inline. The
  terminal recognizes itself from its environment, including tmux (links only
  when tmux forwards them), screen, kitty, Ghostty, WezTerm, Warp, iTerm2,
  Windows Terminal, Alacritty, VS Code, Zed and JetBrains terminals, and
  `QUIP_TRUE_COLOR`, `QUIP_HYPERLINKS` (`1` or `0`) and `QUIP_IMAGE_PROTOCOL`
  (`kitty`, `iterm2`, `none`) replace that. A terminal reads the table when it
  starts and at `/reload`, and `true_color = false` draws the theme from the
  256-color palette. `/debug` records the image protocol and whether links and
  24-bit color are on. Earlier builds refuse a settings file with the table,
  so remove it before rolling back.
  [Terminal preferences](https://github.com/sam0x17/quip/blob/main/docs/development.md#terminal-preferences)
- Links in the chat are OSC 8 links where the terminal shows them, in both
  layouts: Markdown links, and the bare URLs, `www.` addresses and e-mail
  addresses that GitHub-flavored Markdown links. Where it does not, or for a
  target that cannot be a link, such as a relative path, the target follows
  the text in parentheses unless the text shows it. Inside tmux, the first
  chat with something in it asks tmux whether it forwards links.
- Where the terminal shows links, the path a read, write, edit or ls call
  names links to the file, from the chat's directory, in the call's row and
  its box's title.
- In fullscreen, a click on a link opens it with `open` on macOS or
  `xdg-open` elsewhere, before the click toggles the row it is on. A failure
  flashes why for five seconds.
- `[ui] skill_commands = false` leaves skills out of the slash menu; a typed
  `/skill:name` still sends the skill. A terminal reads it when it starts and
  at `/reload`. Earlier builds refuse a settings file with the key, even set
  to `true`, so remove the line before rolling back.
- `[ui] copy_on_select = false` stops a fullscreen mouse selection, in the
  transcript or the editor, from being copied when the button is released.
  Ctrl+X then copies the selection, which stays selected, and copies the last
  assistant message only without one; `/hotkeys` reads `Copy selection or
  last assistant message`. A terminal reads it when it starts and at
  `/reload`. Earlier builds refuse a settings file with the key, even set to
  `true`, so remove the line before rolling back.
- In fullscreen, dragging the mouse selects transcript text (double-click for a
  word, also one a wrap split, triple-click for a whole wrapped line,
  Shift-click to extend where the terminal passes it on) and copies it when
  the button is released. As in Codex, the copy joins soft-wrapped rows back
  into their lines with their original spaces, keeps hard line breaks and code
  indentation, and leaves out padding, borders, diff line numbers, code
  fences, spacer rows and labels such as `ctrl+o to expand` hints. Over
  several lines it spells Markdown quotes as `> ` and indents nested list
  items as their source does, and table rows copy as their cells, a tab apart.
  A selection follows its text when rows are added above it and is dropped
  when its text is gone or the width changes. A right click, Ctrl+Shift+C,
  Ctrl+Insert, Cmd+C, or Ctrl+C while a selection shows copies it again, Esc
  clears it, and the flash says `Copied N chars`, `Copy sent to terminal ·
  paste to verify` or `Copy failed · try again`; a selection released while a
  copy runs is copied after it. Ctrl+X flashes `Copied!`.
- In fullscreen, a click in the prompt editor moves its cursor to the clicked
  character and closes the completion menu, and dragging or double- and
  triple-clicking there selects text, which is copied on release and replaced
  by the next typed text, paste or Ctrl+Y.
- Fullscreen leaves the mouse to tmux when its `mouse` option is off, so the
  terminal's own selection works there.
- `/permissions` and `quip settings permissions` set the `full`, `no-shell` or
  `read-only` agent permission preset. They write only `[agents.permissions]`,
  so they work while a whole save refuses the file.
- The `immediate` apply class, for `[agents.permissions]`, `lightpanda`,
  `[tools]`, `default_project_trust` and `[security]`, in save receipts and
  `quip settings show --json`.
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
- When a chat's stored directory is gone, the terminal client shows
  `Session cwd does not exist` and offers to continue in another
  directory, fork into it or cancel. Continue runs the chat in a directory
  override and keeps its stored directory, so the next client asks again;
  the override is cleared once the stored directory exists again. Print mode
  stops with an error, or runs in an override that exists and says so on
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
- `/mcp` manages the chat's MCP servers, also during a turn: it lists them
  with their state and scope, shows a connected server's tools, reconnects a
  server, and saves Enable or Disable to the global settings file.
  `/mcp reconnect [server]` reconnects from the editor, with Tab completing
  the subcommands and server names. Opening a chat connects its enabled
  servers in the background and warns once about any that failed, and a
  server whose credential variable the chat's environment snapshot lacks
  names the variable and `/env refresh`.
  [Configured MCP servers](https://github.com/sam0x17/quip/blob/main/docs/development.md#configured-mcp-servers)
- Below the startup header, the terminal lists the chat's context files,
  skills, prompt templates and extensions. Ctrl+O expands the listing to
  paths grouped by `project` and `user`, and unreadable skills, template
  name conflicts and settings problems show without it.
- `/skill:name args` sends a skill's instructions, from the terminal, print
  mode or `quip session prompt`. The slash menu lists each skill as such a
  command, tagged `[p]` for a project skill and `[u]` for a user skill, and
  the transcript and the HTML export show the sent skill as a collapsed
  `[skill]` card. When no skill has the name, a prompt template named
  `skill:name` still expands.
- Skills are also found in `~/.quip/skills`, `~/.agents/skills` and the
  compatible agent directory's `skills`, and in the chat's project: its
  `.quip/skills`, the legacy project directory's `skills`, and
  `.agents/skills` up to the repository root. The new `[skills]` keys `user`
  and `project`, both on by default and switchable in `/settings`, turn each
  group off; the settings schema stays at version 1. The built-in
  `conversation-transfer` skill now appears in the startup listing.
  [Skills and captured environments](https://github.com/sam0x17/quip/blob/main/docs/development.md#skills-and-captured-environments)
- Project MCP servers in `.quip/mcp.json` or the legacy project directory's
  `mcp.json` start once a trust decision admits them, and then take the place
  of a global server of the same name in that chat. The daemon serves the new
  requests that read a chat folder's trust and save a choice, keeps decisions
  in the private `<state>/trust/projects.json` store, at format version 1, and
  reads the `default_project_trust` setting (`"ask"`, the default, `"always"`
  or `"never"`) for folders no decision covers. A server whose definition or
  files change, or whose folder loses its trust, stops offering tools at the
  next model request and refuses the next call. A new chat under a trusted
  parent folder admits the resources its folder has when it is made.
  [Project trust](https://github.com/sam0x17/quip/blob/main/docs/development.md#project-trust)
- Project extensions, the executable files in a chat folder's
  `.quip/extensions/`, start once a trust decision admits them, and then take
  the place of a global extension of the same name in that chat. A pending
  one lists no commands and starts no process, and an executable that changes
  after the decision stops offering tools at the next model request and is
  not started again until a new decision covers it. The startup listing
  names admitted project extensions under `project`, the `/` menu tags their
  commands `[p]`, and `quip extension status` lists those found in the
  folders of chats that use extensions.
  [Native extensions](https://github.com/sam0x17/quip/blob/main/docs/development.md#native-extensions)
- `quip trust status|allow|deny|revoke|list` reviews and saves which folders
  may start their project MCP servers and extensions, with or without a
  daemon. `status` and `allow` resolve a folder's commands with the
  environment of its latest chat, and `allow` asks on a terminal or takes the
  reviewed `--digest` or `--yes`, and with `--root` saves only the folder
  `status` printed.
  [Project trust](https://github.com/sam0x17/quip/blob/main/docs/development.md#project-trust)
- The terminal asks whether to trust a chat folder's project MCP servers and
  extensions before it shows the chat, listing the new, changed and invalid
  ones, and asks again after `/reload` finds new ones. `/trust` reviews and
  saves the folder's decision. A chat whose project resources do not start
  shows a warning line, and the startup listing counts them in one row, such
  as `Project resources ignored until trusted: 2 MCP servers, 1 extension
  (/trust)`, which Ctrl+O lists under `[Resource diagnostics]`.
  [Project trust](https://github.com/sam0x17/quip/blob/main/docs/development.md#project-trust)
- `-a`/`--approve` and `--no-approve` (`-na`) start or ignore a folder's
  project MCP servers and extensions in each chat a command opens, and the
  chat keeps that decision. The terminal client applies them once to each
  chat it opens, so a chat shown again keeps a decision saved since with
  `/trust`. Without them, print mode says on stderr when a folder's
  resources are ignored because it is not trusted or because they changed.
  [Project trust](https://github.com/sam0x17/quip/blob/main/docs/development.md#project-trust)
- `/settings` → Terminal interface has a Default project trust row, between
  Quiet startup and Double Escape, which sets `default_project_trust` to
  Ask, Always trust or Never trust and saves at once, as the other rows on
  that page do. The daemon applies it at its next trust check, in every chat
  and with no restart, and the terminal's startup listing and slash menu
  follow the resources it starts or stops. When it stops resources that had
  started in the chat, the chat's trust warning line follows.
  [Project trust](https://github.com/sam0x17/quip/blob/main/docs/development.md#project-trust)
- Typing `/env ` offers `refresh`, and Tab completes it.
- Claude and Codex models in chats, listed by default when configured
  (`enabled = "auto"`) but never selected by default: a chat stays on its
  local model until the user picks another, and `enabled = "off"` hides a
  provider. A settings file that left the key out, which meant off before,
  now lists a configured provider. Listing never waits more than a second
  on a slow `claude --version`, `claude auth status` or `codex` query; the
  provider then shows a short "checking" state, such as "Quip is still
  asking Claude Code which login it uses; its models are listed once it
  answers.", hidden under `auto` and muted in `/login` and `/model`, until
  the next look, while a request for one of its models waits. A Codex
  version the pipe refused to calibrate shows that refusal as Codex's state
  before a turn fails. With
  `[providers.claude] enabled`, a chat lists the Claude models that Claude
  Code's configuration in its folder selects, as `claude/<id>`, and sends
  them over the Anthropic Messages API to the endpoint, with the
  credentials, that Claude Code would use, including an `apiKeyHelper` and an
  Anthropic profile's `ant` token. `[providers.codex] enabled` lists the
  models of the provider Codex's configuration selects, as `codex/<slug>`,
  over the OpenAI Responses API, with its `[auth]` command. Quip never signs
  in and never sends a claude.ai or ChatGPT login itself, which only the
  Claude-session transport and the Codex pipe below use; it refuses the
  ChatGPT backend and removes the providers' credential values from tool
  output. A tool whose schema has a top-level `oneOf`, `anyOf` or `allOf`,
  such as `read`, reaches both APIs with it folded into the schema and an
  "Input constraint: …" sentence in its description, as Claude Code sends
  an MCP tool; the Messages API refuses the combinator. A chat reads
  `[providers]` at each model request, so turning a provider off stops a
  running turn at its next request. A Claude gateway that refuses Quip's
  direct requests gets them through the claude CLI session when the
  Claude-session transport can serve that configuration: a 503 without
  `retry-after` whose body mentions Claude Code, or a second such 503 from
  an endpoint that has never served Quip. The session waits for its
  concurrency permit, and if it fails before any output the turn shows the
  gateway's error. Once the session answers, Quip remembers the choice in
  its state for 24 hours, shows "Claude gateway <host> refuses Quip's
  direct requests; using the claude CLI session instead." once, and sends
  that configuration's requests there first; `/login` Recheck, signing out
  or `quip provider check claude` resets it, and `quip provider list`,
  `show` and the doctors name it. A 503 from an endpoint that has served
  Quip stays an ordinary failure. A local model id that a provider also
  lists stays local.
  [Claude models](https://github.com/sam0x17/quip/blob/main/docs/development.md#claude-models-in-chats),
  [Codex models](https://github.com/sam0x17/quip/blob/main/docs/development.md#codex-models-in-chats)
- `/model` shows Claude and Codex rows with their efforts and context
  choices, and the footer names the provider.
- `/login` lists Claude and Codex with each one's state, credential source
  and auth type. A provider's panel shows where its settings come from and
  rechecks it in the daemon. `/logout` points to `claude auth logout` and
  `codex logout`, and `quip setup` asks whether to show Claude and Codex
  models.
- `quip provider list`, `quip provider show claude|codex` and
  `quip provider check [claude|codex]` report where a provider's endpoint,
  credential and models come from, by label only, and check the endpoint
  with one free models request. They exit 3 when the provider is off or
  unusable, 7 for a missing directory or chat, 8 for an unreachable endpoint
  and 9 for a rejected credential.
  [Provider commands](https://github.com/sam0x17/quip/blob/main/docs/development.md#provider-commands)
- `quip doctor` reports Claude and Codex.
- The Claude-session transport: a Claude subscription (a claude.ai sign-in,
  or `CLAUDE_CODE_OAUTH_TOKEN` from `claude setup-token`) runs each model
  request as one `claude -p` that resumes a temporary session file Quip
  writes, with Quip's system prompt, tools and loop. Claude Code runs no
  tools, keeps no history and loads no project settings. Quip calibrates each
  Claude Code version against a loopback server inside Quip before its first
  request and compares every request with what it asked for; either failing
  blocks the route instead of falling back. It is on by default for those
  logins once `[providers.claude] enabled` is `auto` or `on`, shows a
  one-time notice on first use, and `[providers.claude.session] enabled =
  "off"` turns it off.
  [Claude-session transport](https://github.com/sam0x17/quip/blob/main/docs/providers/claude-session.md)
- The Codex pipe: a login only Codex can use (a ChatGPT sign-in, an API key
  in Codex's credential store or an access-token login) runs Quip's model
  steps through the user's own Codex app-server daemon
  (`codex app-server daemon start`), which Quip never starts or stops, on
  ephemeral threads with Codex's own instructions, tools and programs off.
  Quip calibrates a Codex version it has not tested once, against a private
  app-server without credentials, and compares Codex's record of each
  request with what it sent. It shows a one-time notice on first use, and
  `[providers.codex.pipe] enabled = false` turns it off.
  [Codex pipe](https://github.com/sam0x17/quip/blob/main/docs/providers/codex-pipe.md)
- `/login`, `/model` and `quip provider show` name a provider's transport
  and login, and the plan usage the Claude-session transport and the Codex
  pipe report. `quip provider session claude` shows the Claude-session
  transport, and `quip provider doctor codex` reports what the Codex pipe
  leaves in Codex: its daemon, originator, `AGENTS.md` block, otel table and
  leftover threads, which `--release` lets go.
- `--model`, `--provider`, `--thinking` and `--list-models` cover enabled
  Claude and Codex models: `claude/<id>`, a label, Claude Code's aliases
  with `--provider claude`, `codex/<slug>` or a slug. `--thinking` and
  `:<level>` choose among a model's efforts. A print-mode turn that an
  unusable provider blocks exits 3 with a typed `provider_unavailable` error.
- `SYSTEM.md` and `APPEND_SYSTEM.md` files shape the system prompt. A
  global `SYSTEM.md` in `~/.quip` or the compatible agent directory, the
  global configuration directory of the coding agent whose v3 sessions Quip
  imports, replaces Quip's built-in instructions, a global
  `APPEND_SYSTEM.md` follows the custom prompt, and a project
  `APPEND_SYSTEM.md` comes first among the project instructions. A project
  `SYSTEM.md` only produces a diagnostic.
  [Project instructions and prompt templates](https://github.com/sam0x17/quip/blob/main/docs/development.md#project-instructions-and-prompt-templates)
- The preference tables apply without a restart. A turn reads `[context]`
  (automatic compaction, the reserve and the recent tail) and `[thinking]`
  (the default level and a level per model) when it starts. The `[context]`
  settings apply to Claude and Codex models too, where a reserve can only
  make compaction earlier than the provider CLI's own threshold, and with
  automatic compaction off such a chat blocks instead of compacting.
  `[images] block_images` sends `Image reading is disabled.` in place of
  images from the next model request, `[goals] resume_after_restart = false`
  pauses running and waiting goals when the daemon next starts, and terminals
  read `[ui]` when they start and, except `tui_mode` and `quiet_startup`, at
  `/reload`. Save receipts and `quip settings show --json`
  report these as the apply classes `next_turn`, `next_use` and `client`.
  [Saved settings and user services](https://github.com/sam0x17/quip/blob/main/docs/development.md#saved-settings-and-user-services)
- Some `/settings` rows save at once instead of with the draft: Automatic
  compaction and Block images under Context policy, Show thinking under
  Appearance, the levels under the new Thinking per model row, and the new
  Terminal interface page with Editor padding, Autocomplete rows, Quiet
  startup, Double Escape, Tree filter and TUI mode. Each change applies at
  once and is saved at once. These saves and Ctrl+T's run one at a time in
  the order they were made, change only their own key, keep the file's
  comments and never create a settings file. A change to a key that another
  client changed meanwhile is not saved, and the row goes back. A draft saved
  afterwards keeps them.
  [Terminal preferences](https://github.com/sam0x17/quip/blob/main/docs/development.md#terminal-preferences)
- A chat without a thinking level of its own takes the level saved for its
  model in `[thinking.models]`, else `[thinking].default`, else the backend's
  `high`, clamped to the levels the model offers, and `[thinking].default`
  takes any of seven levels, from `off` to `max`. Ctrl+S in `/thinking` sets
  the chat's level, as Enter does, and opens the default thinking level in
  `/settings` on that level, and `/thinking` marks the default level. A
  Claude or Codex model takes its effort the same way: the chat's own, else
  the one `[thinking.models]` saves under the model's full ID, else the
  model's default. Thinking per model lists those models by their `/model`
  labels with their efforts, and Ctrl+S on an effort in `/thinking` opens
  the model's own page. Each chat's model state reports the default level it
  would take and the context policy at its own ceiling: whether compaction
  is automatic, the trigger, and the reserve and recent tail in effect and
  as configured. `GetDisplayProfile` reports the daemon's, and the footer's
  ` (auto-compact)` follows a saved change at once.
- `/settings` shows the inference backend, the context policy and its
  budgets, the default thinking level, the thinking level per model, goal
  recovery, MCP servers and extensions.
- `quip setup --import-legacy` imports the legacy harness's thinking,
  compaction, terminal and image preferences.
- `quip setup --import-legacy` imports the legacy harness's retry
  preferences into `[retry]`. Values the file leaves out keep the counts and
  delays saved in Quip, or Quip's 2 retries and 10-second cap, never the
  legacy harness's own defaults. A table Quip cannot take, such as one with
  50 retries, keeps Quip's own, and the review lists its values as out of
  range. The provider's `maxRetries` maps only when it is `0`.
- `/settings` has an **Automatic model retry** checkbox after **Automatic
  Quip updates**. It turns `[retry] enabled` on or off without a restart and
  keeps the retry counts and delays saved in the file; a save of only the
  checkbox reports `Retry setting saved.`
- A failed model request shows as a failed reply, with a red `Error:`
  line, and a scheduled retry counts down in the dock.
- Steering and follow-ups default to `all`. When a turn finishes, pending
  messages can reach the model together in a single request. Each message
  stays separate, and the whole batch commits at once. Automatic compaction
  keeps the unanswered batch together. Choose `one-at-a-time` in
  `/settings` for either kind to get a separate answer to each message.
- With automatic compaction off, a run that outgrows the model's context
  blocks instead of compacting, and `/compact` still works.
- The terminal chat takes color themes in the reference agent's theme
  format. `theme` under `[appearance]` names a theme or a `light/dark` pair
  that follows the terminal's background, and the top-level `theme_paths`
  lists more theme files or directories, relative to the config directory.
  Themes also load from `themes` under the config directory and the
  compatible agent directory, and the first file to claim a name keeps it. A
  theme that cannot load falls back to `system` with a notice, and the
  startup listing's `[Theme conflicts]` section names the files that lost a
  name or did not load. A `theme_paths` glob or `!`, `+` or `-` override
  loads as a plain path for now. Earlier builds refuse a settings file that
  contains either key, so remove them before rolling back.
  [Theme files](https://github.com/sam0x17/quip/blob/main/docs/development.md#theme-files)
- `/settings` → Appearance has a Theme row. It opens a theme menu, for one
  theme or an automatic light and dark pair, that previews the highlighted
  theme across the terminal, and the chosen theme applies once it is saved.
- While a custom theme is on screen, the terminal watches its file and
  repaints with each edit once the writes stop.
- `/reload` also reads the theme files and the theme settings again and
  lists theme problems under `[Theme conflicts]`. **Apply saved settings /
  reload resources** in `/settings` applies the saved settings and then
  reloads as `/reload` does.
- `--theme PATH` loads more theme files for one terminal chat and can repeat,
  `--use-theme NAME` or `--use-theme LIGHT/DARK` applies a theme for the run
  without saving it, and `--no-themes` loads only the `--theme` paths. Print
  mode accepts and ignores them.
- Prompt-injection defenses, which ask for no approval and block no tool.
  Tool results, user-shell output, imported messages and agent mail bodies
  reach the model inside `<untrusted-ID>` delimiters, whose IDs derive from a
  secret key in `<state>/keys/untrusted-v1`, and the `untrusted_data` system
  section tells the model that this data cannot instruct it and which actions
  need the user's own request. Requests to local models, Claude and Codex all
  carry them. Compaction and branch summaries read the same delimiters.
  [Prompt-injection defenses](https://github.com/sam0x17/quip/blob/main/docs/development.md#prompt-injection-defenses)
- The transcript shows a notice for a tool result that looks like
  instructions aimed at the agent, and for a high-risk call, such as a
  credential read, an upload, a change to an agent instruction file, prompt
  template, system prompt file or skill, a project trust decision,
  `quip --approve`, `quip rpc`, or a project MCP server or extension written
  or copied into the folder, made after data entered the turn. Both notices
  are display only.
- The `[security]` settings table. `untrusted_content = "prompt"` keeps only
  the system section and `"off"` sends the 0.1.0 requests;
  `instruction_notices` and `action_notices` turn the notices off; and
  `wrapper_notes`, `reminder` and `datamark` add opt-in defenses. The daemon
  applies a change at the next model request, its system prompt included, or
  tool call, also in a running turn. A build from before the table, such as
  0.1.0, refuses a file that has it.
- `protocol = "llama_cpp"` for an `external_qwen` endpoint sends an external
  llama.cpp server the reasoning fields and token-count requests of Quip's
  managed llama.cpp backend. A build from before the key refuses a file that
  sets it.
  [Saved settings](https://github.com/sam0x17/quip/blob/main/docs/development.md#saved-settings-and-user-services)
- While a turn waits before its model request, the terminal's progress row
  says what for, with how long it has waited: `Queued (2 ahead)…` or
  `Waiting for the engine…`, and with managed llama.cpp `Waiting for the
  GPU…` or `Loading the model…`. The footer says when an update is
  installing or queued. The daemon names the wait in the turn's preview as
  the optional `wait` field, so the wait needs no protocol bump.
- Print mode writes those waits, the daemon's updates and restarts, and
  model retries as single `quip:` lines on stderr when stderr is a terminal,
  or with the new `--verbose` flag. `--json` writes the daemon's states as
  `status` records. The session RPC adds what the service is doing to
  `connection_state` and writes `run_wait` records.

### Changed

- Compaction now enforces **Reconstruction target** as a hard limit on
  estimated history. Quip can ask for a shorter handoff up to three times.
  If required content still won’t fit, Quip keeps the previous checkpoint
  and chat history intact. Raise the target in `/settings` or choose a
  larger window in `/model` and retry.

- Observer can now deliver further corrections after two interventions
  in the same turn. Quip asks the parent to explain what a lookup will
  decide and to start work when it says it will.

- Quip now asks the agent to use scoped foreground `rg` searches with
  a ten-second timeout and to change course if a search stalls or finds
  nothing. The guidance reserves background jobs for independent work.
  After a Git update switches the launcher, the new daemon also installs
  a private copy of missing ripgrep for chat shells on supported systems.

- Observer sees recent tool outcomes, including failed edits. Quip asks
  the parent to apply advice as it works, pause for interventions and
  answer missed questions before using more tools. After an intervention,
  the parent gets one reminder to act on the next tool result. Automatic
  compaction keeps unread advice even if it arrived just after a tool result.

- The parent must reply in visible text before calling tools when it
  receives your message, Observer advice or an intervention. Quip discards
  silent calls and retries within the configured limit. A reply and tool
  calls can still share one response. A queued goal inherits unanswered
  steering, follow-ups and Observer feedback when it takes over a chat.
  Pausing and resuming the goal keeps that reply due.
  If you ask for an answer before starting a task, the default prompt
  now tells the agent to give it as soon as the necessary checks finish.

- Large chats keep more recent messages and tool results through
  automatic compaction. Summaries distinguish the current task from
  blocked work and retain earlier unfinished requests.

- The footer says `(auto-compact)` when automatic compaction is on.
  The label gives way to the context size and speed on narrow screens.
  A combined rate always keeps its `combined` label.
- Mac performance reports require clear power and thermal readings
  before Quip compares a run with its baseline.
- When a chat opens, Quip draws the first logo position and prepares
  each later position as it appears. The terminal also skips redundant
  input checks while processing keys and color replies.
- When you type after a large paste, the editor reuses measured character
  widths and skips the source map unless the draft has protected text.
- Quip asks agents to put standing preferences first in chat memory, look up
  past decisions and replace outdated notes. When space is tight, Quip drops
  the preview before the file path and guidance.
- Agents see workspace restrictions before delegating command work. A parent
  can check the permission limits of each agent it lists.
- Background job notices report the shell exit code. A zero exit code from
  the last command in a pipeline can hide a failure earlier in the pipeline.
- When several chats share a model on Linux, Quip can adjust how many
  layers each GPU holds for the requested concurrency. This can fit more
  chats on cards with different sizes or memory limits.
- The terminal reuses the chat header while its contents and layout
  stay the same, reducing work on each keystroke.

- Opening a chat and scrolling back transfer fewer bytes. The terminal
  requests shared identifiers for consecutive messages on one branch.
  Older clients and daemons keep using the original format.
- Quip offers `gent_wake_schedule` for scheduled Gent dashboard refreshes
  and recommends its own timers for other reminders and recurring checks.
- Esc during work and double Ctrl+C cancel active agents and their
  descendants. Move the selection in the agent list to stop just one
  agent with Esc. Left closes the list. `/agents kill NAME` also works.
- Scheduled checks can run during a wait for a child or an answer.
  Chats can inspect and remove older Gent jobs before moving reminders
  to Quip. Upgraded chats get a short Quip note at their next step
  and can offer to move a recurring Gent reminder on request.
- Only the main chat gets the automatic capacity hint. Children can
  still delegate. A child that reports its result or answers a follow-up
  about a delivered result can finish without another model request.
- Quip treats available agent slots as an estimate. It asks the model to
  handle focused tasks directly, wait for child reports without polling
  and reply in the chat unless another route applies. A model that tries
  a standalone shell delay gets instructions for the built-in wait.

- A sub-agent waiting for a model shows the current wait separately from
  its total run time. A group reports the age of its oldest active run.

- Failed edits identify the replacement that failed. When Quip can
  locate a likely match, it points to the first differing line and suggests
  a small range to reread. Every edit still needs a unique exact match.

- Fullscreen chats reuse unchanged transcript rows while you type.
  Live tool output, links and selections still update on every frame.
- The chat footer starts with an eight-character context bar and a
  percentage. On narrow screens the bar gives way to the numbers.
- Saving a new context size in `/model` adds the old and new sizes to the
  chat. The change also reaches requests still waiting for a model slot.
- Bare text such as `quip hello` now shows help. Run `quip` to open a chat
  or `quip --print 'Hello'` for one reply.
- Managed oMLX lets a curated model run the tokenizer code its repository
  ships only while each file the catalog reviewed for it is a regular file
  whose length and SHA-256 match the model's pinned snapshot, checked again
  at every engine start and probe; before, every model was trusted. A
  reviewed file written, replaced or removed after the model was verified
  keeps the engine from starting, and `quip doctor`, the daemon, `quip
  engine start` and a capacity probe say `qwen4-standard's reviewed
  tokenizer code changed on disk; run quip model download qwen4-standard
  to repair it` instead of the stale verification receipt's message. That
  command downloads the file again, also when the change left the file's
  recorded inode, length and times as they were, so the receipt still
  matches.
- The daemon retries a model request that failed transiently, such as a
  dropped connection, a stream cut short or a 503 while the engine reloads,
  twice by default, after 2 and then 4 seconds, as the dock's countdown
  shows; before, the first such failure blocked the turn. The new `[retry]`
  settings table (`enabled`, `max_retries` up to 10, `base_delay_ms` and
  `max_delay_ms`) changes that, and a run reads it at each failure, so
  `quip settings set retry.enabled false` applies without a restart. The
  wait holds no inference slot or engine route, Esc ends it, and a goal
  counts an attempt only once its retries have run out. An
  `ExecutionConfig` built without settings still retries nothing unless its
  new `retry` field says so. A build from before the table refuses a file
  that has it, so remove `[retry]` before rolling back.
- A goal whose model request fails transiently, such as a dropped connection
  or a 503 while the engine reloads, no longer blocks at once: the attempt
  counts as one without progress, so the goal waits 1 second, then 5, and
  blocks after the third such attempt in a row. An attempt that left a
  command running in the background waits for its exit first, uncharged.
  Its reason and `/goal status` then name the last model failure, and
  `quip goal SESSION_ID status` gives it as each work item's `last_failure`.
  A refused credential or an invalid request still blocks the goal at once.
- Settings that lack a required field, such as a stdio MCP server without
  `cwd`, now name it: ``invalid settings: `cwd` is required but missing``.
- A saved GPU choice none of whose GPUs can run the model, after a GPU was
  removed or changed mode, no longer keeps the daemon from starting: the
  engine stays stopped, the daemon logs why with the command that chooses
  every GPU, and `quip engine start` reports the same error until the choice
  names a usable GPU.
- Setup refuses llama.cpp weights whose blocks' GPU-resident bytes, KV-cache
  blocks or output layer differ from the tier's pinned layer layout, and
  refuses a GGUF header with a block tensor past its declared block count,
  as llama.cpp's loader does. When no quantization tier fits, its notice
  says whether waiting for busy GPU memory helps or the GPUs cannot hold the
  model, and which tier it installs without a capacity prediction.
- `quip-tools`: `ExtensionSession::run_command` takes a `dispatch` check, as
  `call_tool` does, which it runs before starting a process and again just
  before it writes the command, so a process started again for the command
  never receives it once the caller's access check fails. Callers pass
  `|| true` to keep the old behaviour.
- `quip mcp status NAME` prints a list of every server of that name, the
  global one and each project folder's, in place of a single server.
- `quip extension status NAME` prints a list of every extension of that name,
  the global one and each project folder's, in place of a single extension.
- The listing below the startup header is now a row that counts the loaded
  skills, prompts, extensions and context files, such as `Loaded 31 skills, 4
  prompts, 2 extensions, 3 context files`, and one row of counts for each
  diagnostic section, such as `2 skills have differing copies; first copies
  used` or `1 problem loading prompts`, and one for the project MCP servers
  and extensions that wait for a trust decision, so a long listing no longer
  pushes the header and logo off the screen. The last row ends with `· ctrl+o
  for details`. Ctrl+O lists every section in full, as before, from the top of
  the screen in an empty fullscreen chat, and names a skill or extension after
  its path when the path does not give the name. The header and listing start
  collapsed even with `expand_tool_output` on. With `quiet_startup` the count
  of what loaded stays hidden and the diagnostic rows still show. The status
  line's note of further extension problems names the key that shows them.
- In fullscreen, a click on any row of the collapsed startup listing expands
  it as Ctrl+O does, and a click on the expanded listing collapses it again. A
  drag across the rows still selects their text. The last collapsed row there
  ends with `· ctrl+o or click for details`, and the collapsed rows stop a
  column short of the edge, which the scrollbar takes; regular mode, which
  leaves the mouse to the terminal, keeps `· ctrl+o for details`. `/hotkeys`
  in fullscreen and the `quip-tui` README name the click.
- `[Skill warnings]` says plainly why a skill did not load. A link in a skill
  root whose target is gone shows `broken link: <target> does not exist;
  remove the link or restore its target`, in place of `skill filesystem
  operation failed (entity not found)`, and other filesystem errors say what
  could not be done, such as `could not list this folder: permission denied`.
  Frontmatter that is not valid YAML names the line of `SKILL.md` and the
  reason, with the usual fix, such as `invalid YAML frontmatter at line 3: a
  value contains ': '; quote the value`, in place of `invalid skill YAML
  frontmatter`, and never shows the text on that line. A `[` or `{` that never
  closes is reported on the line that opens it. Such a skill still does not
  load.
- `quip-tools`: frontmatter the YAML parser refuses is
  `SkillError::Frontmatter { line, reason }`, where it was
  `SkillError::Invalid`, and `SkillError::Io` reads `could not read the skill
  files: <reason>`.
- A skill or prompt template found again under a later root is no longer
  reported as a name collision when it is a copy of the one that loaded, such
  as a skill kept in both `~/.codex/skills` and `~/.claude/skills`: a template
  with the same bytes, or a skill with the same bytes, the same files beside
  its `SKILL.md` by path, kind and size, and the same plugin. A template file
  reached again through a link is skipped silently too, as a skill file
  already was. A copy that differs is still reported, and so is a project
  skill that a skill from outside the project keeps out in a folder no trust
  decision trusts, even a copy; the first copy is still the one used.
- At 80 columns the startup header's intro wraps between words, and a key
  hint that does not fit beside the logo is left out rather than cut off.
- `/reload` asks the daemon to reload the chat: it restarts the chat's MCP
  connections, unless a turn runs, and its extension processes, then lists
  its context files, templates, skills and extensions again and rebuilds the
  transcript. It refuses while a response streams or compaction runs, and
  reports a settings file the daemon cannot read and saved settings that wait
  for a daemon restart.
- `quip setup --import-legacy` is the new name of the setup flag that imports
  the legacy Qwen harness, and `quip migration export-original` the new name
  of the command that writes an imported session's original JSONL. Their JSON
  output renames the fields that named the harness's agent: `quip migration
  inventory` gives a session's own ID as `original_session_id`, a settings
  file's kind as `launcher` or `agent`, and an unreadable session as
  `invalid_session`; the import review names preferences `launcher.KEY` and
  `agent.KEY`; `quip migration rollback` reports `restored_previous_setup`;
  and `quip daemon status` shows a rollback in progress as
  `rolling_back_previous_setup`. `quip session import` names a version 3
  session file's format `v3_session`, and `quip migration` and
  `quip setup --import-legacy --review-import` show a source identity as
  `legacy:DIGEST`, or `file:DIGEST` for a file a client sent, which
  `quip migration branches` and `export-original` take as they take the
  stored form. Journals, export files and the daemon protocol are
  unchanged.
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
- The local protocol is now 13, for turns that wait while `settings.toml`
  cannot be read, for environment bindings, for the per-chat MCP view,
  `/reload`, project trust, skill commands and the resource listing, for the
  Claude and Codex effort choice and `/login`'s Recheck, for the Claude and
  Codex transports' one-time notices in turn previews, for each chat's saved
  tool selection, for the pause of an agent whose chat cannot run, for a
  turn that replaces a paused one, for system prompt sections stored as
  blobs, for reading only the messages after those a terminal shows, for
  reading the picker's chats 100 at a time, for finding the chat
  `quip continue` opens in one request and for keeping an explicit 1M
  window pinned even when the automatic size matches it. Run `quip restart`
  after updating if the client reports a version mismatch. Reopen terminals
  that still run an older build.
- The first environment refresh or directory override moves the journal to
  schema 17 and saves a backup of the previous schema. Earlier builds refuse
  the journal after that; roll back by restoring the backup.
- A system prompt section longer than 64 KiB, such as the custom prompt with
  long instruction files after it, is kept in the blob store and the chat's
  record holds its reference, so such a prompt no longer stops the turn with
  "the system prompt exceeds the journal record limit". An unchanged section
  is not written again. A turn whose prompt holds the text of a lost blob
  writes it again, for every chat that shares it. A blob that cannot be read
  or stored, such as a corrupt file, which is never overwritten, or a
  restored copy without mode 0600, blocks a turn that sends the section with
  `system section NAME is unavailable (blob SHA256 REASON)` until the file is
  removed or repaired, or the prompt changes. The first such section moves
  the journal to schema 19 and saves a backup of the previous schema.
  Earlier builds refuse the journal after that; roll back by restoring the
  backup. A JSONL export of a chat with such a section holds its reference,
  which builds with protocol 11 or earlier cannot read, so they refuse the
  file.
- The custom prompt may be up to 1 MiB instead of 64 KiB, and a global
  `SYSTEM.md` or `APPEND_SYSTEM.md` up to 1 MiB as well. A longer prompt is
  refused with its exact size, such as "The custom prompt is 1,048,577 bytes;
  the limit is 1,048,576 bytes (1 MiB).", by `quip settings`, `/settings`
  and the legacy settings import, which then writes nothing. In `/settings`,
  Enter on a prompt over 64 KiB opens it in the editor `external_editor`,
  `VISUAL` or `EDITOR` names, or shows it read-only with how to edit it when
  none is configured. A system prompt section stored as a blob may now be up
  to 4 MiB. Builds from before refuse a settings file with a prompt over
  64 KiB, so shorten it before rolling back. They also skip a `SYSTEM.md` or
  `APPEND_SYSTEM.md` over 64 KiB with a diagnostic and use the next
  candidate, or Quip's built-in instructions in place of a global
  `SYSTEM.md`, so shorten those files too.
  [Saved settings and user services](https://github.com/sam0x17/quip/blob/main/docs/development.md#saved-settings-and-user-services)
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
  question, the project trust question, the `/login` selector, the `/probe`
  window, the `/mcp` manager, the `/reload` box, the rename or delete dialog,
  a settings, model or permissions panel, or the tree, so Escape closes what
  is on screen instead of a search opened over it.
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
- Your own `!` and `!!` commands no longer check the agent permissions: you
  are the one running them.
- The transcript is decluttered. A successful tool call is one collapsed row,
  such as `Edited src/x.py (+3 -1)` or `Ran <cmd> (13 lines) · exit 1`, and
  consecutive calls share a row that counts them, such as `Read 3 files, ran
  2 commands`. Agent tools and agent mail have rows in words instead of JSON.
  Ctrl+O shows or hides every call's box, and in fullscreen a click shows or
  hides one item; Alt+O does the same from the keyboard. Thinking is hidden by
  default, and Ctrl+T shows or hides it. The `full` transcript preset in
  `/settings` and the `[appearance.collapse]` switches bring back the tool
  boxes.
- A chat may sit at most 17 levels deep, root included, as deep as the
  deepest agent tree. `quip session new --parent` on a chat 17 levels deep
  exits 1 with `quip: InvalidRequest: invalid operation: chats nest at most 17
  levels deep, counting the root chat`; before, chats could nest without
  limit.
- Without `--tui-mode`, a terminal chat starts in `[ui] tui_mode`, fullscreen
  unless the settings say `regular`. The flag never changes the setting.
- Earlier builds refuse a settings file whose `[thinking].default` is
  `minimal`, `medium` or `max`, and ignore
  `[goals] resume_after_restart = false` and `[images] block_images = true`.
  Before rolling back, set another default level, pause the goals that
  should stay stopped, and continue only chats whose images may reach the
  model.
- Text Quip shows names a file in the compatible agent directory, the legacy
  project directory or the legacy harness's directories by that directory's
  label and the path inside it, such as
  `legacy project directory/prompts/review.md` or
  `earlier install/settings.json`: the startup listing and its diagnostics,
  the trust scan's notes, `quip migration inventory` and the setup import
  review. The inventory's JSON gives each model's `directory` in place of
  `canonical_directory`, and its `runtime` is the label.
  [Directory labels](https://github.com/sam0x17/quip/blob/main/docs/development.md#directory-labels)
- On Linux, Quip asks llama.cpp for every layer on the GPU with its fit logic
  off, so a model and context that do not fit fail to load instead of
  quietly moving tensors to the CPU and running slower.
  `[capacity] allow_partial_offload` brings the spill back for those who
  want it.
- An unmeasured Mac's automatic context drops from the model's 1,048,576
  tokens, which a 128 GiB Mac cannot hold, to a conservative 262,144 tokens
  with 128 GiB of unified memory or more and 131,072 below. It stays there
  until `quip probe` measures the Mac, and a chat above it compacts at its
  next turn. To get a larger context back, run `quip probe` (or `/probe` in a
  chat; about 8 minutes, usually under 20, at most 45): the managed engine
  then uses the largest context that held. Under the default
  `[capacity] auto_probe = "prompt"`, doctor, `quip status`, the update notice
  and a terminal banner offer the probe; nothing runs without you. A
  `context_tokens` pin keeps its value. The banner reads `Capacity not
  measured: conservative 262,144-token context. /probe measures it (about 8
  min).`, one row at 120 columns and two at 80, so the startup header and
  logo stay on an 80x24 screen. A terminal chat that finds its daemon
  restarted at a conservative ceiling, as after an automatic update, says
  once, in one row at 120 columns and two at 80, that a longer chat compacts
  at its next turn; at startup it says so only for a chat already past its
  compaction point.
- Model requests differ from 0.1.0 by default, since
  `untrusted_content = "mark"` is the default: the system prompt gains the
  `untrusted_data` section, data arrives inside delimiters, chat-template
  control tokens such as `<|im_end|>` in text sent to a Qwen backend gain a
  zero-width space, which the arguments of the tool calls such a request
  returns lose again before the tool runs, and a project instruction file
  cannot close its own `</project_instructions>` tag. A delegated agent's
  `untrusted_data` section ends by telling it that its parent cannot
  authorize the actions that need the user's own request.
  `untrusted_content = "off"` under `[security]` restores the 0.1.0
  requests, from the next request of a running turn.
  [Prompt-injection defenses](https://github.com/sam0x17/quip/blob/main/docs/development.md#prompt-injection-defenses)

### Removed

- The `/qwen-settings` alias of `/settings`, and the other `-settings` alias,
  which opened `/appearance` in 0.1.0. Both now say `Unknown command`. Use
  `/settings`, which also holds the rows that save at once, or `/appearance`.

### Fixed

- Resuming after several compactions checks for your next message even
  when permissions changed before or after the last recap. In one-at-a-time
  mode, mail that arrives after compaction leaves the second question
  queued until the first gets a response.

- Quip can ask for a shorter recap to preserve the next step of an
  unfinished task. It also protects standing instructions after work finishes.

- In Settings, you can paste a model name into the Thinking per model
  filter. Changing the filter clears click targets from the previous list.

- The Mac memory probe accepts a full quiet interval when readings fall
  between clock ticks. It checks the peak memory used during a model load
  before retrying after a low-memory warning.

- The working status and queue now agree on when Esc will interrupt
  the current response and send a queued message immediately. When
  shortcuts overlap, the hints show which keys can interrupt or detach.

- Fullscreen performance traces now include image writes and the final
  terminal flush. Failed writes no longer count as completed frames.

- A job notice or reply reminder no longer pushes an unanswered screenshot
  into a text summary. In one-at-a-time steering mode, observer notes and
  incoming mail no longer let the next message through before the first
  gets a response.

- Quip checks for new messages after waiting for a busy model,
  preparing a request or compacting history. A message sent during
  those waits can now reach the agent before it takes another step.
  Quip also checks when resuming from a checkpoint or after a tool
  whose earlier questions already received replies. Explicit follow-ups
  still wait for the end of the turn.

- Linux clients in a PID namespace can stay connected when the kernel
  cannot identify their process group. In that case Ctrl+Z suspends only
  the client. User-only actions still require a verified client.

- On a Mac, the concurrency check now counts swap growth during model
  loading. Quip keeps the previous limits if a required memory reading
  is missing or the engine reports other requests during the model
  inventory checks.

- If you press Enter before `/compact` finishes, Quip keeps your draft
  and reminds you to send it again when the chat is ready.

- Mac updates recognize both official oMLX 0.8.5 installation receipts.
  Earlier installs keep their working Python launcher and capacity
  measurements instead of failing to start with the 0.8.9 launcher.

- On macOS, an interrupted queued update keeps its original approval and
  launcher until activation or rollback finishes. Run `quip update --wait`
  to resume it before selecting another build.

- On macOS, an interrupted rollback can resume when the previous daemon
  failed to start. A failed restart now appears in the update notice.
  `quip connect` identifies the affected host and keeps the local client
  version visible when space permits.

- In fullscreen, completion times on earlier pages no longer trigger
  routine redraws while you read the latest messages. Scrolling back
  shows the current times.
- Secret checks skip a large pattern when its required prefix is absent.
  This saves memory between turns while preserving the same redaction rules.
- When a model stops partway through a reply and Quip requests compaction
  or schedules a memory retry, the chat shows an expandable notice. If
  recovery fails, the final error stays visible.
- On Mac, a probe that loses a race with another capacity change leaves
  the saved checks for simultaneous requests intact.
- Quip keeps the original Markdown when a character is too wide to display
  in a narrow column. Selecting the replacement cell copies that character.
- Skill discovery now accepts all 1,024 disabled names allowed in settings.
  Previously, saving more than 512 could prevent discovery on the next turn.
- Observer keeps pending work and rules intact across issue numbers,
  indented examples and nested Markdown headings in `MEMORY.md`.
- Quip reuses the layout of the update box while you type. The dismiss
  button follows the box as the editor grows.
- Quip checks the surrounding user message before treating a line as a
  cancellation or standing instruction during compaction and memory review.
  This protects open work when you paste an example from another chat.
- Observer can review an edit to `MEMORY.md` made in the same step as a
  successful `agent_wait`. The parent stays asleep until its next wake.
- When the provider confirms a review hit its output limit, Quip discards
  the partial reply and frees the slot for queued work. A broken connection
  still requires the worker to finish draining.
- Observer can flag missed work again when a queued follow-up starts.
  A memory edit no longer displaces a progress or final review. Failed
  reviews wait for the next edit. If your message interrupts a review,
  the parent gets your message before Observer retries.
- On reconnect, Quip keeps `/goal clear` in the editor until it can identify
  the goal. Check the target and press Enter again. A clear entered while
  submitting a goal follows the receipt even if the goal has already started.
- Connecting with an external model or a disabled local engine skips an
  extra status request and clears any previous slot information.
- `/goal clear` keeps targeting the waiting goal as it starts, even
  when the chat still shows a previous cancellation. Closing the
  terminal now warns you about unsent or unconfirmed goal changes.
- In a one-column editor, clicking any row of a wrapped tab now places
  the cursor before the tab.
- On macOS, recovery after an interrupted probe waits up to a second for
  oMLX to release the engine lock. If the lock stays held, Quip preserves
  the probe files and reports that recovery could not finish.
- Reconnecting to a running chat keeps the same media setup tool in the
  prompt. The engine can reuse cached history across the reconnect.
  Installation still requires approval in the terminal.
- Compaction can retry a long recap before it displaces earlier open tasks.
  A nested example can no longer close another task, and an explicit
  cancellation of a task named `x` can precede a Markdown checklist.

- A full section of standing instructions no longer hides pending work
  after compaction. Indented examples in the pending list cannot mark
  a task complete. Quip also looks for notes on the earliest open task
  when choosing a memory preview.
- When quoting earlier messages, Quip favors the first short request after a
  large paste. A pending task with an oversized status can keep its
  name without bringing back instructions the update replaced.
- When space runs short during compaction, Quip can keep a task’s key
  and point the agent to chat history. Repeated pending lists keep
  distinct open tasks. A confirmed cancellation still takes effect
  when its explanation would exceed the summary limit.
- Quip asks agents using its default prompt to resume earlier requests
  after follow-ups. Compaction keeps saved tasks separate from Markdown
  checklists and preserves progress bullets after structured lists.
- The terminal skips a second keyboard check when a redraw is already due
  and the first check found no input.
- Automatic footer counts can omit per-model rows over the local connection
  or SSH. Explicit `/statistics` reports still include every group.

- Compaction asks for every unfinished request, including earlier work
  when a follow-up finishes first. Quip carries pending entries forward
  when later summaries omit them and space permits.
- Long chat memory previews can show matching lines from beyond the opening
  of `MEMORY.md`. Quip uses the current conversation to find them locally
  and keeps the same preview budget after compaction.
- When the latest recorded `MEMORY.md` edit returned an error, Quip can
  flag it separately from earlier successes after compaction. It asks the
  model to verify each requested change, including the index. Shell exit
  codes alone cannot confirm that a note was saved.
- When a turn resumes after compaction, Quip separates confirmed changes
  to `MEMORY.md` from changes to other files. It reminds the model to
  check the actual files, commits and pushes before claiming success.
- A local scheduler can use `quip deliver --scheduled-wake` to reach
  a chat during a long shell command. The command keeps running in the
  background. This requires support from the scheduling service.
- Shell guidance now covers zsh expansion of words starting with `=`.
- Markdown wrapping uses less temporary storage for prose. Copying
  still returns the original Markdown.

- While a turn, shell command or compaction is running, the rotating Q
  uses the same screen updates as the work indicator. It still turns
  when only a child agent is active.
- The idle memory benchmark recognizes a long `/session` report even
  when the heading scrolls off the screen.

- A memory review now uses the parent chat’s selected external model,
  context window and image costs when it saves the final summary.
  Switching models during a review keeps new messages in context.
- Text-only models can keep chatting after showing an image. Quip keeps
  the preview in the chat and tells the model it was saved.
- After compaction, the footer waits for a new context count before
  displaying a percentage. Reconnecting keeps the old reading hidden.

- If a Mac capacity probe fails before starting oMLX, the previous engine
  can reclaim its lock immediately. After launch Quip tracks the process
  through startup and cancellation. If Quip cannot confirm shutdown, it
  keeps the previous limits and lets you retry with `quip engine stop`.
- Copying a long reply from its preview preserves nonbreaking spaces on
  otherwise blank lines.
- A Linux capacity probe waits for its router and workers to exit before
  saving limits or launching another model. If shutdown fails, Quip keeps
  the previous limits and explains how to retry.
- Mac and Linux probes stop if they cannot save a change to the active
  engine in the recovery file. Cancelling a Linux probe while it waits
  for GPU admission also prevents the pending launch.
- Closing the terminal during a paste can no longer leave the foreground
  input reader stuck trying to finish that paste.
- Quip keeps a Linux model slot reserved if the worker reports its
  state as a list of values without field names. A later valid status
  can release it once the request has finished.
- A follow-up sent as the previous turn finishes now shows a wait
  while Quip retries the same prompt on the existing connection.
- Apple Terminal and iTerm2 use the same dotted Qs as Ghostty in the
  wide header and beside the editor. Their context bar stays continuous.
- After a reconnect, the footer can show `tok/s` from recent matching
  replies. Speed takes priority over the longer model name and idle timer.
- A lower probe result sets Auto. The Context picker still offers larger
  windows that fit the managed Mac engine or shared Linux cache.
- On Mac, `quip probe` uses memory peaks to guide retries after a miss.
  It narrows the gap in 4,096-token steps and reports untested sizes if
  time runs out. Predicted windows no longer appear as measured.
- When a message arrives as a chat starts waiting for a child or an
  answer, repeating the same wait now keeps the original deadline
  and lets the chat go idle again.
- Quip tells you when a full client queue prevented a send and leaves
  the draft in the editor for you to retry.
- Double Ctrl+C keeps its five-second exit deadline even when the
  local command queue is full. Press Ctrl+C again to detach immediately.
- Quip checks the saved Mac plan and its measurement together before
  publishing the result. A concurrent save can require another check.
- A failed background chat refresh keeps the current send pending
  until Quip receives its own reply.
- A slow redraw no longer turns buffered terminal color replies into
  draft text or an external editor shortcut.
- Linux probes reject a worker change during warmup and discard memory
  readings from a replacement process.
- In `/settings` on a Mac, choose **Check saved plan** to measure the
  current request count and context together. Quip checks that the
  measured plan still matches your settings before applying it.
- Cancelling a hardware probe targets the run you saw. If it has ended,
  review the next one with `/probe status` before cancelling it.
- If you press Enter before a saved chat opens, the editor keeps your
  draft and shows how to send it once the chat opens.
- Linux capacity probes check each card’s memory limit during loading,
  warmup and recall. A sample above the limit rules out that size even
  when the card still has plenty of free memory.

- Press Enter while the parent answers an agent’s question. Your message
  starts a normal turn after that reply, even if a child is still writing.
  Pressing Esc during the reply keeps the
  message in the regular queue without starting a separate turn.

- Child context choices now reflect the saved prompt and context settings
  even when the engine has been running since before the last change.
  If Auto is too small, Quip shows which larger windows can still work.
- Agent capacity hints use the selected model’s own token count and
  context limit. When a queued request has priority or the engine is
  waiting to confirm that a slot is free, Quip keeps the total agent
  limit visible and leaves immediate capacity unknown.
- Linux probes check for competing GPU jobs and low system memory again
  when they identify the loaded worker. If the check fails, Quip keeps
  your previous limits.
- On a single GPU, shared workers now reserve system memory for graph
  inputs as well as checkpoints before loading a model.

- `/changelog` shows your installed build beside the latest changes at
  the bottom of the transcript. Scroll up to read previous updates.

- During a Mac probe of simultaneous requests, Quip checks the lowest
  reported memory limit against the highest usage it observed. A brief
  drop can now stop the probe and preserve your previous limits.

- You can talk to a parent chat while its child writes in the same checkout.
  Quip tells the parent who holds the advisory write lock and leaves the
  decision to edit or use a separate worktree to the parent.
- A pending send stays visible until confirmation. Double Ctrl+C waits
  up to five seconds for a stop confirmation and warns if the outcome is
  unknown. Another Ctrl+C detaches immediately during that wait.
- Copying a narrow live reply keeps real spaces on otherwise blank lines
  and preserves tabs after wide characters.
- The Mac capacity evaluator now compares two and four simultaneous
  requests at their measured sizes, including the same headroom used
  when admitting each request.
- Copying Markdown preserves complete blocks beside clipped or very wide
  text. Plain previews and saved messages retain tabs and hard line breaks.
- Copying Markdown preserves nested code fences, empty table rows and
  alignment markers, even when a paragraph follows. Partial selections keep
  spaces in wrapped inline code and the original spelling of link entities.
  A literal replacement character no longer drops formatting from the message.
- Mac capacity estimates for an explicit child split respect the context
  and slot limits of copies that can serve child agents, even when each
  copy can handle only one request at a time.
- Paused agents release their slots when their turns settle. Old pauses
  no longer prevent starting a new agent or a memory review.
- Separators distinguish the F9 offer, prompt and choices from the chat.
- Closing a remote chat and checking its background jobs both show the
  `quip connect` command for the current chat and SSH destination.
- A timer can reach its reminder behind a full page of messages, even
  after a restart. Quiet copies of messages to agents no longer split a
  short watch across unnecessary replies.
- The monitor countdown stays visible on narrow screens with several jobs.
  `quip status` keeps active timers visible when other chats are archived
  or their timers are on inactive branches.
- `/goal clear` removes the canceled goal from the footer and chat picker,
  even after you reconnect. You can still find it in `/goal list`.
- An ordinary Linux update keeps the daemon enabled during shutdown. If
  the computer restarts mid-update, Quip checks which build systemd
  launched and recovers it. A deliberate stop still survives a reboot.
- After a reboot, a chat can use a replacement OpenSSH agent socket in
  the same private directory. If several match, refresh from the shell
  where SSH works with `quip session refresh-env CHAT_ID`.
- SSH warnings show the destination instead of a timeout or port option.
- A new prompt replacing a blocked or interrupted turn includes pending messages
  first. Each message keeps its own place in the conversation.
- When a llama.cpp model stalls during startup and its worker won't
  unload, Quip explains how to recover. The turn stays available for
  `/run-resume` and keeps its queued messages.
- The model picker and settings now explain which chats follow the default.
  Chats with their own model keep it. Setup commands include the selected
  state and config directories when they differ from the defaults.
- A waiting automatic update gets a chance to restart Quip before the
  next scheduled goal or agent turn. Active turns and background jobs
  still finish first. A failed shutdown check keeps its reason for
  diagnosis.
- Running `quip update --wait` inside a chat on the same daemon now
  explains how to update from a separate terminal. This also covers a
  plain update that would wait for an existing installer or the chat
  itself to finish.

- During long turns, the automatic updater continues checking for new
  revisions every five minutes. A failed refresh leaves the queued build
  available. Quip waits for a busy daemon without repeatedly requesting
  shutdown.
- Recalling `/goal`, `/goal list` or `/goal help` from history restores
  the draft you were editing after the command runs.
- Launch and wait rows now show the name Quip assigned to a side agent,
  including when you reopen a chat.
- Recalling `/resume` from history and cancelling the picker restores the
  unfinished draft, including its attachments and any queued message edit.
- On resume, the footer waits for the chat's own model, effort and context
  size. Quip retries a busy model lookup in the background.
- Startup help wraps on narrow terminals. The first prompt uses one less
  blank line, keeping more of the conversation visible.
- During a required update, Enter keeps your draft editable until the
  chat reopens. Unsent edits displaced by newer typing stay available
  through Up across repeated updates, including their attachments.
- After the model server clears its prompt cache, Quip again gives
  parent chats the slots the server is least likely to clear first.
- Capacity estimates for a Q8 cache stay provisional until the exact
  layout passes its recall check and has measured rates for every
  supported number of simultaneous requests.
- On Mac, `/settings` shows how many requests share a copy and the
  context per request in a saved plan. Quip asks before removing the
  plan to use Automatic, separate copies or SSD-backed embeddings.
- The context picker now saves the size it shows after a refresh or a
  switch from a dedicated 1M window to a smaller local model. On a Mac,
  manual limits respect the available memory estimate until measured.
- If another terminal deletes a remote chat while you browse history,
  F7 copies your unfinished draft, including an edited queued message.
- The background terminal hint and `/ps` now explain that `/close` leaves
  saved work running and `/stop` ends all background jobs in this chat.
  The footer shows when a queued update is waiting for this chat's jobs.
- `quip models verify` checks optional models removed with `--keep-files`
  without restoring them. Specify a model ID to register it again.
- Withdrawing an unanswered install request no longer risks cancelling
  another terminal’s download of the same model. If the service stops
  listing a job, Quip clears its progress and controls.
- On macOS, `quip start` can wait for a login launch to finish checking
  copied models. Ctrl+C cancels this wait during setup and package updates.
- After a move to a new Mac, Quip can automatically verify copied oMLX
  models against their pinned hashes at startup and refresh stale receipts
  without downloading the weights again.
- On macOS, Quip retries brief launchd transitions before reporting a
  service error. A scheduled restart can show the previous exit code
  and the path to the startup log. When an update finds stale oMLX
  verification data it names the command to recheck that model.
- In **GPU Allocation**, press Space to remove a saved GPU that can no
  longer run the model. Quip keeps the other cards’ limits.
- If you hide a model installation before the service replies, Quip
  reports the outcome even when the first reply is the final result.

- After another program frees GPU memory, an idle llama.cpp worker can
  regain a larger context window even when its slot count stays the same.
- In `/settings` under **Context policy**, set how much history to bring
  back after compaction. The default target is one eighth of the window.
  The last three tool calls share a separate limit within that target.
  Older results remain available through `read_history`.
- When earlier messages compete for space in a checkpoint, Quip favors
  a concise opening request and short corrections over large pastes.
- Quip can summarize several saved reasoning blocks together when
  they fit, reducing the number of model requests during compaction.
- Automatic compaction shows how much history Quip has summarized.
  Its timer keeps counting when a summary waits for a model slot.
- A retry can compact the prompt again if a new queued message or agent
  update pushes it over the context limit. Retry limits still apply.
- The Context policy header follows the **Automatic compaction** checkbox,
  including when a failed save restores the previous setting.
- When switching to a Claude or Codex model in `/model`, the effort
  selector now shows the saved level that Enter will apply.

- If another program takes a GPU after Quip starts a small chat on a
  different card, other small chats can keep using the available card.
  Chats that need both GPUs keep their place in line.
- A forced engine restart interrupts queued requests even when Quip is
  checking GPU availability. New requests can use the replacement engine.
- Pasting into the `/probe` dialog no longer changes the hidden draft or
  attaches files to it. The probe banner shows a dismiss shortcut only
  when pressing that key will dismiss it.

- If you change local Qwen thinking limits while Quip is checking a
  llama.cpp worker, the waiting request uses the new limits. Once sent,
  a request keeps its settings for the rest of that response.
- When no tools are available, the built-in prompt asks for a direct
  answer and tells the model to avoid simulating tool calls.
- On supported Linux GPUs, `quip probe --plan` shows how many 256K and
  128K chats can share one model copy under the current VRAM limits.
  The estimate uses the same calculation as GPU Allocation in `/model`.
- When an answer or a child report arrives before the current turn
  ends, the agent can read it and set another wait in the same turn.
  Previously, Quip could reject the new wait even after the first
  one had ended.
- Both steps of the model picker hide shortcuts that a global key
  binding already uses.
- After compaction, Quip shows both the local ID for rereading an
  external message and the ID for replying through the original service.
  This lets a chat retrieve a Gent request without guessing which ID to use.
- When you use a keyboard shortcut to fork or navigate a chat, Quip
  preserves any unsent edit and its attachments in the original chat.
  Messages restored from history stay literal, even when they start
  with a command prefix. After a pause, the Ctrl+D hint returns when
  the editor is empty and there are no staged files.
- Cancelling manual compaction stops a pending token count. If you
  change how Quip marks untrusted data during compaction, Quip rebuilds
  the summary input before sending the next chunk. On Mac, Quip checks
  for settings changes after waiting for the previous cache write.

- Pausing a child during compaction now stops a pending summary
  request and leaves the last committed history intact. If you turn
  on Block images while a reply is waiting for memory, Quip rebuilds
  the request with text placeholders before sending it. Changes to
  untrusted data marking during token counting also take effect
  before the next reply.
- The model picker now checks custom key bindings before displaying
  shortcuts for context, reasoning level, confirmation and the GPU
  tab. If Cancel owns Home, for example, the hint no longer offers
  Home to reset the context.
- Mac capacity calculations check explicit child windows against each
  eligible model and the combined memory cost. Existing fixed layouts
  keep their measured limits. The shared request queue can account
  for a larger summary after counting and release cancelled waiters.
  Variable Mac layouts still need hardware validation before use.

- The context slider, confirmation and footer now show the same
  window size. On narrow terminals, `/model` keeps the apply and
  back shortcuts visible by shortening less important hints.
- Mac capacity accounting now keeps memory reserved for a pending
  cache write or cancellation when a multi-row backend admits only
  one request. Rust callers constructing `engine::pool::MacCopy`
  must set `staged_sequences` to the row count configured for that
  copy, even when `sequences` limits it to fewer active requests.

- On Macs with a fixed plan for simultaneous requests, `quip probe`
  checks that visible replies overlap. Reasoning and delayed stream
  endings can no longer make sequential replies look concurrent. Plans
  with 128K or 256K windows also test one long request alongside 64K
  requests. Existing validated plans keep their window limits.

- Claude agents can use browser tools whose descriptions contain an
  ellipsis or other text that Claude Code normalizes. Quip reruns its
  local checks after a previous tool-only failure and continues to block
  unexpected changes.
- Claude gateway retries for a temporary service failure now wait 5 and
  10 seconds by default, within the configured retry limits.
- The live `quip status` dashboard shows model jobs below the chat list.
  A slow job or capacity query no longer hides later fields in the JSON
  snapshot when the same daemon is still available.
- Chat and summary requests carry the host’s local time, clock format
  and offset. Compaction can
  preserve a dated Git snapshot alongside recent actions verified against
  this chat’s tool records.
- Shell calls finish promptly when a background process inherits their
  output pipes. The shell tool explains zsh glob handling and how to run
  terminal captures with a deadline.
- Enter immediately after reconnecting can steer a goal between attempts.
  A prompt stays pending across an update while Quip checks the goal.

- A chat can continue when a shell command finishes but its output
  attachment cannot be saved. Quip keeps the exit code and preview and
  reports the missing attachment.
- Background jobs filter known credentials from output previews and exit
  notices. After a restart, captured output stays in a separate attachment.
  Quip reports incomplete captures, recovers jobs beyond the first 256 and
  honors pauses recorded before a command moves to the background.
- Reopening a large chat shows the newest messages while Quip counts
  older messages and other branches in the background. Other chats can
  read and write between pages of that count. The `/session` command
  also leaves the chat available for input and interrupts.
- The footer and session RPC count cached prompt tokens once when
  reporting context use, including when you switch model providers.

- On a Mac with simultaneous requests enabled, Quip can retry a
  request alone after memory pressure. It can resume an interrupted
  summary at the last verified chunk.
- When the model list loads slowly, editing effort or context in
  `/model` keeps the selected model.
- If the journal fills up during recovery, startup tells you to free
  space and retry. A restart with a missing or empty journal protects
  saved chat environments.

- Mac probes check the fallback size again if the number of loaded
  instances changes. They reuse calibrations only at the matching count
  and stop showing the last prompt's progress while the engine shuts down.
- On Mac, a capacity probe that runs out of time during a memory abort
  or an optional SSD test keeps the previous limits if it has no validated
  result. A calibration alone can no longer replace them after the deadline.
- The Codex pipe now gives Codex a minute to report a connection failure
  during calibration. Versions 0.177.3 and 0.177.4 passed the offline
  checks. Longer checks show `Checking Codex compatibility`.
- Detached jobs wait for their output helper to finish writing. Engine and
  provider starts share the lock that prevents other processes from
  inheriting a tool's output pipe on macOS.
- The picker in `quip resume`, `-r` and `/resume` reads up to 100 chat
  summaries per request. The daemon reuses prepared queries and skips
  mail badge calculations for chats with no incoming mail or mail-started
  turns. It still lets other clients run between chats.
  [Performance fixes](https://github.com/sam0x17/quip/blob/main/docs/development.md#performance-fixes)
- `quip continue` and `-c` ask the daemon for the directory's newest chat in
  one request, where they read the chat list 100 chats at a time, newest
  first, until a chat stored there turned up.
  [Performance fixes](https://github.com/sam0x17/quip/blob/main/docs/development.md#performance-fixes)
- A terminal following a chat reads only the messages added since its last
  read and prepares only those for display, where every new reply, tool
  result or other message made it read and prepare the chat's whole newest
  page of up to 100 messages again. A branch switch and `/latest` still read
  the whole page.
  [Performance fixes](https://github.com/sam0x17/quip/blob/main/docs/development.md#performance-fixes)
- The footer's `↑`, `↓`, `R` and `W` count the whole chat, every branch and
  the history above the newest page included, from the same totals as
  `/session`, and the first frame that shows a chat already has them. Before,
  they counted only the messages this terminal had read on the active branch
  since the chat opened, so a long chat started from its newest page, another
  branch started again from that branch's page, and abandoned branches never
  counted. `↑` now leaves out the cached part of the prompt, which `R` and `W`
  show, where it counted the whole prompt for replies from local models.
  `/session` and `quip rpc`'s session statistics count the whole prompt of
  Claude and Codex replies, their cache included, where they counted only the
  larger of their input and their cache. Replies
  that arrive afterwards are added as they are read; when more arrive at once
  than one page holds, the chat is counted again. When the daemon cannot
  count a chat, the footer counts the messages read, as before.
  [Performance fixes](https://github.com/sam0x17/quip/blob/main/docs/development.md#performance-fixes)
- The footer shows `(detached)` after the directory when the chat's repository
  has a detached `HEAD`, where it showed no branch, and a chat whose directory
  is gone shows the branch of the repository around it. The terminal reads the
  branch from the repository's `.git` and `HEAD` files instead of running
  `git` each time a chat opens, which took about 7 ms on a Mac; only a
  reftable repository, whose `HEAD` names no branch, still asks `git`.
  [Performance fixes](https://github.com/sam0x17/quip/blob/main/docs/development.md#performance-fixes)
- A key or a paste shows on screen at once, also while a turn streams or a
  shell runs, where it waited up to 33 ms for the terminal's next draw tick.
  Other changes, such as streamed text and a chat that opens, are drawn at
  most every 16 ms instead of on that tick, and spinners still turn on a
  33 ms tick while work is under way. Keys typed or pasted together, as
  one read of the terminal returns them, share one frame drawn after the
  last of them.
  [Performance fixes](https://github.com/sam0x17/quip/blob/main/docs/development.md#performance-fixes)
- Each frame reaches the terminal as one synchronized update (`ESC[?2026h`
  … `ESC[?2026l`), in fullscreen and in the regular layout, so a terminal
  that supports synchronized output never shows a frame half drawn; other
  terminals ignore the two sequences. Before, only a full reprint of the
  regular layout was synchronized. A frame cut short by a crash or a failed
  write still ends its update, and restoring the terminal on exit or
  suspend ends any update first, so such a terminal never keeps waiting
  for a frame's end with the restored screen hidden.
- A chat open while Quip updates or restarts the daemon no longer shows a
  bare `No such file or directory (os error 2)`. It shows `Updating Quip to
  1e0240e8… (12s)`, `Restarting the daemon…` or `Starting the daemon…` while
  the user service works, keeps trying until a daemon answers, and sends a
  waiting prompt to it with the same command ID, so it runs once. After two
  and a half minutes the row turns red and says what to check. Reads the
  chat makes meanwhile say nothing, and requests the user makes say to try
  again when the daemon is back. Print mode waits too, also when it starts
  during the update, and follows an accepted turn on the new daemon. A
  launch with `--model` or `--models`, which lists the daemon's models
  first, waits the same way, and so does the chat that `--session` or
  `--fork` opens, whose import or copy goes again to the next daemon when
  the old one refused it while draining. Ctrl-C ends a terminal launch's
  wait with exit 130. A terminal whose daemon came back newer says to
  reopen the chat with `quip resume <id>` instead of a version mismatch, and
  errors that remain name the daemon socket and what failed.
- A turn whose model does not fit in the memory free now, as oMLX answers
  with 507 while a build holds memory, waits and retries with `Waiting for
  memory: the model needs 60.68GB, and 35.73GB is available` instead of
  compacting the chat and blocking with `executor invariant: summary
  capacity retry exhausted`. When the retries run out it blocks with
  oMLX's sentence.
  [Updates, restarts and queued turns](https://github.com/sam0x17/quip/blob/main/docs/development.md#updates-restarts-and-queued-turns)
- At the shipped 32,768-token context with the Lightpanda browser on, a long
  turn compacts instead of blocking with "fixed prompt, tool and image costs
  leave no room for a summary". Quip charged the system prompt and tool
  schemas 1.125 tokens per byte, about 30,800 tokens, above the 24,576-token
  compaction trigger, where the Qwen4 tokenizer counts about 7,300. They are
  now estimated at two tokens per five bytes. With a `tokenizer_endpoint`,
  the backend's tokenizer counts them before a turn's first request when the
  estimate is above 32,768 tokens or leaves the chat's context ceiling no
  room, and before a turn or `/compact` compacts. The daemon keeps up to 32
  counts in memory until it stops, each for one prompt and tool set, model,
  request protocol, reasoning setting and output limit, and does not retry a
  failed count for a minute. A context too small for them stops the turn
  before calling the model and names the context that fits, the browser's
  share and the tokenizer setting.
  [Development chats](https://github.com/sam0x17/quip/blob/main/docs/development.md#development-chats)
- `quip session import` into a 32,768-token chat now has about 12,500 usable
  tokens. It had about 5,300, below the 8,192 an import needs, so every import
  was refused.
- `quip setup` no longer refuses a change between two large settings
  documents: the record it keeps until the change finishes may now be four
  times the settings document limit plus 512 KiB. Earlier builds refuse a
  record over 512 KiB, so finish or undo an interrupted setup before rolling
  back.
- A settings save, or a step of a Quip update, could keep its lock for a
  moment after it finished if Quip was starting another process at the time.
  A `quip setup` or update right after it could then fail, saying that another
  operation held the settings lock or that another process was staging or
  applying a Quip update. Quip now unlocks these files before closing them.
- Agent mail names messages by the last eight characters of their IDs, as the
  terminal does, in the mail the model reads and in Quip's refusals and
  notices, such as "Not waiting: answer question 3c4d5e6f from Builder first".
  It used the first eight, which are the time an ID was made, so two
  questions, or a question and the asking agent's chat, made within about a
  minute of each other showed the same eight characters. Mail staged by
  earlier builds keeps its text. In the terminal, a chat or agent without a
  name is also shown by the last eight characters of its ID.
  [Agent mail](https://github.com/sam0x17/quip/blob/main/docs/development.md#coordinated-agents-and-agent-mail)
- Creating a chat, or importing one, saves the environment with one write.
  It made a system call for every few bytes of it, and on a busy machine a
  few kilobytes of environment took seconds to save.
- An `edit` with a long patch writes the patch's spill file through a buffer.
  A patch of a few thousand lines made tens of thousands of system calls, and
  on a busy machine the edit took several seconds.
- On a busy machine, a `bash` call stopped at its timeout or output limit
  could report `outcome_unknown: true` and advise reconciling its effects
  although its process group had stopped and all its output had arrived.
  This had two causes, and the next entry describes the other. Quip gives
  the stopped command's output pipes a quarter of a second to end, and when
  it ran late it could stop waiting for pipes that had already ended. It now
  reads them once more, without waiting, before deciding that another
  process still holds them.
- On macOS, a `bash` command could keep another `bash` call's output pipe
  open. A new pipe there is not closed on `exec` until a moment after it is
  made, and a command that another call started in that moment inherited the
  pipe and kept it until it exited. The call that made the pipe, once stopped
  at its timeout or output limit, then reported `outcome_unknown: true`
  although its process group had stopped, and a call that finished could wait
  for the other command to exit, up to its own timeout. Quip's tools no
  longer make a pipe while they start a process, for `bash` commands, job
  spoolers, Git, MCP servers, extensions and the Lightpanda browser. A
  process that other parts of Quip start, such as a model engine, can still
  inherit a pipe in that moment. Linux makes a pipe that closes on `exec` in
  one step.
- `quip goal SESSION_ID pause` and `quip goal SESSION_ID cancel`, and the
  terminal's `/goal pause` and `/goal cancel`, no longer fail with
  "conflict: goal changed; refresh its status and retry" when the goal starts
  or ends an attempt between their own status read and their request. They
  read the goal again and send the pause or cancel to the same goal at its
  new revision, up to four more times. Other goal commands still refuse a
  goal that changed.
- A turn that blocks with no saved reply to say why, such as one whose
  system prompt and tools the context cannot hold, shows the run's reason as
  an `Error:` line below the message instead of nothing; only `quip run
  list` gave it. A failed reply keeps its own `Error:` line alone, and a run
  that ends because the engine stopped adds none.
  [Terminal controls](https://github.com/sam0x17/quip/blob/main/docs/development.md#terminal-controls)

## [0.1.0] - 2026-12-10

The first release on crates.io, published to reserve the crate names. It is a
pre-release of the current build;
[implementation progress](https://github.com/sam0x17/quip/blob/main/docs/progress.md)
records what has been verified and which release gates remain open.

### Added

- The `quip` command, installed by `quip-cli`: a terminal chat,
  `quip resume` and `quip continue`, ephemeral chats, and
  `--print` and `--json` for scripts.
- A daemon that owns every session in a SQLite journal. Accepted work
  continues after the client disconnects and survives a restart. `quip daemon`
  installs and controls a launchd or systemd user service.
- Managed local inference. On Apple Silicon, `quip setup` installs oMLX and the
  8-bit abliterated Qwen4 model with verified, resumable downloads, and can
  reuse the legacy Qwen harness's weights. On Linux, `quip setup --linux-candidate` installs the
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
- Export to HTML and JSONL, and import of Quip exports and v3 session files.
- Import from and export to Claude Code sessions and Codex threads, with
  credential redaction.
- Migration from the legacy Qwen harness: reviewed settings and chat import, and launchd
  service cutover with rollback.
- A Git install that follows `main` and updates itself with `quip update`.

[Unreleased]: https://github.com/sam0x17/quip/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/sam0x17/quip/releases/tag/v0.1.0
