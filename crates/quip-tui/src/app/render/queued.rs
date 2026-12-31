//! Pending input lives above the composer. Keep each draft's preview short
//! and identify the point where the executor can actually consume it.
use super::*;
use crate::app::{dialog::SelectList, settings::hint};
use quip_types::QueuedInputPreview;

impl App {
    pub(super) fn push_queue_picker(
        &self,
        dock: &mut Vec<Line<'static>>,
        list: &SelectList,
        width: u16,
        height: u16,
    ) {
        // Keep the selected row visible even when only one line fits.
        let room = usize::from(height).saturating_sub(dock.len()).max(1);
        let footer = room >= 6;
        let title = room >= 3;
        let keys = room >= 2;
        let rows = room - 2 * usize::from(footer) - usize::from(title) - usize::from(keys);
        let clip = |line| clip_line(line, usize::from(width));
        if title {
            dock.push(clip(Line::styled(" Edit queued message", role("accent"))));
        }
        dock.extend(
            list.render_within(width, rows)
                .0
                .into_iter()
                .take(rows)
                .map(clip),
        );
        if keys {
            let nav = self.keymap.navigation();
            let cancel = match self.queue_cancel_action() {
                TuiSelectCancel => self.keymap.compact_cancel("esc"),
                action => self.keymap.text(action),
            };
            let entries = [
                (nav.as_str(), "choose"),
                (self.keymap.text(TuiSelectConfirm), "edit"),
                (cancel, "cancel"),
            ];
            let mut keys = hint(&entries, role("muted"));
            if keys.width() > usize::from(width) {
                keys = hint(&entries[1..], role("muted"));
            }
            dock.push(clip(keys));
        }
        if footer {
            dock.extend(self.footer(width));
        }
    }

    // A local send is neither a transcript entry nor an editable queue item.
    // Keep it separate even when a poll or another Enter replaces the status.
    pub(super) fn push_sending(&self, lines: &mut Vec<Line<'static>>, width: u16) {
        if width < 5 || !self.pending || self.ephemeral || self.screen != Screen::Chat {
            return;
        }
        let Some((id, draft)) = self.prompt_in_transit.as_ref() else {
            return;
        };
        if self.session.as_ref().is_none_or(|chat| chat.id != *id) {
            return;
        }
        let label = if width >= 38 {
            "Sending · awaiting confirmation"
        } else {
            "Sending…"
        };
        // Bound the work on each frame, even for a multi-megabyte prompt.
        // Never echo commands, private input or attachment data here.
        let mut preview = String::new();
        if draft.len() <= 4096
            && !draft.trim_start().starts_with('/')
            && !crate::terminal::markers::marked(draft)
        {
            let first = draft.trim().lines().next().unwrap_or_default();
            let snippet: String = first.chars().take(96).collect();
            if !snippet.is_empty() {
                preview = format!(" · {}", safe_text(&snippet));
                if snippet.len() < draft.trim().len() {
                    preview.push('…');
                }
            }
        }
        lines.push(clip_line(
            Line::styled(format!("• {label}{preview}"), role("accent")),
            usize::from(width),
        ));
    }

    pub(super) fn push_queued(
        &self,
        lines: &mut Vec<Line<'static>>,
        sources: &mut Vec<RowSource>,
        width: u16,
    ) {
        if width >= 5 {
            for (index, (draft, wait)) in self.queued_goal_previews().enumerate() {
                if index == 0 {
                    lines.push(Line::raw(""));
                }
                let when = if wait {
                    "After the next tool call"
                } else {
                    "Queued"
                };
                let command = draft.lines().next().unwrap_or_default();
                lines.push(clip_line(
                    Line::styled(format!("• {when} · {}", safe_text(command)), role("muted")),
                    width.into(),
                ));
            }
        }
        let Some((branch, items)) = &self.input_queue else {
            return;
        };
        if self.branch.as_ref().is_none_or(|shown| shown.id != *branch)
            || items.is_empty()
            || width < 5
        {
            return;
        }
        // Until the tool finishes, answered messages live here instead of
        // in the transcript. Show the whole reply once per delivered batch.
        let mut dialogue = Vec::new();
        for item in items {
            if let Some(reply) = &item.reply_during_tool {
                dialogue.push(Span::styled("\nYou · ", role("accent")));
                dialogue.push(Span::styled(item.preview.trim(), role("text")));
                if !item.images.is_empty() && self.image_display().protocol.is_some() {
                    lines.extend(crate::transcript::text_lines(&dialogue, width));
                    dialogue.clear();
                    self.push_queued_images(lines, sources, item, width);
                }
                if reply.is_empty() {
                    continue;
                }
                if item.observer_reply {
                    dialogue.push(Span::raw("\n"));
                    dialogue.push(Span::styled(reply.trim(), role("mdHeading")));
                } else {
                    dialogue.push(Span::styled("\nQuip · ", role("accent")));
                    dialogue.push(Span::styled(reply.trim(), role("text")));
                }
            }
        }
        if !dialogue.is_empty() {
            lines.extend(crate::transcript::text_lines(&dialogue, width));
        }
        if self.input.queue_picker.is_some() {
            return;
        }
        let mut last = None;
        for item in items.iter().filter(|item| item.reply_during_tool.is_none()) {
            if self
                .editing_queued()
                .is_some_and(|d| Some(d.input_id) == item.id)
            {
                continue;
            }
            let heading = match item.kind {
                _ if item.waiting_for_workspace && self.is_working() => {
                    "Queued after the current reply"
                }
                _ if item.waiting_for_workspace => "Queued for the next available turn",
                QueuedInputKind::Steering if self.is_working() => "Queued for the next response",
                QueuedInputKind::Steering => "Messages for the next turn",
                QueuedInputKind::FollowUp
                    if item.goal_id.is_some() && item.goal_id != self.displayed_goal_id() =>
                {
                    "Unsent follow-ups for a previous goal"
                }
                QueuedInputKind::FollowUp if item.goal_id.is_some() => "Queued goal follow-ups",
                QueuedInputKind::FollowUp => "Queued follow-ups",
            };
            if last != Some(heading) {
                lines.push(Line::raw(""));
                let key = self.turn_interrupt_hint();
                let detail = if !item.waiting_for_workspace
                    && item.kind == QueuedInputKind::Steering
                    && !key.is_empty()
                    && self.can_steer_now()
                {
                    format!(" (press {key} to interrupt and send immediately)")
                } else {
                    String::new()
                };
                for (index, row) in wrap_preview(&format!("{heading}{detail}"), width - 2)
                    .iter()
                    .enumerate()
                {
                    let prefix = if index == 0 { "• " } else { "  " };
                    lines.push(Line::styled(format!("{prefix}{row}"), role("muted")));
                }
                last = Some(heading);
            }
            push_preview(lines, item, width);
            self.push_queued_images(lines, sources, item, width);
        }
        if last.is_none()
            || self.pending
            || self.switching
            || self.restoring_inputs
            || self.attachments.reading
            || self.has_borrowed_draft()
        {
            return;
        }
        let edit = self.keymap.display(AppEditQueued);
        let all = self.keymap.display(AppMessageDequeue);
        let hint = if let Some((_, _, items)) = self.editable_queue()
            && !edit.is_empty()
        {
            let action = if items.len() == 1 {
                "edit queued message"
            } else {
                "choose a queued message to edit"
            };
            let full = format!("    {edit} {action}");
            if full.width() <= usize::from(width) {
                full
            } else {
                format!(" {edit} edit queue")
            }
        } else if !all.is_empty() {
            format!("    {all} edit all queued messages")
        } else {
            return;
        };
        lines.push(clip_line(
            Line::styled(hint, role("dim")),
            usize::from(width),
        ));
    }

    fn push_queued_images(
        &self,
        lines: &mut Vec<Line<'static>>,
        sources: &mut Vec<RowSource>,
        input: &QueuedInputPreview,
        width: u16,
    ) {
        for source in &input.images {
            let Some(image) = self.queued_image(source, width) else {
                continue;
            };
            sources.resize(lines.len(), RowSource::default());
            for row in 0..image.fit.map_or(1, |fit| fit.rows) {
                lines.push(if image.fit.is_none() {
                    clip_line(
                        Line::styled("    Preparing image…", role("dim")),
                        width.into(),
                    )
                } else {
                    Line::default()
                });
                sources.push(RowSource {
                    image: Some(crate::row_source::ImageRow {
                        row,
                        ..image.clone()
                    }),
                    ..RowSource::SYNTHETIC
                });
            }
        }
    }
}

fn push_preview(lines: &mut Vec<Line<'static>>, input: &QueuedInputPreview, width: u16) {
    let mut style = role("dim");
    if input.kind == QueuedInputKind::FollowUp {
        style = style.add_modifier(Modifier::ITALIC);
    }
    let preview = wrap_preview(input.preview.trim(), width - 4);
    for (index, row) in preview.iter().take(3).enumerate() {
        let prefix = if index == 0 { "  ↳ " } else { "    " };
        lines.push(clip_line(
            Line::styled(format!("{prefix}{row}"), style),
            usize::from(width),
        ));
    }
    if preview.len() > 3 {
        lines.push(Line::styled("    …", style));
    }
}
