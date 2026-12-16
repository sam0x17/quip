//! Match a resolved catalog choice to the parent snapshot and child grant.

use super::*;

/// A one-time decision covers one model request and one child assignment.
/// The journal rechecks the snapshot inside the mail transaction, after
/// matching any receipt. Nothing here comes from tool arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChildFollowUp {
    pub root: SessionId,
    pub parent: ChatModelPreferences,
    pub child: ChatModelPreferences,
    pub inherited_approval: bool,
    revision: Revision,
    operation: CommandId,
    intent: String,
}

impl Store {
    pub fn child_follow_up(
        &self,
        actor: AgentActor,
        request: &AgentRequest,
    ) -> Result<Option<ChildFollowUp>> {
        let tx = self.connection.unchecked_transaction()?;
        follow_up(&tx, actor, request)
    }
}

pub(super) fn follow_up(
    tx: &Connection,
    actor: AgentActor,
    request: &AgentRequest,
) -> Result<Option<ChildFollowUp>> {
    let AgentActor::Session { id, .. } = actor else {
        return Ok(None);
    };
    let mail = match &request.command {
        AgentCommand::FollowUp {
            mail: Some(mail), ..
        } => mail,
        AgentCommand::SendMail(mail) => mail,
        _ => return Ok(None),
    };
    let child = find_agent(tx, mail.to)?;
    if matches!(request.command, AgentCommand::SendMail(_)) && mail.kind != MailKind::Redirect {
        // Ordinary mail to a failed child can independently start a paid
        // answer. Mail back to a parent still belongs to the existing job.
        if !child
            .as_ref()
            .is_some_and(|child| child.parent_id == id && child.state == AgentState::Failed)
        {
            return Ok(None);
        }
    }
    let child = child.ok_or_else(|| missing_agent(mail.to))?;
    if child.parent_id != id || mail.from != id {
        return Err(StoreError::Invalid(
            "Expected a direct child of this chat".into(),
        ));
    }
    if child.state == AgentState::Cancelled
        || (matches!(request.command, AgentCommand::FollowUp { .. })
            && mail.kind == MailKind::Question
            && child.state != AgentState::Complete)
    {
        // The command reports the existing, more specific refusal.
        return Ok(None);
    }
    Ok(Some(ChildFollowUp {
        root: child.root_id,
        parent: chat_models::load(tx, id)?,
        child: chat_models::load(tx, child.id)?,
        inherited_approval: child.model_approval_required
            || find_agent(tx, id)?.is_some_and(|parent| parent.model_approval_required),
        revision: child.revision,
        operation: request.id,
        intent: intent_hash(&(actor, &request.command))?,
    }))
}

pub(super) struct SpawnModel {
    pub model: String,
    pub approval_required: bool,
    pub preferences: ChatModelPreferences,
    pub context: Option<ContextGrant>,
}

pub(super) fn resolve(
    tx: &Connection,
    policy: &AgentPolicy,
    spec: &SpawnAgent,
    parent: Option<&AgentRecord>,
) -> Result<SpawnModel> {
    if let Some(model) = &spec.model {
        validate_text(model, 1_024, "agent model")?;
    }
    validate_agent_model_options(spec.effort.as_deref(), spec.reason.as_deref())
        .map_err(|message| StoreError::Invalid(message.into()))?;
    let current = chat_models::load(tx, spec.parent_id)?;
    let inherited_approval = parent.is_some_and(|agent| agent.model_approval_required);
    let Some(choice) = &policy.child_model else {
        // Older callers can only inherit or explicitly name the daemon
        // when it is already the parent's model. They cannot authorize a
        // change or silently discard a requested effort.
        let parent_model = current.model.as_ref().unwrap_or(&policy.model);
        if inherited_approval
            || spec.effort.is_some()
            || spec
                .model
                .as_ref()
                .is_some_and(|id| id != parent_model || id != &policy.model)
        {
            return Err(StoreError::Invalid(
                "the requested child model or effort needs a resolved selection".into(),
            ));
        }
        validate_text(&policy.model, 1_024, "agent model")?;
        let preferences = if spec.model.is_none() {
            current
        } else {
            ChatModelPreferences::default()
        };
        return local_grant(policy, spec, policy.model.clone(), false, preferences);
    };

    // Repeat the preflight checks inside registration, after any worktree
    // preparation. A grant cannot be reused after the parent changes model.
    if current.revision != choice.parent_revision
        || current
            .model
            .is_some_and(|model| model != choice.parent_model)
    {
        return Err(StoreError::Conflict(
            "the parent chat's model settings changed before the child started".into(),
        ));
    }
    let preferences = &choice.preferences;
    if preferences
        .agent_route
        .as_deref()
        .is_none_or(|route| matches!(route, AgentModelRoute::External { .. }) != choice.external)
    {
        return Err(StoreError::Invalid(
            "the child model selection has no matching provider".into(),
        ));
    }
    let model = preferences
        .model
        .as_ref()
        .ok_or_else(|| StoreError::Invalid("the child model selection has no model".into()))?;
    validate_text(model, 1_024, "agent model")?;
    validate_text(&choice.parent_model, 1_024, "parent model")?;
    let changed = model != &choice.parent_model;
    if changed && spec.model.is_none() {
        return Err(StoreError::Invalid(
            "a child without a model request must inherit its parent's model".into(),
        ));
    }
    let approval_required = inherited_approval || changed;
    if approval_required && !choice.approved {
        return Err(StoreError::Invalid(
            "this child model needs the user's approval".into(),
        ));
    }
    if let Some(request) = spec.effort.as_deref() {
        let resolved = if choice.external {
            preferences.effort.as_deref()
        } else {
            preferences.thinking.map(ReasoningLevel::as_str)
        };
        if resolved.is_none_or(|level| {
            !request.trim().eq_ignore_ascii_case("max")
                && !request.trim().eq_ignore_ascii_case(level)
        }) {
            return Err(StoreError::Invalid(
                "the child's effort was not resolved".into(),
            ));
        }
    }

    if !choice.external {
        return local_grant(
            policy,
            spec,
            model.clone(),
            approval_required,
            ChatModelPreferences {
                model: Some(model.clone()),
                agent_route: preferences.agent_route.clone(),
                thinking: preferences.thinking,
                ..Default::default()
            },
        );
    }
    // The external provider's context table never uses local engine
    // grants. Keep only this child's ceiling and effort.
    let requested = spec.context.unwrap_or_default();
    let window = preferences.context_by_model.get(model).copied();
    if window == Some(0)
        || (window.is_none() && requested != ContextRequest::Default)
        || matches!(requested, ContextRequest::Tokens(limit) if window.is_some_and(|w| w > limit))
    {
        return Err(StoreError::Invalid(
            "the provider has no matching child context window".into(),
        ));
    }
    Ok(SpawnModel {
        model: model.clone(),
        approval_required,
        preferences: ChatModelPreferences {
            model: Some(model.clone()),
            agent_route: preferences.agent_route.clone(),
            effort: preferences.effort.clone(),
            context_by_model: window
                .map(|value| (model.clone(), value))
                .into_iter()
                .collect(),
            ..Default::default()
        },
        context: window.map(|value| ContextGrant {
            requested,
            window_tokens: Some(value),
        }),
    })
}

fn local_grant(
    policy: &AgentPolicy,
    spec: &SpawnAgent,
    model: String,
    approval_required: bool,
    mut preferences: ChatModelPreferences,
) -> Result<SpawnModel> {
    let grants = match preferences.model.as_ref() {
        Some(id) if !policy.context_by_model.is_empty() => policy.context_by_model.get(id),
        _ => policy.context_grants.as_ref(),
    };
    let requested = spec.context.unwrap_or_default();
    let context = match grants {
        Some(table) => {
            let (grant, ceiling) = table.resolve(requested)?;
            preferences.context_tokens = ceiling;
            Some(grant)
        }
        None if policy.child_model.is_some() && !policy.context_by_model.is_empty() => {
            return Err(StoreError::Invalid(
                "this local model is no longer available".into(),
            ));
        }
        None if requested == ContextRequest::Default => None,
        None => {
            return Err(StoreError::Invalid(
                "this model has no child context choices".into(),
            ));
        }
    };
    preferences.revision = 0;
    preferences.scoped_models.clear();
    preferences.scoped_thinking.clear();
    preferences
        .context_by_model
        .retain(|id, _| Some(id) == preferences.model.as_ref());
    Ok(SpawnModel {
        model,
        approval_required,
        preferences,
        context,
    })
}
