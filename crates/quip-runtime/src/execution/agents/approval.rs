//! One pending model decision per tool, held in memory only. The terminal
//! sees the request through the mailbox it already watches for the root.
//! A decision is neither a durable grant nor an argument a model can send.

use super::*;
use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::sync::oneshot;

#[derive(Default)]
pub(super) struct Pending(Mutex<State>);

#[derive(Default)]
struct State {
    terminals: HashMap<SessionId, Instant>,
    waiting: HashMap<SessionId, (ChildModelReview, oneshot::Sender<bool>)>,
}

impl MailViews {
    pub(crate) fn poll_review(&self, session: SessionId) -> Option<ChildModelReview> {
        let mut state = self.0.approvals.0.lock().expect("model reviews");
        state
            .terminals
            .retain(|_, last| last.elapsed() < Duration::from_secs(15));
        state.terminals.insert(session, Instant::now());
        state
            .waiting
            .get(&session)
            .map(|(request, _)| request.clone())
    }

    pub(crate) fn decide(&self, session: SessionId, id: CommandId, allow: bool) -> bool {
        self.0.approvals.decide(session, id, allow)
    }
}

struct Ticket<'a>(&'a Pending, SessionId, CommandId);
impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        self.0.decide(self.1, self.2, false);
    }
}

impl Pending {
    pub(super) fn attached(&self, session: SessionId) -> bool {
        self.0
            .lock()
            .expect("model reviews")
            .terminals
            .get(&session)
            .is_some_and(|last| last.elapsed() < Duration::from_secs(15))
    }

    fn decide(&self, session: SessionId, id: CommandId, allow: bool) -> bool {
        let mut state = self.0.lock().expect("model reviews");
        if let std::collections::hash_map::Entry::Occupied(entry) = state.waiting.entry(session)
            && entry.get().0.id == id
        {
            return entry.remove().1.send(allow).is_ok();
        }
        false
    }

    async fn ask(
        &self,
        root: SessionId,
        review: ChildModelReview,
        cancel: &Cancellation,
    ) -> std::result::Result<(), ToolError> {
        let (send, receive) = oneshot::channel();
        let id = review.id;
        {
            let mut state = self.0.lock().expect("model reviews");
            if !state
                .terminals
                .get(&root)
                .is_some_and(|last| last.elapsed() < Duration::from_secs(15))
            {
                return Err(rejected(
                    "This model requires the user's approval in the attached parent chat",
                ));
            }
            if state.waiting.contains_key(&root) {
                return Err(rejected(
                    "Another agent is already waiting for model approval",
                ));
            }
            state.waiting.insert(root, (review, send));
        }
        let _ticket = Ticket(self, root, id);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(ToolError::Refused(NOT_RUN.into())),
            answer = receive => if answer == Ok(true) { Ok(()) } else { Err(rejected("The user declined this agent")) },
            _ = tokio::time::sleep(Duration::from_secs(120)) => Err(rejected("The model approval request expired")),
        }
    }
}

pub(super) fn rejected(why: &str) -> ToolError {
    ToolError::Refused(format!(
        "Not started: {}. Do not substitute another model or search local settings. Ask the user how to proceed.",
        why.trim_end_matches('.')
    ))
}

impl Coordination {
    fn review(&self, selection: &chat_models::choice::Selection, task: &str) -> ChildModelReview {
        let provider = selection.provider.as_ref();
        let managed = self.engine_routes.is_some();
        ChildModelReview {
            id: CommandId::new(),
            model: selection.model.clone(),
            effort: selection
                .preferences
                .effort
                .clone()
                .or_else(|| {
                    selection
                        .preferences
                        .thinking
                        .map(|level| level.as_str().to_owned())
                })
                .unwrap_or_else(|| "default".into()),
            endpoint: provider.map_or_else(
                || {
                    if managed {
                        "local"
                    } else {
                        "configured OpenAI-compatible endpoint"
                    }
                    .to_owned()
                },
                |p| p.endpoint_label.clone(),
            ),
            cost: match provider.map(|p| p.billing) {
                None if !managed => "cost unknown",
                None | Some(Billing::Free) => "free",
                Some(Billing::Metered) => "metered",
                Some(Billing::Unknown) => "cost unknown",
            }
            .into(),
            task: task
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(160)
                .collect(),
        }
    }

    pub(super) async fn apply_mail(
        &self,
        actor: AgentActor,
        request: AgentRequest,
        act: Act,
        inference: &chat_models::ChatInference,
        cancellation: &Cancellation,
    ) -> std::result::Result<AgentOutcome, ToolError> {
        let settings = self.settings();
        let mut policy = self.policy(settings);
        let assignment = match &request.command {
            AgentCommand::FollowUp {
                mail: Some(mail), ..
            } => Some(&mail.body),
            AgentCommand::SendMail(mail) => Some(&mail.body),
            _ => None,
        };
        if settings.permissions != AgentPermissions::FULL
            && let Some(task) = assignment
        {
            let check = request.clone();
            let (receipt, target) = self
                .journal
                .call(move |store| {
                    if let Some(receipt) = store.replay_agent(check.id, &check.command, actor)? {
                        return Ok((Some(receipt), None));
                    }
                    Ok((None, store.child_follow_up(actor, &check)?))
                })
                .await
                .map_err(|e| refused(act, &e))?;
            if let Some(receipt) = receipt {
                return Ok(receipt);
            }
            if let Some(target) = target {
                let resolve = || inference.follow_up_selection(&target).map_err(rejected);
                let selection = resolve()?;
                if target.inherited_approval || selection.parent_model != selection.model {
                    let review = self.review(&selection, task);
                    self.approvals
                        .ask(target.root, review, cancellation)
                        .await?;
                    if selection != resolve()? {
                        return Err(rejected(
                            "The selected model changed while awaiting approval",
                        ));
                    }
                }
                policy.follow_up = Some(Box::new(target));
            }
            if settings != self.settings() {
                return Err(rejected(
                    "The agent permissions changed before sending the follow-up",
                ));
            }
        }
        if cancellation.is_cancelled() {
            return Err(ToolError::Refused(NOT_RUN.into()));
        }
        self.apply_known(actor, request, policy, act).await
    }

    pub(super) async fn select_child(
        &self,
        session: SessionId,
        actor: AgentActor,
        args: &AgentSpawnArgs,
        checkout: &SpawnCheckout<'_>,
        permissions: AgentPermissions,
    ) -> std::result::Result<quip_store::ChildModelSelection, ToolError> {
        validate_agent_model_options(args.effort.as_deref(), args.reason.as_deref())
            .map_err(rejected)?;
        let resolve = || async {
            checkout
                .inference
                .child_selection(session, &self.model, args)
                .await
                .map_err(|why| rejected(&why))
        };
        let selection = resolve().await?;
        let parent = self
            .registered(session)
            .await
            .map_err(|e| refused(Act::Start, &e))?;
        let needs_authority = selection.model != selection.parent_model
            || parent.as_ref().is_some_and(|p| p.model_approval_required);
        let bypass = permissions == AgentPermissions::FULL;
        if needs_authority && !bypass && matches!(actor, AgentActor::Session { .. }) {
            // A goal can be attended. Require the same live root terminal
            // and one-time decision, including for a nested spawner.
            let root = parent.as_ref().map_or(session, |agent| agent.root_id);
            let review = self.review(&selection, &args.objective);
            self.approvals
                .ask(root, review, &checkout.cancellation)
                .await?;
            if selection != resolve().await? {
                return Err(rejected(
                    "The selected model changed while awaiting approval",
                ));
            }
        }
        Ok(quip_store::ChildModelSelection {
            parent_revision: selection.parent_revision,
            parent_model: selection.parent_model,
            preferences: selection.preferences,
            external: selection.external,
            approved: needs_authority,
        })
    }
}
