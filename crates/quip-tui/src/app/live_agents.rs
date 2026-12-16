//! Direct children in the existing mailbox poll. Selection follows an ID,
//! never a row number that could be reused as agents finish.
use super::{Action, App, Screen, agents, render::truncate, safe_text};
use crate::{keymap::Action::*, palette::role};
use crossterm::event::{KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use quip_types::{ActiveAgent, Session, SessionId, TurnPhase};
use ratatui::text::Line;
use tokio::sync::mpsc;
use unicode_width::UnicodeWidthStr;

#[derive(Default)]
pub(super) struct Panel {
    pub(super) focus: Option<SessionId>,
    opened_child: Option<SessionId>,
    hits: Vec<Hit>,
}

#[derive(Clone, Copy)]
enum Target {
    Toggle,
    Chat(SessionId),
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
        self.clear_hits();
    }

    pub(super) fn clear_hits(&mut self) {
        self.hits.clear();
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
        } else if matches!(target, Target::Toggle) {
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

impl App {
    fn active_agents(&self) -> &[ActiveAgent] {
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
        let plural = if count == 1 { "" } else { "s" };
        let mut oldest = first.started_at_ms;
        let mut phase = activity(first);
        for child in &children[1..] {
            oldest = oldest.min(child.started_at_ms);
            if phase != activity(child) {
                phase = "active";
            }
        }
        if count > 1 && phase == "running a tool" {
            phase = "running tools";
        }
        let selected = children
            .iter()
            .position(|child| focus == Some(child.agent_id));
        let expanded = focus.is_some() && focus != parent;
        let marker = if expanded { "[-]" } else { "[+]" };
        let summary = format!(
            "{marker} {count} sub-agent{plural} {phase} ({})",
            elapsed(oldest)
        );
        let hint = if let Some(index) = selected {
            format!(" · {}/{count}{open}{close}", index + 1)
        } else if expanded {
            format!(" · Selection ended{close}")
        } else {
            expand
        };
        self.agent_panel
            .row(dock, width, Target::Toggle, summary + &hint);
        if !expanded {
            return;
        }
        let rows = usize::from(height.saturating_sub(editor_lines))
            .saturating_sub(dock.len() + 6)
            .clamp(1, 8);
        let begin = selected.unwrap_or_default().saturating_sub(rows - 1);
        for child in children.iter().skip(begin).take(rows) {
            let mut name = one_line(&child.name);
            if name.is_empty() {
                name = agents::short(child.agent_id);
            }
            let name = truncate(&name, (width / 3).max(1), "…");
            let mut label = format!(
                "{name} · {} ({})",
                activity(child),
                elapsed(child.started_at_ms)
            );
            if let Some(model) = &child.model {
                label.push_str(" · ");
                label.push_str(&one_line(model));
            }
            self.agent_panel
                .row(dock, width, Target::Chat(child.agent_id), label);
        }
    }

    pub(super) fn can_focus_agents(&self) -> bool {
        self.editor.is_empty()
            && !self.input.menu.open()
            && (!self.active_agents().is_empty() || self.agent_parent().is_some())
    }

    pub(super) fn toggle_agents(&mut self) {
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
        } else if self.send(actions, Action::Attach(id)) {
            self.agent_panel.opened_child = child.then_some(id);
            self.status = "Opening chat…".into();
        }
    }

    pub(super) fn agent_click(
        &mut self,
        mouse: MouseEvent,
        actions: &mpsc::Sender<Action>,
    ) -> bool {
        if !self.fullscreen
            || mouse.kind != MouseEventKind::Down(MouseButton::Left)
            || !mouse.modifiers.is_empty()
            || !self.focus_allowed()
            || self.dialog_open()
        {
            return false;
        }
        let hit = self
            .agent_panel
            .hits
            .iter()
            .find(|hit| {
                hit.row == usize::from(mouse.row)
                    && hit.columns.contains(&usize::from(mouse.column))
            })
            .map(|hit| hit.target);
        match hit {
            Some(Target::Toggle) => self.toggle_agents(),
            Some(Target::Chat(id)) => self.open_agent_chat(id, actions),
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
        if !self.focus_allowed() || self.dialog_open() || self.keymap.matches(AppClear, &key) {
            self.agent_panel.focus = None;
            return false;
        }
        match self.keymap.first_match(
            &[
                AppInterrupt,
                TuiSelectUp,
                TuiSelectDown,
                TuiSelectConfirm,
                AppAgentsFocus,
            ],
            &key,
        ) {
            Some(AppInterrupt | AppAgentsFocus) => self.agent_panel.focus = None,
            Some(TuiSelectConfirm) => self.open_agent_chat(id, actions),
            Some(direction @ (TuiSelectUp | TuiSelectDown)) => {
                let parent = self.agent_parent();
                let children = self.active_agents();
                let index = children.iter().position(|a| a.agent_id == id);
                self.agent_panel.focus = if direction == TuiSelectDown {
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
            }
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
