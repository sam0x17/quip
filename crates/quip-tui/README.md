# quip-tui

> Part of [Quip](https://github.com/sam0x17/quip), a local coding agent. To install Quip, run
> `cargo install --locked quip-cli`. This crate serves Quip's own crates, and
> its API may change in any 0.x release.

Parts of the terminal interface derive from MIT-licensed code by Earendil Inc., pinned at version 1.8.0. The upstream license is retained in [src/UPSTREAM-LICENSE](src/UPSTREAM-LICENSE).

Terminal client for Quip. Model and tool execution stays in the
daemon; closing this interface detaches without stopping an accepted turn.

`run(paths, LaunchMode)` opens a new chat, attaches a specific session, opens the
cross-project resume picker, or continues the newest root chat in a project. New
chats capture the client's environment. Attaching preserves the original project
and environment and never starts an extra turn.

The terminal shows saved transcript pages and bounded live snapshots, with
reasoning and tool bodies independently collapsible. The multiline editor handles
Unicode graphemes, bracketed paste, history, and slash completion. Tab completes
paths relative to the chat’s working directory. Type `@` and part of a filename
to search the project recursively, then choose a path with Tab or Enter. Prompts up to
4 MiB use exact blob uploads when needed; the editor rejects larger input without
changing the draft. Input history and saved drafts each have an 8 MiB aggregate
limit. Sparse layout checkpoints keep large-input redraws bounded after their
initial layout.

| Control | Behavior |
| --- | --- |
| Enter | Submit the current draft |
| Alt-Enter, Shift-Enter, Ctrl-J | Insert a newline |
| Alt-Up / Alt-Down | Navigate input history |
| Page Up / Page Down, mouse wheel | Scroll the visible transcript page |
| Ctrl-T / Ctrl-O | Toggle reasoning / tool bodies. Ctrl-O also expands or collapses the startup header and the listing of loaded resources, and in fullscreen a click on a row of that listing does the same |
| Ctrl-R | Open the chat picker |
| Escape | Request a durable pause of active work, or cancel a running extension command |
| Ctrl-C | Clear the editor. Press twice quickly to detach |
| Empty Ctrl-D, `/quit` | Detach |

Commands include `/goal`, `/rename`, `/new`, `/resume [session]`, `/pause`,
`/run-resume`, `/session`, `/env`, `/older`, `/latest`, `/help`, and `/quit`.
`/resume` without an ID opens a searchable picker; selecting a paused chat leaves
it paused. `/session` shows message and tool counts across all branches, recorded
token usage, and the share of prompt tokens served from cache. `/env` shows the
chat's environment revision and how many variables this terminal changes, by
count only; `/env refresh` binds the chat to this terminal's environment from its
next turn.
Use `/run-resume` for a paused turn and `/goal resume` for a paused goal. Normal
prompts wait for the current turn to finish. Steering and follow-up queues remain
part of the later interface milestone.

Start a daemon-owned goal with `/goal <objective>`. To set acceptance criteria,
add a newline with Ctrl-J and put each criterion on its own line beginning with
`- `. Use `/goal create <objective>` when the objective starts with a subcommand
name. `/goal status` shows current criteria and any pause or blocker. Use
`/goal list` to find a queued or historical goal by ID and `/goal help` for all
controls. An objective-only `/goal edit` keeps the existing criteria.
The chat footer shows the goal state. The resume picker shows and searches goal
objectives, including chats with no current turn.

`/agents` lists the current chat's children with their state, pause cause,
unread mail and open questions. Name an agent by its name, its ID or a unique
start of either. `/agents open <agent>` opens a child's transcript, and
`/agents parent` returns to its parent. Type into an attached agent chat to
send it an update. `/agents ask`, `/agents tell` and `/agents follow-up` send a
question, an update or a new task; `/agents reply <answer>` answers the only
open question. `/agents inbox` shows unread mail newest first with each
message's state, `/agents activity` shows all mail on the chat's edges, and
`/agents sent <agent>` shows outgoing mail. Agent mail lines, such as open
questions, held mail and what you sent, appear below the queued messages and
their Alt+Up hint. The launch picker lists only top-level chats, including
over SSH. Inside a chat, `/resume` groups agents with their parents, searches
their objectives, including waiting agents with no current turn, and shows held
mail, open questions, deferred wakes and turns started by agent mail.

The client retries uncertain command acknowledgments with the original command
ID. Definite rejections restore the draft, and an initial prompt survives a
disconnect between session creation and attachment. Metadata renames never enter
the model conversation. Terminal controls in model/tool text and labels are
removed before display. Terminal state is restored on ordinary return, errors,
future cancellation, and panic unwind.

The transcript window fetches at most 100 raw nodes per page and retains bounded
display excerpts. `/older` fetches another page; `/latest` returns to live output.
The picker currently holds up to 4096 recent chats; `/resume ID` can attach older
sessions directly. Full saved messages and blob bodies remain in the daemon.
Branch editing, settings panels, external editing, image
attachments, and the rest of the parity contract remain later work.
