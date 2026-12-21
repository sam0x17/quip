//! A context edit may restart a single blocked turn. Its reply has its own
//! identity so a model refresh, even one showing the chosen size after a
//! lost reply, can never stand in for a successful save.

use super::{Update, Worker};
use crate::TuiError;
use quip_types::{
    BranchId, ChatModelChange, ChatModelState, ChatModelUpdate, ClientAction, CommandId,
    ContextReduction, GoalCard, GoalId, GoalStatusKind, Run, RunLease, ServerResult, SessionId,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Offer {
    pub session: SessionId,
    branch: BranchId,
    pub lease: RunLease,
    pub goal: Option<GoalId>,
    pub reduction: ContextReduction,
    pub choices: Vec<u64>,
    automatic: u64,
}

impl Offer {
    pub(crate) fn suggested(&self) -> u64 {
        *self.choices.last().expect("offers have at least one size")
    }

    pub(crate) fn new(run: &Run, goal: Option<&GoalCard>, state: &ChatModelState) -> Option<Self> {
        let reduction = ContextReduction::from_run(run)?;
        let goal = match goal.filter(|card| !card.status.is_terminal()) {
            Some(card)
                if matches!(
                    card.status,
                    GoalStatusKind::Blocked | GoalStatusKind::Paused
                ) =>
            {
                Some(card.id?)
            }
            Some(_) => return None,
            None => None,
        };
        let model = state
            .models
            .iter()
            .find(|model| model.id == reduction.model)?;
        model.local.as_ref()?;
        if run.pause_requested
            || run.session_id != state.session_id
            || model.external.is_some()
            || state.display.model != reduction.model
            || state.preferences.revision != reduction.revision
            // An old irregular size can fit between ticks again. A
            // separate full-window choice does not raise the ordinary limit.
            || state.context_choices.iter().any(|&tokens| {
                tokens == reduction.requested || (tokens > reduction.requested && tokens != quip_types::FULL_CONTEXT_TOKENS)
            })
            || model
                .context
                .as_ref()
                .is_some_and(|own| own.choices != state.context_choices)
        {
            return None;
        }
        // The held reason describes the original bottleneck. Rebuild
        // the ticks from the current measurements on every refresh,
        // including partial recovery before the user answers.
        let choices = state
            .context_choices
            .iter()
            .copied()
            .filter(|&tokens| tokens > 0 && tokens < reduction.requested)
            .collect::<Vec<_>>();
        if choices.is_empty() || !choices.windows(2).all(|pair| pair[0] < pair[1]) {
            return None;
        }
        Some(Self {
            session: run.session_id,
            branch: run.branch_id,
            lease: run.lease(),
            goal,
            reduction,
            choices,
            automatic: model
                .context
                .as_ref()
                .map_or(state.context_limit, |context| context.default),
        })
    }
}

#[derive(Clone)]
pub(crate) struct Decision {
    pub request: CommandId,
    pub offer: Offer,
    pub tokens: u64,
}

impl Decision {
    pub(crate) fn change(&self) -> ChatModelChange {
        ChatModelChange::Context(Some(self.tokens))
    }

    /// Saving the automatic size clears the override. Even that decision
    /// advances the revision when the previous window was implicit.
    pub(crate) fn saved(&self, state: &ChatModelState) -> bool {
        let reduction = &self.offer.reduction;
        state.session_id == self.offer.session
            && state.display.model == reduction.model
            && state.display.context_tokens == self.tokens
            && reduction.revision.checked_add(1) == Some(state.preferences.revision)
            && state
                .preferences
                .context_tokens
                .unwrap_or(self.offer.automatic)
                == self.tokens
            && state.context_choices.contains(&self.tokens)
            && state.models.iter().any(|model| {
                model.id == reduction.model
                    && model.local.is_some()
                    && model.external.is_none()
                    && model.context.as_ref().is_none_or(|own| {
                        own.choices.contains(&self.tokens) && own.default == self.offer.automatic
                    })
            })
    }
}

fn changed() -> TuiError {
    TuiError::Message(
        "The chat, turn or context choices changed. Check /model before resuming.".into(),
    )
}

impl Worker {
    pub(super) async fn reduce_context(&mut self, decision: Decision) {
        let session_id = decision.offer.session;
        let result = match self.save_reduction(&decision).await {
            Ok(state) => Ok(Box::new(state)),
            Err(error) => Err(self.said(&error).await),
        };
        let refresh = result.is_err();
        self.emit(Update::ReducedContext {
            request: decision.request,
            result,
        })
        .await;
        // A lost write reply can still mean the change landed. Only
        // refresh the panel in that case, never retry the edit or resume.
        if refresh
            && self.pending_attach.is_none()
            && self
                .attached
                .as_ref()
                .is_some_and(|session| session.id == session_id)
        {
            self.chat_models(session_id, None, false).await;
        }
    }

    async fn save_reduction(&mut self, decision: &Decision) -> Result<ChatModelState, TuiError> {
        let offer = &decision.offer;
        let session_id = offer.session;
        if self.pending_attach.is_some()
            || self.pending.is_some()
            || self.summary.is_some()
            || self.attached.as_ref().is_none_or(|session| {
                session.id != session_id
                    || session.active_branch != offer.branch
                    || session.archived
            })
            || !offer.choices.contains(&decision.tokens)
        {
            return Err(changed());
        }
        // A capacity refresh does not have to change the saved preference
        // revision. Ask again immediately before the revision-checked edit.
        let ServerResult::ChatModels(before) =
            self.ask(ClientAction::GetChatModels { session_id }).await?
        else {
            return Err(changed());
        };
        let ServerResult::GoalCard(goal) =
            self.ask(ClientAction::GetGoalCard { session_id }).await?
        else {
            return Err(changed());
        };
        let run = self.active_run(session_id).await?.ok_or_else(changed)?;
        if Offer::new(&run, goal.as_ref(), &before).as_ref() != Some(offer) {
            return Err(changed());
        }
        let update = ChatModelUpdate {
            session_id,
            expected_revision: offer.reduction.revision,
            change: decision.change(),
        };
        let ServerResult::ChatModels(saved) = self.ask(ClientAction::SetChatModels(update)).await?
        else {
            return Err(changed());
        };
        if !decision.saved(&saved) || self.active_run(session_id).await?.as_ref() != Some(&run) {
            return Err(changed());
        }
        let ServerResult::ChatModels(current) =
            self.ask(ClientAction::GetChatModels { session_id }).await?
        else {
            return Err(changed());
        };
        if !decision.saved(&current) || saved.preferences != current.preferences {
            return Err(changed());
        }
        Ok(current)
    }
}
