//! A passive, client-local card. No turn, transcript entry or server state.
use super::App;
use crate::{
    UpdateNotesStore, keymap::Action::AppDismissUpdateNotes, palette::role, transcript::text_rows,
};
use ratatui::text::{Line, Span};
use std::sync::Arc;
use unicode_width::UnicodeWidthStr;

// Append one short entry per shipped batch, oldest first. Its one-based
// position is stable across Git builds, skipped updates and rollbacks.
const EDITIONS: &[&[&str]] = &[
    &[
        "Back-to-back messages from you now have one blank line between them.",
        "Select draft text with Shift+Left or Shift+Right. Cut with Ctrl+X or Cmd+X.",
        "Use quip private CHAT on the local host for masked secret entry.",
        "Use /changelog to read these notes again.",
    ],
    &[
        "Drag over draft text to see the Cut shortcut when there’s room.",
        "If the clipboard refuses a cut, Quip confirms that it kept your draft.",
    ],
    &[
        "Fenced code in messages now uses syntax colors. Copy keeps the Markdown.",
        "After a failed engine restart, Quip can recover on the next Linux boot.",
        "On Mac, agent capacity reflects how many requests can run together.",
    ],
    &[
        "Queued chats can show why they’re waiting. Check quip status for the queue.",
        "Agents can check how many more can run now and the total including queued work.",
    ],
    &[
        "Open /agents to see how many more can run now and the total including queued work.",
        "Copying Markdown keeps nested fences, table separators and wrapped code spacing.",
        "Mac capacity reports can include timings for simultaneous requests.",
    ],
    &[
        "Quip keeps the same MEMORY.md path across turns and watches for edits.",
        "Use /agents clear to hide finished agents. /agents history shows them again.",
        "Copy keeps more Markdown, tabs and line breaks in long or narrow messages.",
    ],
    &[
        "Parent messages wait in the queue while an agent writes in the same directory.",
        "Quip shows unconfirmed sends. Double Ctrl+C can exit even if the connection stalls.",
        "Opening chats and scrolling back now use less data, including over SSH.",
        "Copying narrow live replies keeps tabs and spaces on otherwise blank lines.",
        "Mac capacity checks now account for how many requests run together.",
    ],
    &[
        "On Linux, Quip can rebalance a shared model across GPUs to fit more chats.",
        "On Mac, concurrent request checks now watch for falling memory limits.",
        "Quip skips rebuilding an unchanged chat header while you type.",
        "/changelog keeps recent changes and your installed version together.",
    ],
    &[
        "Child agents use the saved prompt and selected model to check context sizes.",
        "When work is queued, Quip stops promising that a new agent can start right away.",
        "Linux probes keep your limits if another GPU job appears just after loading.",
        "Shared workers on one GPU now reserve more system memory before loading.",
    ],
    &[
        "If a child is writing, Enter queues your message while the parent answers mail.",
        "Quip sends it when the reply ends and the directory is free.",
        "Esc during that reply leaves your message in the regular queue.",
    ],
    &[
        "If you send before a saved chat opens, Quip reminds you to retry.",
        "On Linux, Quip checks each GPU’s memory limit throughout a probe.",
    ],
    &[
        "On Mac, use Check saved plan in /settings to test it without removing it.",
        "Cancelling a probe only stops the run you saw. Use /probe status to review a new one.",
        "Double Ctrl+C still closes within five seconds when the client queue fills.",
        "Quip shows when a draft was never sent and keeps pending sends visible during refresh errors.",
        "Slow redraws no longer turn queued terminal colors into editor shortcuts.",
    ],
    &[
        "Violet and magenta Markdown, aligned tables and highlighted code. /copy keeps the source.",
        "Check a child’s progress and history. Working agents show their model, effort and context size.",
        "Repeated waits for the same child now keep the original deadline.",
        "Timed steps show when they finished. After a week, Quip shows the date.",
        "The footer shows tokens per second. Use /statistics for speed and token totals by configuration.",
        "Compare speeds by verified GPU or Apple chip. Machine names stay private.",
    ],
    &[
        "On Mac, list measured options with quip capacity plans.",
        "Switch with quip capacity use. Running turns finish first.",
    ],
    &[
        "On Mac, review measured capacity plans in /settings.",
        "Choose larger windows that fit in /model. Auto keeps its recommendation.",
        "Mac probes test intermediate sizes after hitting the memory limit.",
        "The footer restores tok/s from recent replies after you reconnect.",
        "Apple Terminal and iTerm2 use solid Qs and a continuous context bar.",
        "Compare chat and agent context sizes in /model or /effort.",
    ],
    &[
        "A follow-up now says when it’s waiting for the previous turn to finish.",
        "See how many requests a model can handle at once in /model or /effort.",
        "The engine plan shows how requests share context. Check /agents for room now.",
    ],
    &[
        "Quip checks the worker’s status fields before reusing a Linux model slot.",
        "Closing a terminal during a paste no longer leaves the reader spinning.",
        "Linux probes keep your previous limits if a worker fails to stop.",
        "After checking the GPU driver, retry shutdown with quip engine stop.",
    ],
    &[
        "On Linux with two RTX 4090s, try quip probe --overlap for Qwen4 Q3_K_M.",
        "It checks simultaneous decoding in two 32K slots and leaves your limits alone.",
    ],
    &[
        "Mac probes now release the engine lock if startup fails.",
        "If shutdown is uncertain, Quip keeps the old limits. Retry quip engine stop.",
        "Copying a long reply preserves nonbreaking spaces in the preview.",
    ],
    &[
        "The footer shows combined tok/s while agents work.",
        "Overlapping replies count the same second once. /statistics stays per chat.",
        "Agents now see which workspaces allow shell commands before delegating.",
    ],
    &[
        "Quip can check this chat’s running background jobs.",
        "Use /ps to list them or /stop JOB to end one.",
    ],
    &[
        "Use quip mcp media for optional local image and music tools.",
        "Open generated images inline and ask a vision model to review them.",
        "Talk to a parent while its child edits the same checkout.",
        "Enter and Tab send during long tools. Alt+Enter holds a follow-up.",
        "After compaction, the footer waits for a fresh context count.",
    ],
    &[
        "Quip offers local setup for image and music requests.",
        "Choose Yes to install on the daemon host and follow download progress.",
        "Ask to see a PNG or JPEG directly. Alt-I enlarges the preview.",
    ],
    &[
        "Type in /settings to search the current tab. Try auto update.",
        "Search for image to find preview settings and model image access.",
        "Enter on a submenu result takes you there without changing it.",
    ],
    &[
        "Text-only models can show you PNGs and continue the conversation.",
        "Performance reports now show how soon streamed text appears.",
    ],
    &[
        "The footer shows the Git branch and commit beside the directory, even over SSH.",
        "Memory reviews use the parent’s current model and keep new messages.",
        "Quip asks agents to put standing rules first and replace stale notes.",
    ],
    &[
        "After compaction, Quip reminds agents to verify files, commits and pushes.",
        "Compatible schedulers can wake a chat during a shell command.",
        "The command keeps running in the background.",
        "Markdown wrapping uses less memory. The Q redraws with the work indicator.",
    ],
    &[
        "Quip can find matching lines deeper in long chat notes.",
        "After compaction, Quip can flag a recent MEMORY.md edit error.",
        "It asks the agent to check each change, including any index entry.",
    ],
    &[
        "Compaction now tracks unfinished requests separately.",
        "Earlier requests can stay on the list when a follow-up finishes first.",
    ],
    &[
        "Quip reminds the agent to return to unfinished work after follow-ups.",
        "Checklists in summaries no longer hide earlier requests.",
        "The footer can fetch smaller totals. /statistics keeps the full breakdown.",
    ],
    &[
        "Short summaries can keep task names and point the agent to chat history.",
        "Quip keeps distinct open tasks across repeated lists.",
        "A confirmed cancellation still counts when the summary is full.",
    ],
    &[
        "After a long paste, Quip saves room for your first short request.",
        "A long status can keep the task name and point the agent to chat history.",
    ],
    &[
        "A full list of standing instructions no longer hides open tasks.",
        "Quip also looks for notes about your earliest unfinished request.",
    ],
    &[
        "The dotted Qs are back in Apple Terminal and iTerm2. The context bar stays continuous.",
        "Quip can ask for a shorter recap to keep earlier tasks in view.",
    ],
    &[
        "Find Muse Glimmer 1.5 and Mistral 5 Nano Preview in /model.",
        "Both families offer standard and modified weights, images and tools.",
        "The context bar is two columns wider and fills without gaps.",
    ],
    &[
        "Timers now wake independently, including timers set after a chat was copied.",
        "Quip now reminds agents about their oldest running jobs. Use /ps to see yours.",
        "Setup and updates can install missing rg and jq privately for chat shells.",
    ],
    &["Reconnecting no longer changes the media tool and breaks prompt caching."],
    &[
        "Turn on /observer to catch loops and missed tasks in this chat.",
        "See its advice in the timeline. Ask with /observer <question>.",
        "Click a background job to expand its live output.",
        "Change 30-minute job reminders in /settings or turn them off.",
        "Agents get clearer help with failed edits and background jobs.",
    ],
    &[
        "See progress for all four background jobs in a chat.",
        "Job headings stay clickable when you expand a streaming reply.",
        "A new /goal can take over after the current reply or tool group.",
        "Use /goal clear to remove a waiting goal.",
    ],
    &[
        "The editor does less work on each keystroke after a large paste.",
        "On Mac, Quip gives an exiting oMLX probe time to release its lock.",
    ],
    &[
        "/goal clear keeps working as a waiting goal starts.",
        "Quip warns you on exit if a goal command is unsent or still awaiting confirmation.",
    ],
    &[
        "If /goal clear arrives before the queue loads, check the goal and press Enter again.",
        "Connecting to an external model skips an extra status request.",
    ],
    &[
        "Observer can flag missed work again when a queued follow-up starts.",
        "Your message takes priority when Observer is reviewing a memory edit.",
    ],
    &[
        "Compaction checks for pasted examples before dropping a task or changing a rule.",
        "Observer reviews memory edits even when the same step starts a wait.",
        "A review that reaches its output limit frees the slot for the next request.",
    ],
    &[
        "Issue numbers and nested headings no longer cut short a protected section in MEMORY.md.",
        "Quip reuses the update box layout while you type.",
    ],
    &[
        "Search /settings for skills to manage sources and disable individual skills.",
        "Copying a narrow message keeps characters that were too wide to display.",
    ],
    &[
        "Expand a compaction or memory retry notice to see why the model stopped.",
        "A competing Mac probe can no longer overwrite the active capacity check.",
    ],
    &["Opening a chat skips extra input checks and draws the rotating logos one frame at a time."],
    &["In fullscreen, Quip skips redraws for offscreen timestamps until you scroll back."],
    &[
        "Consecutive readings from one monitor show the latest result and time.",
        "Click [+] to see every reading in that group.",
    ],
    &[
        "Use /update to check both ends of a connected chat.",
        "The status bar distinguishes a fixed context size from automatic compaction.",
    ],
    &[
        "Queued pictures show small previews in terminals with image support.",
        "Compaction keeps more recent work and unfinished requests in view.",
    ],
    &[
        "Quip can look up earlier commands, results and monitor readings after compaction.",
        "An interrupted Mac update can recover the previous service.",
    ],
    &["Mac updates keep using the right launcher for early oMLX 0.8.5 installs."],
    &[
        "During a task, Quip asks the agent to answer you before its next tool call.",
        "The default prompt tells the agent to give requested answers before other work.",
    ],
    &[
        "Observer can ask the agent to pause and answer a missed question.",
        "If /compact blocks a message, Quip keeps your draft and shows when to retry.",
    ],
    &[
        "Use /settings over SSH to change settings on the connected host.",
        "In /model, press d to download or x to review a removal.",
        "Choose a model for one chat without changing your default.",
        "On Mac, press f in /settings to toggle DFlash-2 for Muse Glimmer QAD.",
        "The agent replies to steering and Observer feedback before using more tools.",
        "Short Thinking entries stay open. Ctrl-T expands longer ones marked [+].",
        "Observer can now follow saved progress between tool calls.",
        "Quip retries empty summaries. You can /compact an interrupted turn.",
        "Git updates can install ripgrep for faster searches.",
    ],
    &[
        "Thinking counts as a progress update.",
        "If the agent skips an update, Quip reminds it and lets work continue.",
    ],
];

pub(super) fn changelog() -> String {
    let mut text = String::from("What’s new in Quip");
    // A command opens at the end of the transcript. Keep the latest
    // changes beside the installed version, even in terminal scrollback.
    for edition in EDITIONS {
        text.push('\n');
        for change in *edition {
            text.push_str("\n• ");
            text.push_str(change);
        }
    }
    text
}

pub(super) struct Notes {
    store: Arc<dyn UpdateNotesStore>,
    seen: usize,
    body: Option<Box<Body>>,
    #[cfg(test)]
    wraps: usize,
}

// Only the wrapped changes are stable while typing. The shortcut and
// its click target belong to the current keymap and dock position.
#[derive(Clone)]
struct Body {
    width: u16,
    room: usize,
    palette: u64,
    rows: Vec<Line<'static>>,
    footer: &'static str,
}

impl Notes {
    pub(super) fn load(store: Arc<dyn UpdateNotesStore>) -> Option<Self> {
        let last = store.dismissed_through().unwrap_or_default();
        let seen = usize::try_from(last).ok()?;
        (seen < EDITIONS.len()).then_some(Self {
            store,
            seen,
            body: None,
            #[cfg(test)]
            wraps: 0,
        })
    }
}

impl App {
    fn notes_allowed(&self) -> bool {
        #[cfg(any(test, feature = "native-secrets"))]
        if self.protected.native || self.protected.reserved() {
            return false;
        }
        self.update_notes.is_some()
            && self.can_open_delayed_dialog()
            && self.session.as_ref().is_some_and(|s| s.parent_id.is_none())
            && !self.pending
            && !self.restoring_inputs
            && !self.is_working()
            && self.running_shell().is_none()
            && self.compaction.is_none()
            && self.probe.banner.is_none()
            && self.service_notice.is_none()
            && self.focus.is_none()
            && self.agent_panel.focus.is_none()
            && self.attachments.is_empty()
    }

    pub(super) fn can_dismiss_update_notes(&self) -> bool {
        self.agent_panel.shows_update_notes() && self.notes_allowed()
    }

    pub(super) fn dismiss_update_notes(&mut self) {
        if self.can_dismiss_update_notes()
            && let Some(notes) = self.update_notes.take()
            && notes.store.dismiss_through(EDITIONS.len() as u64).is_err()
        {
            self.status =
                "Update notes closed for this session. Quip couldn’t save the dismissal.".into();
        }
    }

    pub(super) fn push_update_notes(
        &mut self,
        dock: &mut Vec<Line<'static>>,
        width: u16,
        height: u16,
        editor_lines: u16,
    ) {
        // Keep the latest exchange in view even after several missed updates.
        let room = usize::from(height.saturating_sub(editor_lines))
            .saturating_sub(dock.len() + 8)
            .min(usize::from(height / 3));
        if room < 3 || width < 26 || !self.notes_allowed() {
            return;
        }
        let key = self.keymap.display(AppDismissUpdateNotes);
        let action = match key {
            "" if self.fullscreen => "Dismiss".to_owned(),
            "" => return,
            _ => format!("{key} dismiss"),
        };
        let columns = usize::from(width);
        let title = if columns >= 20 + 8 + action.width() {
            "What’s new in Quip"
        } else {
            "Quip update"
        };
        let Some(fill) = columns.checked_sub(8 + title.width() + action.width()) else {
            return;
        };
        let Some(body) = self
            .update_notes
            .as_mut()
            .and_then(|notes| notes.body(width, room))
        else {
            return;
        };
        let border = role("border");
        let button = columns - 3 - action.width();
        self.agent_panel
            .update_notes_button(dock.len(), button..button + action.width());
        dock.push(Line::from(vec![
            Span::styled("╭─ ", border),
            Span::styled(title, role("accent")),
            Span::styled(format!(" {} ", "─".repeat(fill)), border),
            Span::styled(action, role("accent")),
            Span::styled(" ─╮", border),
        ]));
        dock.extend(body.rows);
        dock.push(Line::from(vec![
            Span::styled("╰─ ", border),
            Span::styled(body.footer, role("muted")),
            Span::styled(
                format!(" {}╯", "─".repeat(columns - 5 - body.footer.width())),
                border,
            ),
        ]));
    }
}

impl Notes {
    fn body(&mut self, width: u16, room: usize) -> Option<Body> {
        let palette = crate::palette::generation();
        if let Some(body) = self.body.as_deref()
            && body.width == width
            && body.room == room
            && body.palette == palette
        {
            return Some(body.clone());
        }
        self.body = None;
        #[cfg(test)]
        {
            self.wraps += 1;
        }
        let columns = usize::from(width);
        let border = role("border");
        let mut body = Vec::new();
        // Show the newest batch first. Only add an older batch if it fits
        // in full. The complete history is always available in /changelog.
        let mut footer = "/changelog";
        for changes in EDITIONS[self.seen..].iter().rev() {
            let start = body.len();
            let mut fits = start;
            for change in *changes {
                let rows = text_rows(change, width - 4, role("text"));
                for (idx, mut row) in rows.into_iter().enumerate() {
                    let pad = columns.saturating_sub(4 + row.width());
                    let mut line = Line::from(vec![
                        Span::styled("│", border),
                        Span::styled(if idx == 0 { " •" } else { "  " }, role("accent")),
                    ]);
                    line.spans.append(&mut row.spans);
                    line.push_span(" ".repeat(pad));
                    line.push_span(Span::styled("│", border));
                    body.push(line);
                }
                if body.len() + 2 <= room {
                    fits = body.len();
                } else {
                    break;
                }
            }
            if body.len() + 2 > room {
                if start == 0 {
                    // Keep at least one complete item on a short terminal.
                    if fits == 0 {
                        return None;
                    }
                    body.truncate(fits);
                } else {
                    body.truncate(start);
                }
                footer = "More in /changelog";
                break;
            }
        }
        let body = Body {
            width,
            room,
            palette,
            rows: body,
            footer,
        };
        // As with the visible history, do not retain a large terminal's
        // padded rows. At most one layout survives until dismissal.
        if columns.saturating_mul(room) <= 16_384 {
            self.body = Some(Box::new(body.clone()));
        }
        Some(body)
    }
}

#[cfg(test)]
mod tests;
