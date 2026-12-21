//! A blocked managed turn offers a smaller context in the chat where it
//! stopped. A new attachment starts from the saved run and fresh model rows.

use super::{App, grouped, slider};
use crate::{
    app::{
        dialog::{self, Hint, Selector, SelectorKey},
        interrupt::GoalPause,
    },
    goal,
    keymap::{Action::*, Keymap, order},
    network::{
        Action,
        reduction::{Decision, Offer},
    },
    palette::role,
    transcript::{span_rows, text_rows},
};
use crossterm::event::{KeyEvent, KeyEventKind};
use quip_types::{ChatModelState, CommandId, ContextReduction, RunLease};
use ratatui::text::Line;
use tokio::sync::mpsc;

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(super) struct Review {
    pub(super) prompt: Option<Box<Prompt>>,
    dismissed: Option<RunLease>,
    saving: Option<Box<Decision>>,
    resume: Option<Box<Decision>>,
}

pub(super) struct Prompt {
    offer: Offer,
    selector: Selector,
    tick: Option<usize>,
    visible: bool,
}

impl Prompt {
    fn new(offer: Offer) -> Self {
        let reduction = &offer.reduction;
        let selector = Selector::new(
            format!("Reduce context for {} and resume?", reduction.model),
            vec![
                format!("Yes, use {} tokens", grouped(offer.suggested())),
                "No, keep the turn blocked".into(),
                "Other, choose a smaller window".into(),
            ],
        )
        .with_description(format!(
            "The {}-token window no longer fits. Reducing it may compact earlier messages.",
            grouped(reduction.requested)
        ))
        .with_selected(1);
        Self {
            offer,
            selector,
            tick: None,
            visible: false,
        }
    }

    fn rows(&self, width: u16, keys: &Keymap) -> Vec<Line<'static>> {
        let Some(index) = self.tick else {
            return self.selector.render_with(width, keys);
        };
        let choices = &self.offer.choices;
        let border = Line::styled("─".repeat(usize::from(width)), role("border"));
        let mut rows = vec![border.clone()];
        rows.extend(text_rows(
            &format!(
                "Reduce {} from {} to {} tokens and resume?",
                self.offer.reduction.model,
                grouped(self.offer.reduction.requested),
                grouped(choices[index])
            ),
            width,
            role("accent"),
        ));
        rows.extend(text_rows(
            "Earlier messages may be compacted.",
            width,
            role("muted"),
        ));
        rows.push(Line::raw(""));
        rows.push(Line::from(slider(
            choices,
            index,
            usize::from(width),
            grouped,
        )));
        rows.push(Line::raw(""));
        rows.extend(span_rows(
            &dialog::hint_spans(
                &[
                    Hint::new(keys.text(TuiEditorCursorLeft), "less"),
                    Hint::new(keys.text(TuiEditorCursorRight), "more"),
                    Hint::new(keys.text(TuiSelectConfirm), "save and resume"),
                    Hint::new(keys.text(TuiSelectCancel), "cancel"),
                ],
                "  ",
            ),
            width,
        ));
        rows.push(border);
        rows
    }
}

impl App {
    pub(in crate::app) fn reduction_open(&self) -> bool {
        self.models.reduction.prompt.is_some()
    }

    pub(in crate::app) fn reduction_visible(&mut self, visible: bool) {
        if let Some(prompt) = &mut self.models.reduction.prompt {
            prompt.visible = visible;
        }
    }

    /// Wait for the goal card to distinguish a held goal from an ordinary
    /// turn in its chat. Never offer a root-chat command in a child.
    fn reduction_ready(&self) -> bool {
        self.goal_loaded
            && !self.ephemeral
            && !self.pending
            && !self.restoring_inputs
            && !self.models.probing
            && !self.upgrade_required
            && self.connection.is_none()
            && !self.chat_settings_pending()
            && !self.older
            && self.input.goal_commands.is_empty()
            && self
                .session
                .as_ref()
                .zip(self.branch.as_ref())
                .is_some_and(|(session, branch)| {
                    !session.archived && self.can_chat(session, branch)
                })
    }

    fn current_offer(&self) -> Option<Offer> {
        let run = self.run.as_ref()?;
        let session = self.session.as_ref()?;
        if run.session_id != session.id
            || run.branch_id != session.active_branch
            || !self.reduction_ready()
        {
            return None;
        }
        Offer::new(run, self.goal.as_ref(), self.models.state()?)
    }

    pub(in crate::app) fn reduction_rows(
        &mut self,
        width: u16,
        height: u16,
        first: usize,
    ) -> Option<Vec<Line<'static>>> {
        // Take our own prompt out of the delayed-dialog check. A new
        // interaction, including a restored draft, always has priority.
        let previous = self.models.reduction.prompt.take();
        if self.run.as_ref().is_none_or(|run| {
            run.state != quip_types::RunState::Blocked
                || self.models.reduction.dismissed == Some(run.lease())
        }) || !self.can_open_delayed_dialog()
            || !self.editor.is_empty()
            || self.focus.is_some()
            || self.agent_panel.focus.is_some()
        {
            return None;
        }
        let offer = self.current_offer()?;
        let prompt = previous
            .filter(|p| p.offer == offer)
            .unwrap_or_else(|| Box::new(Prompt::new(offer)));
        let mut rows = prompt.rows(width.max(1), &self.keymap);
        self.models.reduction.prompt = Some(prompt);
        // The dock clips from the top. Leave room for its leading blank,
        // the two footer lines and the regular terminal's cursor.
        let room = usize::from(height.saturating_sub(4));
        if rows.len() > room {
            rows.retain(|row| row.width() > 0);
        }
        if rows.len() > room || rows.iter().any(|row| row.width() > usize::from(width)) {
            return Some(text_rows(
                "Enlarge the terminal to review the context change.",
                width.max(1),
                role("muted"),
            ));
        }
        if self.flashes.is_empty() {
            self.view.reduction_start = Some(first);
        }
        Some(rows)
    }

    pub(in crate::app) fn dismiss_reduction(&mut self) {
        if let Some(prompt) = self.models.reduction.prompt.take() {
            self.models.reduction.dismissed = Some(prompt.offer.lease);
        }
    }

    /// Unbound typing belongs to the composer, including the first
    /// character typed as a blocked run arrives. Only a drawn selection
    /// accepts confirmation, also after moving the slider or changing size.
    pub(in crate::app) fn reduction_key(
        &mut self,
        key: KeyEvent,
        actions: &mpsc::Sender<Action>,
    ) -> bool {
        let Some(mut prompt) = self.models.reduction.prompt.take() else {
            return false;
        };
        if !self.can_open_delayed_dialog() || !self.editor.is_empty() {
            return false;
        }
        let action = self.keymap.first_match(order::SELECT, &key).or_else(|| {
            prompt.tick.and_then(|_| {
                self.keymap.first_match(
                    &[
                        TuiEditorCursorLeft,
                        TuiEditorCursorRight,
                        TuiEditorCursorLineStart,
                        TuiEditorCursorLineEnd,
                    ],
                    &key,
                )
            })
        });
        let cancel = self.keymap.matches(AppClear, &key) || action == Some(TuiSelectCancel);
        if cancel || action.is_none() {
            self.models.reduction.dismissed = Some(prompt.offer.lease);
            return cancel;
        }
        if self.current_offer().as_ref() != Some(&prompt.offer) {
            return true;
        }
        if !prompt.visible
            || self.terminal_unfocused
            || !self.flashes.is_empty()
            || key.kind == KeyEventKind::Repeat && action == Some(TuiSelectConfirm)
        {
            self.models.reduction.prompt = Some(prompt);
            return true;
        }
        let tokens = if let Some(index) = &mut prompt.tick {
            let end = prompt.offer.choices.len() - 1;
            if action != Some(TuiSelectConfirm) {
                *index = match action {
                    Some(TuiEditorCursorLeft | TuiSelectUp) => index.saturating_sub(1),
                    Some(TuiEditorCursorRight | TuiSelectDown) => (*index + 1).min(end),
                    Some(TuiEditorCursorLineStart | TuiSelectPageUp) => 0,
                    Some(TuiEditorCursorLineEnd | TuiSelectPageDown) => end,
                    _ => *index,
                };
                prompt.visible = false;
                self.models.reduction.prompt = Some(prompt);
                return true;
            }
            prompt.offer.choices[*index]
        } else {
            match prompt.selector.key_with(key, &self.keymap) {
                SelectorKey::Confirm if prompt.selector.selected_index() == 0 => {
                    prompt.offer.suggested()
                }
                SelectorKey::Confirm if prompt.selector.selected_index() == 2 => {
                    prompt.tick = Some(prompt.offer.choices.len() - 1);
                    prompt.visible = false;
                    self.models.reduction.prompt = Some(prompt);
                    return true;
                }
                SelectorKey::Confirm => {
                    self.models.reduction.dismissed = Some(prompt.offer.lease);
                    return true;
                }
                _ => {
                    prompt.visible = false;
                    self.models.reduction.prompt = Some(prompt);
                    return true;
                }
            }
        };
        self.models.reduction.dismissed = Some(prompt.offer.lease);
        let decision = Box::new(Decision {
            request: CommandId::new(),
            offer: prompt.offer,
            tokens,
        });
        if self.send(actions, Action::ReduceContext(decision.clone())) {
            self.models.saving = true;
            self.models.reduction.saving = Some(decision);
            self.status = "Checking and saving the smaller context…".into();
        }
        true
    }

    pub(in crate::app) fn reduction_reply(
        &mut self,
        request: CommandId,
        result: Result<Box<ChatModelState>, String>,
    ) {
        let review = &mut self.models.reduction;
        if review
            .saving
            .as_ref()
            .is_none_or(|decision| decision.request != request)
        {
            return;
        }
        let decision = review.saving.take().expect("matched the pending request");
        self.models.saving = false;
        let state = match result {
            Ok(state) if decision.saved(&state) => state,
            Ok(_) => {
                self.status =
                    "Could not confirm the context change. Check /model before resuming.".into();
                return;
            }
            Err(message) => {
                self.status = crate::transcript::safe_text(&message);
                return;
            }
        };
        self.chat_models_update(
            decision.offer.session,
            Some(state),
            Some(decision.change()),
            None,
        );
        self.models.reduction.resume = Some(decision);
    }

    pub(in crate::app) fn resume_reduction(&mut self, actions: &mpsc::Sender<Action>) {
        let Some(decision) = self.models.reduction.resume.take() else {
            return;
        };
        let offer = &decision.offer;
        if !self.can_open_delayed_dialog()
            || !self.reduction_ready()
            || !self
                .models
                .state()
                .is_some_and(|state| decision.saved(state))
            || self.displayed_goal_id() != offer.goal
            || self
                .session
                .as_ref()
                .is_none_or(|session| session.id != offer.session)
        {
            return;
        }
        let Some(run) = self.run.as_ref().filter(|run| {
            run.lease() == offer.lease
                && run.session_id == offer.session
                && !run.pause_requested
                && ContextReduction::from_run(run).as_ref() == Some(&offer.reduction)
        }) else {
            return;
        };
        let action = match offer.goal {
            // ResumeRun checks whether the stopped lease is an ordinary
            // chat turn beside the goal or belongs to the goal itself.
            Some(id) => Action::Goal {
                session_id: offer.session,
                action: goal::Action::Change(Some(id), goal::Change::ResumeRun(offer.lease)),
                draft: String::new(),
            },
            None => Action::Resume(run.clone()),
        };
        if self.send(actions, action) {
            self.pending = true;
            if offer.goal.is_some() {
                self.input.goal_pause = Some(GoalPause::Starting { pause: false });
            }
            self.status = "Context saved. Resuming…".into();
        }
    }
}
