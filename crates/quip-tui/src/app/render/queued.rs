//! Pending input lives above the composer. Keep each draft's preview short
//! and identify the point where the executor can actually consume it.
use super::*;
use quip_types::QueuedInputPreview;

impl App {
    pub(super) fn push_queued(&self, lines: &mut Vec<Line<'static>>, width: u16) {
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
        let mut last = None;
        for item in items {
            if self
                .editing_queued()
                .is_some_and(|d| Some(d.input_id) == item.id)
            {
                continue;
            }
            let heading = match item.kind {
                QueuedInputKind::Steering if self.is_working() => {
                    "Messages to be submitted after the next tool call"
                }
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
                let key = self.keymap.text(AppInterrupt);
                let detail = if item.kind == QueuedInputKind::Steering
                    && !key.is_empty()
                    && self.can_steer_now()
                {
                    let key = if key == "escape" { "esc" } else { key };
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
        }
        if last.is_none() {
            return;
        }
        let last = self.keymap.display(AppEditQueued);
        let all = self.keymap.display(AppMessageDequeue);
        let hint = if self.last_queued_id().is_some() && self.editor.is_empty() && !last.is_empty()
        {
            format!("    {last} edit last queued message")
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
