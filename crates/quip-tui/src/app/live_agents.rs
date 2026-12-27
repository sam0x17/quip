//! Direct children in the existing mailbox poll. Selection follows an ID,
//! never a row number that could be reused as agents finish.
use super::{Action, App, Screen, agents, render::truncate, safe_text};
use crate::{keymap::Action::*, palette::role};
use crossterm::event::{KeyEvent, KeyEventKind, MouseButton, MouseEvent, MouseEventKind};
use quip_types::{ActiveAgent, Session, SessionId, TurnPhase};
use ratatui::text::Line;
use tokio::sync::mpsc;
use unicode_width::UnicodeWidthStr;

mod label;

#[derive(Default)]
pub(super) struct Panel {
    pub(super) focus: Option<SessionId>,
    // Opening the panel highlights a row for navigation only. An explicit
    // selection pins cancellation to that assignment, even across refreshes.
    selected: Option<(SessionId, u64)>,
    opened_child: Option<SessionId>,
    hits: Vec<Hit>,
}

#[derive(Clone, Copy)]
enum Target {
    Toggle,
    Chat(SessionId),
    WakeTimers,
    MemoryMigration,
    DismissUpdateNotes,
}

struct Hit {
    row: usize,
    columns: std::ops::Range<usize>,
    target: Target,
}

impl Panel {
    pub(super) fn attached(&mut self, session: &Session) {
        // After drilling in, Enter returns to the parent. Escape only
        // leaves the panel and never interrupts the child on that press.
        self.opened_child = self.opened_child.filter(|&id| id == session.id);
        self.focus = session.parent_id.filter(|_| self.opened_child.is_some());
        self.selected = None;
        self.clear_hits();
    }

    pub(super) fn clear_hits(&mut self) {
        self.hits.clear();
    }

    pub(super) fn update_notes_button(&mut self, row: usize, columns: std::ops::Range<usize>) {
        self.hits.push(Hit {
            row,
            columns,
            target: Target::DismissUpdateNotes,
        });
    }

    pub(super) fn shows_update_notes(&self) -> bool {
        self.hits
            .iter()
            .any(|hit| matches!(hit.target, Target::DismissUpdateNotes))
    }

    fn can_cancel(&self, child: &ActiveAgent) -> bool {
        self.focus == Some(child.agent_id)
            && self.selected.is_some_and(|(id, event)| {
                id == child.agent_id && child.assignment_event == Some(event)
            })
    }

    /// As for the composer, only rows left after top clipping receive clicks.
    pub(super) fn place(&mut self, left: u16, top: u16, from: usize) {
        self.hits.retain_mut(|hit| {
            if hit.row < from {
                return false;
            }
            hit.row = hit.row - from + usize::from(top);
            hit.columns.start += usize::from(left);
            hit.columns.end += usize::from(left);
            true
        });
    }

    fn row(&mut self, dock: &mut Vec<Line<'static>>, width: usize, target: Target, text: String) {
        let selected = matches!(target, Target::Chat(id) if self.focus == Some(id));
        let prefix = if selected { " › " } else { "   " };
        let text = truncate(&format!("{prefix}{text}"), width, "…");
        self.hits.push(Hit {
            row: dock.len(),
            columns: 0..text.width(),
            target,
        });
        let style = if selected {
            role("accent").patch(role("selectedBg"))
        } else if matches!(
            target,
            Target::Toggle | Target::WakeTimers | Target::MemoryMigration
        ) {
            role("accent")
        } else {
            role("dim")
        };
        dock.push(Line::styled(text, style));
    }
}

fn activity(child: &ActiveAgent) -> &'static str {
    match child.phase {
        Some(TurnPhase::Generating) => "thinking",
        Some(TurnPhase::ExecutingTool) => "running a tool",
        Some(TurnPhase::WaitingForModel) => "waiting for model",
        Some(TurnPhase::WaitingForSettings) => "waiting for settings",
        Some(TurnPhase::CountingTokens) => "counting tokens",
        Some(TurnPhase::Compacting) => "compacting",
        Some(TurnPhase::Blocked) => "blocked",
        Some(TurnPhase::Paused) => "paused",
        Some(TurnPhase::Completed) => "finishing",
        None => agents::state_label(child.state),
    }
}

fn one_line(text: &str) -> String {
    safe_text(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn agent_name(child: &ActiveAgent) -> String {
    let name = one_line(&child.name);
    if name.is_empty() {
        agents::short(child.agent_id)
    } else {
        name
    }
}

/// Reserve room for each name before shortening any of them. A short
/// name leaves its spare cells for the others, regardless of panel order.
fn summary_names(groups: &[Vec<&ActiveAgent>], columns: usize) -> String {
    let mut names: Vec<_> = groups
        .iter()
        .flatten()
        .map(|child| agent_name(child))
        .collect();
    let mut order: Vec<_> = (0..names.len()).collect();
    order.sort_by_key(|&i| names[i].width());
    let mut budget = columns.saturating_sub(2 * names.len().saturating_sub(1));
    for (index, i) in order.into_iter().enumerate() {
        let width = budget / (names.len() - index);
        names[i] = truncate(&names[i], width, "…");
        budget = budget.saturating_sub(names[i].width());
    }
    names.join(", ")
}

fn agent_context(child: &ActiveAgent) -> Option<u64> {
    child.context_tokens.filter(|&tokens| tokens > 0)
}

/// Summary, rows and keyboard navigation use one order. Preserve first
/// appearance across groups and mailbox order within each group.
fn grouped(children: &[ActiveAgent]) -> Vec<Vec<&ActiveAgent>> {
    let mut groups: Vec<Vec<&ActiveAgent>> = Vec::new();
    for child in children {
        if let Some(group) = groups.iter_mut().find(|group| {
            let first = group[0];
            first.model == child.model
                && first.effort == child.effort
                && agent_context(first) == agent_context(child)
        }) {
            group.push(child);
        } else {
            groups.push(vec![child]);
        }
    }
    groups
}

impl Panel {
    fn summary(
        &mut self,
        dock: &mut Vec<Line<'static>>,
        width: usize,
        available: usize,
        mut summary: String,
        groups: &[String],
        hint: &str,
    ) {
        // Keep each group label together. Leave room for the editor and
        // the selected child, even when every child has a different model.
        let mut extra = available.saturating_sub(dock.len() + 8).min(3);
        let columns = width.saturating_sub(3);
        for (index, group) in groups.iter().enumerate() {
            if summary.width() + group.width() + 3 <= columns {
                summary.push_str(", ");
                summary.push_str(group);
            } else if extra > 0 {
                summary.push(',');
                self.row(dock, width, Target::Toggle, summary);
                summary = truncate(group, columns.saturating_sub(1), "…");
                extra -= 1;
            } else {
                let hidden = groups.len() - index;
                let more = if hidden == 1 {
                    ", +1 group".to_owned()
                } else {
                    format!(", +{hidden} groups")
                };
                if summary.width() + more.width() < columns {
                    summary.push_str(&more);
                } else {
                    summary = truncate(
                        &format!("{summary}, {group}"),
                        columns.saturating_sub(1),
                        "…",
                    );
                }
                break;
            }
        }
        summary.push(')');
        if summary.width() + hint.width() <= columns {
            summary.push_str(hint);
        }
        self.row(dock, width, Target::Toggle, summary);
    }
}

impl App {
    pub(super) fn active_agents(&self) -> &[ActiveAgent] {
        self.mailbox
            .as_ref()
            .map_or(&[], |summary| summary.active_agents.as_slice())
    }

    fn agent_parent(&self) -> Option<SessionId> {
        let session = self.session.as_ref()?;
        session
            .parent_id
            .filter(|_| self.agent.is_some() || self.agent_panel.opened_child == Some(session.id))
    }

    pub(super) fn refresh_agent_clock(&self) -> bool {
        self.screen == Screen::Chat
            && !self.is_working()
            && !self.active_agents().is_empty()
            && !self.dialog_open()
    }

    pub(super) fn push_agents(
        &mut self,
        dock: &mut Vec<Line<'static>>,
        width: u16,
        height: u16,
        editor_lines: u16,
    ) {
        let width = usize::from(width);
        if let Some(label) = self.migration_label(width.saturating_sub(3)) {
            let room = usize::from(height.saturating_sub(editor_lines)) >= dock.len() + 10;
            let rule = || Line::styled("─".repeat(width), role("border"));
            if room {
                dock.push(rule());
            }
            self.agent_panel
                .row(dock, width, Target::MemoryMigration, label);
            if room {
                dock.push(rule());
            }
        }
        if let Some(label) = self.wake_label(width.saturating_sub(3)) {
            self.agent_panel.row(dock, width, Target::WakeTimers, label);
        }
        let focus = self.agent_panel.focus;
        let parent = self.agent_parent();
        let children = self
            .mailbox
            .as_ref()
            .map_or(&[][..], |summary| summary.active_agents.as_slice());
        if children.is_empty() && parent.is_none() && focus.is_none() {
            return;
        }
        let hint = |action, verb| self.keymap.hints.instruction(action, verb);
        let open = hint(TuiSelectConfirm, "open");
        let close = hint(AppInterrupt, "close");
        let expand = if self.editor.is_empty() && !self.input.menu.open() {
            hint(AppAgentsFocus, "view")
        } else {
            String::new()
        };
        if let Some(id) = parent {
            let hint = if focus == Some(id) {
                &open
            } else if children.is_empty() {
                &expand
            } else {
                ""
            };
            self.agent_panel.row(
                dock,
                width,
                Target::Chat(id),
                format!("↰ Parent chat{hint} · /agents parent"),
            );
        }
        let Some(first) = children.first() else {
            if focus.is_some() && focus != parent {
                self.agent_panel.row(
                    dock,
                    width,
                    Target::Toggle,
                    format!("[-] No active sub-agents{close}"),
                );
            }
            return;
        };
        let now = self.clock.now_ms();
        let elapsed = |start| Self::elapsed_label(now.saturating_sub(start) / 1_000);
        let count = children.len();
        let mut oldest = first.started_at_ms;
        let mut phase = activity(first);
        for child in &children[1..] {
            oldest = oldest.min(child.started_at_ms);
            if phase != activity(child) {
                phase = "working";
            }
        }
        if count > 1 && phase == "running a tool" {
            phase = "running tools";
        }
        let groups = grouped(children);
        let selected = groups
            .iter()
            .flatten()
            .position(|child| focus == Some(child.agent_id));
        let expanded = focus.is_some() && focus != parent;
        let marker = if expanded { "[-]" } else { "[+]" };
        let catalog = self.models.state().map_or(&[][..], |s| s.models.as_slice());
        let labels = label::headings(&groups, catalog);
        let available = usize::from(height.saturating_sub(editor_lines));
        let times = |child: &ActiveAgent| {
            let total = elapsed(child.started_at_ms);
            if child.phase == Some(TurnPhase::WaitingForModel)
                && let Some(since) = child.model_wait_started_at_ms
                && (child.started_at_ms..=now).contains(&since)
            {
                return format!("{} wait, {total} total", elapsed(since));
            }
            format!("{total} total")
        };
        let age = if count == 1 {
            times(first)
        } else {
            format!("oldest {}", elapsed(oldest))
        };
        let summary = if count <= 3 {
            // Leave space for the marker and padding. Move the timing
            // onto the next row before shortening the names.
            let names = summary_names(&groups, width.saturating_sub(7));
            let full = format!("{marker} {names} · {phase} ({age}");
            let columns = width.saturating_sub(5); // padding, comma and closing parenthesis
            if full.width() <= columns {
                Some(full)
            } else if available > dock.len() + 8 && age.width() < columns {
                self.agent_panel
                    .row(dock, width, Target::Toggle, format!("{marker} {names}"));
                if phase.width() + age.width() + 2 <= columns {
                    Some(format!("{phase} ({age}"))
                } else {
                    Some(format!("({age}"))
                }
            } else if names.width() + age.width() + 6 <= columns {
                Some(format!("{marker} {names} ({age}"))
            } else {
                self.agent_panel
                    .row(dock, width, Target::Toggle, format!("{marker} {names}"));
                None
            }
        } else {
            let full = format!("{marker} {count} sub-agents {phase} ({age}");
            if available <= dock.len() + 8 && full.width() + labels[0].width() + 6 > width {
                Some(format!("{marker} {count} agents ({age}"))
            } else {
                Some(full)
            }
        };
        let hint = if let Some(index) = selected {
            let close = if children
                .iter()
                .any(|child| self.agent_panel.can_cancel(child))
            {
                ""
            } else {
                &close
            };
            format!(" · {}/{count}{open}{close}", index + 1)
        } else if expanded {
            format!(" · Selection ended{close}")
        } else {
            expand
        };
        if let Some(summary) = summary {
            self.agent_panel
                .summary(dock, width, available, summary, &labels, &hint);
        }
        if !expanded {
            return;
        }
        let rows = available.saturating_sub(dock.len() + 6).clamp(1, 10);
        let children: Vec<_> = groups
            .iter()
            .enumerate()
            .flat_map(|(index, group)| group.iter().map(move |child| (index, *child)))
            .collect();
        // Scroll by agent, reserving a heading at the top even when the
        // preceding members of that group have scrolled out of view.
        let mut begin = selected.unwrap_or_default();
        let mut remaining = rows.saturating_sub(2);
        while begin > 0 {
            let cost = 1 + usize::from(children[begin - 1].0 != children[begin].0);
            if cost > remaining {
                break;
            }
            remaining -= cost;
            begin -= 1;
        }
        let end = dock.len() + rows;
        let mut previous = None;
        for &(index, child) in &children[begin..] {
            if dock.len() >= end {
                break;
            }
            if rows > 1 && previous != Some(index) {
                if dock.len() + 1 >= end {
                    break;
                }
                let heading = truncate(&format!("  {}", labels[index]), width, "…");
                dock.push(Line::styled(heading, role("accent")));
                previous = Some(index);
            }
            let name = truncate(&agent_name(child), (width / 3).max(1), "…");
            let mut row = format!("{name} · {} ({})", activity(child), times(child));
            if self.agent_panel.can_cancel(child) {
                let cancel = match self.keymap.text(AppInterrupt) {
                    "escape" => "esc",
                    key => key,
                };
                let close = match self.keymap.text(TuiEditorCursorLeft) {
                    "left/ctrl+b" => "left",
                    key => key,
                };
                let exit = if close.is_empty() {
                    String::new()
                } else {
                    format!(" · {close} close")
                };
                let actions = format!("{cancel} cancel {name}{exit}");
                if row.width() + actions.width() + 6 <= width {
                    row.push_str(&format!(" · {actions}"));
                } else {
                    row = format!("{name} · {cancel} cancel{exit}");
                }
            }
            if rows == 1 {
                row.push_str(" · ");
                row.push_str(&labels[index]);
            }
            self.agent_panel
                .row(dock, width, Target::Chat(child.agent_id), row);
        }
    }

    pub(super) fn can_focus_agents(&self) -> bool {
        self.editor.is_empty()
            && !self.input.menu.open()
            && (!self.active_agents().is_empty() || self.agent_parent().is_some())
    }

    pub(super) fn toggle_agents(&mut self) {
        self.agent_panel.selected = None;
        let focus = self.agent_panel.focus.take();
        if focus.is_none() || focus == self.agent_parent() {
            self.focus = None;
            self.agent_panel.focus = self
                .active_agents()
                .first()
                .map(|a| a.agent_id)
                .or_else(|| self.agent_parent());
        }
    }

    fn open_agent_chat(&mut self, id: SessionId, actions: &mpsc::Sender<Action>) {
        let child = self.active_agents().iter().any(|a| a.agent_id == id);
        if !child && self.agent_parent() != Some(id) {
            self.agent_panel.focus = None;
            self.status = "That agent is no longer active. Use /agents to see its result.".into();
        } else if self.pending || self.switching || self.restoring_inputs {
            self.status = "Waiting for the current command before switching chats.".into();
        } else if self.send(actions, Action::AttachAgent(id)) {
            self.agent_panel.opened_child = child.then_some(id);
            self.status = "Opening chat…".into();
        }
    }

    fn agent_clicks_enabled(&self) -> bool {
        self.fullscreen && self.focus_allowed() && !self.dialog_open()
    }

    fn agent_target_at(&self, column: u16, row: u16) -> Option<Target> {
        self.agent_panel
            .hits
            .iter()
            .find(|hit| hit.row == usize::from(row) && hit.columns.contains(&usize::from(column)))
            .map(|hit| hit.target)
    }

    pub(super) fn agent_hit_at(&self, column: u16, row: u16) -> bool {
        self.agent_clicks_enabled() && self.agent_target_at(column, row).is_some()
    }

    pub(super) fn agent_click(
        &mut self,
        mouse: MouseEvent,
        actions: &mpsc::Sender<Action>,
    ) -> bool {
        if mouse.kind != MouseEventKind::Down(MouseButton::Left)
            || !mouse.modifiers.is_empty()
            || !self.agent_clicks_enabled()
        {
            return false;
        }
        match self.agent_target_at(mouse.column, mouse.row) {
            Some(Target::Toggle) => self.toggle_agents(),
            Some(Target::Chat(id)) => self.open_agent_chat(id, actions),
            Some(Target::WakeTimers) => self.open_wake_picker(),
            Some(Target::MemoryMigration) => self.open_migration(),
            Some(Target::DismissUpdateNotes) => self.dismiss_update_notes(),
            // Let the viewer handle the press without shifting the dock
            // (and the image under the pointer) before mouse release.
            None if self.image_at(mouse.column, mouse.row).is_some() => return false,
            None => {
                self.agent_panel.focus = None;
                return false;
            }
        }
        true
    }

    pub(super) fn agent_key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) -> bool {
        let Some(id) = self.agent_panel.focus else {
            return false;
        };
        if !self.focus_allowed() || self.menu_shown() || self.keymap.matches(AppClear, &key) {
            self.agent_panel.focus = None;
            return false;
        }
        match self.keymap.first_match(
            &[
                AppInterrupt,
                TuiSelectUp,
                TuiSelectDown,
                TuiSelectConfirm,
                TuiEditorCursorLeft,
                AppAgentsFocus,
            ],
            &key,
        ) {
            Some(AppInterrupt) => {
                if key.kind != KeyEventKind::Press {
                    return true;
                }
                let cancel = self
                    .active_agents()
                    .iter()
                    .any(|child| self.agent_panel.can_cancel(child));
                self.agent_panel.focus = None;
                self.agent_panel.selected = None;
                if cancel {
                    self.cancel_shown_agents(actions, Some(id));
                }
            }
            Some(TuiEditorCursorLeft | AppAgentsFocus) => {
                self.agent_panel.focus = None;
                self.agent_panel.selected = None;
            }
            Some(TuiSelectConfirm) => self.open_agent_chat(id, actions),
            Some(direction @ (TuiSelectUp | TuiSelectDown)) => {
                if key.kind != KeyEventKind::Press {
                    return true;
                }
                let parent = self.agent_parent();
                let children: Vec<_> = grouped(self.active_agents())
                    .into_iter()
                    .flatten()
                    .collect();
                let index = children.iter().position(|a| a.agent_id == id);
                let focus = if direction == TuiSelectDown {
                    let next = index.map_or(0, |i| i + 1);
                    Some(children.get(next).map_or(id, |a| a.agent_id))
                } else if parent == Some(id) {
                    None
                } else {
                    index
                        .and_then(|i| i.checked_sub(1))
                        .map(|i| children[i].agent_id)
                        .or(parent)
                };
                self.agent_panel.selected = children
                    .iter()
                    .find(|child| Some(child.agent_id) == focus)
                    .filter(|_| !self.keymap.keys(AppInterrupt).is_empty())
                    .and_then(|child| Some((child.agent_id, child.assignment_event?)));
                self.agent_panel.focus = focus;
            }
            _ if self.keymap.matches(AppImagesView, &key) => return false,
            _ => {
                self.agent_panel.focus = None;
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests;
