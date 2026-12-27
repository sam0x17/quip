use super::*;
use quip_store::{ChildModelSelection, ContextGrantTable};

const FABLE: &str = "claude/fixture-fable";

fn fable_choice(approved: bool) -> ChildModelSelection {
    ChildModelSelection {
        parent_revision: 0,
        parent_model: "fixture-qwen".into(),
        preferences: ChatModelPreferences {
            model: Some(FABLE.into()),
            agent_route: Some(Box::new(AgentModelRoute::External {
                provider_id: ExternalProviderId::Claude,
                wire_model: "fixture-fable".into(),
                endpoint_label: "fixture.invalid".into(),
                billing: Billing::Unknown,
                via: None,
            })),
            effort: Some("max".into()),
            context_by_model: [(FABLE.into(), 1_000_000)].into(),
            ..Default::default()
        },
        external: true,
        approved,
    }
}

fn request(parent: SessionId) -> AgentRequest {
    let mut request = child_request(parent);
    let AgentCommand::Spawn(spec) = &mut request.command else {
        unreachable!()
    };
    spec.context = Some(ContextRequest::Full);
    spec.model = Some("fable".into());
    spec.effort = Some("max".into());
    spec.reason = Some("The user approved it".into());
    request
}

fn start(fixture: &mut Fixture) -> AgentRecord {
    fixture.policy.child_model = Some(fable_choice(true));
    let request = request(fixture.root);
    let outcome = fixture
        .operation(AgentActor::User, &request)
        .unwrap()
        .outcome;
    let AgentCommandResult::Agent(agent) = outcome.result else {
        unreachable!()
    };
    *agent
}

#[test]
fn registration_rechecks_model_approval_and_parent_preferences_before_writing() {
    let mut f = Fixture::new();
    let request = request(f.root);
    let AgentCommand::Spawn(spec) = &request.command else {
        unreachable!()
    };
    for selection in [None, Some(fable_choice(false))] {
        f.policy.child_model = selection;
        assert!(matches!(
            f.store
                .preflight_agent_spawn(AgentActor::User, &f.policy, spec),
            Err(StoreError::Invalid(_))
        ));
        assert!(matches!(
            f.operation(AgentActor::User, &request),
            Err(StoreError::Invalid(_))
        ));
        assert!(f.store.get_session(spec.id).is_err());
    }
    f.policy.child_model = Some(fable_choice(true));
    f.store
        .preflight_agent_spawn(AgentActor::User, &f.policy, spec)
        .unwrap();
    f.store
        .set_chat_model_preferences(
            f.root,
            ChatModelPreferences {
                thinking: Some(ReasoningLevel::Low),
                ..Default::default()
            },
            3,
        )
        .unwrap();
    assert!(matches!(
        f.operation(AgentActor::User, &request),
        Err(StoreError::Conflict(_))
    ));
    assert!(f.store.get_agent(spec.id).is_err());
    assert!(f.store.get_session(spec.id).is_err());
    assert!(
        f.store
            .replay_agent(request.id, &request.command, AgentActor::User)
            .unwrap()
            .is_none()
    );
}

#[test]
fn same_model_effort_uses_the_selected_local_grant_without_approving_a_provider_change() {
    let mut f = Fixture::new();
    let mut request = child_request(f.root);
    let AgentCommand::Spawn(spec) = &mut request.command else {
        unreachable!()
    };
    spec.effort = Some("max".into());
    spec.context = Some(ContextRequest::Full);
    assert!(matches!(
        f.operation(AgentActor::User, &request),
        Err(StoreError::Invalid(_))
    ));
    f.policy.context_grants = Some(ContextGrantTable::Stopped {
        model_limit: 65_536,
    });
    f.policy.context_by_model.insert(
        "local".into(),
        ContextGrantTable::Ready {
            fallback: false,
            offered: vec![32_768, 131_072],
            default: 32_768,
            minimum: 32_768,
            full: 131_072,
            model_limit: 131_072,
        },
    );
    f.policy.child_model = Some(ChildModelSelection {
        parent_revision: 0,
        parent_model: "local".into(),
        preferences: ChatModelPreferences {
            model: Some("local".into()),
            agent_route: Some(Box::new(AgentModelRoute::Local {
                provider: "fixture".into(),
            })),
            thinking: Some(ReasoningLevel::Xhigh),
            ..Default::default()
        },
        approved: false,
        external: false,
    });
    let result = f
        .operation(AgentActor::User, &request)
        .unwrap()
        .outcome
        .result;
    let AgentCommandResult::Agent(child) = result else {
        unreachable!()
    };
    assert_eq!(child.model, "local");
    assert!(!child.model_approval_required);
    assert_eq!(child.context.unwrap().window_tokens, Some(131_072));
    let preferences = f.store.chat_model_preferences(child.id).unwrap();
    assert_eq!(preferences.model.as_deref(), Some("local"));
    assert!(matches!(
        preferences.agent_route.as_deref(),
        Some(AgentModelRoute::Local { provider }) if provider == "fixture"
    ));
    assert_eq!(preferences.thinking, Some(ReasoningLevel::Xhigh));
    assert_eq!(preferences.context_tokens, Some(131_072));
    assert_eq!(preferences.effort, None);
    let view = f.policy.mail_view();
    let summary = f.store.mailbox_summary(f.root, view, 3).unwrap();
    assert_eq!(summary.active_agents[0].effort.as_deref(), Some("xhigh"));
}

#[test]
fn a_cross_model_child_cannot_pass_its_approval_to_a_grandchild() {
    let mut f = Fixture::new();
    let child = start(&mut f);
    f.reopen();
    let claimed = f
        .store
        .claim_agent_turn(child.id, &f.policy.model, 3)
        .unwrap()
        .unwrap();
    let actor = AgentActor::Session {
        id: child.id,
        lease: claimed.run.lease(),
    };
    let request = child_request(child.id);
    let mut nested = fable_choice(false);
    nested.parent_model = FABLE.into();
    for selection in [None, Some(nested.clone())] {
        f.policy.child_model = selection;
        assert!(matches!(
            f.operation(actor, &request),
            Err(StoreError::Invalid(_))
        ));
    }
    nested.approved = true;
    f.policy.child_model = Some(nested);
    let AgentCommandResult::Agent(grandchild) =
        f.operation(actor, &request).unwrap().outcome.result
    else {
        unreachable!()
    };
    assert!(grandchild.model_approval_required);
    assert_eq!(grandchild.model, FABLE);
}

#[test]
fn external_work_mail_and_interrupted_answers_use_the_persisted_selection() {
    let mut f = Fixture::new();
    f.policy.engine_available = false;
    f.policy.provider_wakes = true;
    let view = f.policy.mail_view();
    f.policy.context_grants = Some(ContextGrantTable::Stopped {
        model_limit: 65_536,
    });
    let child = start(&mut f);
    assert!(child.model_approval_required);
    assert_eq!(child.model, FABLE);
    assert_eq!(
        child.context,
        Some(ContextGrant {
            fallback: false,
            requested: ContextRequest::Full,
            window_tokens: Some(1_000_000),
        })
    );
    f.policy.child_model = None;
    f.reopen();
    assert_eq!(
        f.store.chat_model_preferences(child.id).unwrap(),
        fable_choice(true).preferences
    );
    assert!(!f.store.agent_can_dispatch(f.root, view).unwrap());
    assert!(f.store.agent_can_dispatch(child.id, view).unwrap());
    assert!(
        !f.store
            .agent_can_dispatch(child.id, quip_store::MailView::STOPPED)
            .unwrap()
    );
    let work = f
        .store
        .claim_agent_turn(child.id, &f.policy.model, 3)
        .unwrap()
        .unwrap();
    run_state(&mut f, work.run.lease(), RunState::Completed);
    let running = f.store.get_agent(child.id).unwrap();
    f.operation(
        AgentActor::Controller,
        &change(&running, AgentState::Complete),
    )
    .unwrap();
    f.store.settle_agent_turn(work.run.id, 10).unwrap();
    let envelope = accepted(
        f.operation(
            AgentActor::User,
            &send(f.root, child.id, MailKind::Question, None, "Which?"),
        )
        .unwrap(),
    );
    assert_eq!(envelope.delivery.unwrap().decision, DeliveryDecision::Wake);
    assert!(
        f.store
            .mailbox_summary(child.id, view, 10)
            .unwrap()
            .held
            .is_none()
    );
    let answering = f
        .store
        .claim_agent_turn(child.id, &f.policy.model, 11)
        .unwrap()
        .unwrap();
    assert!(answering.answer.is_some());
    f.reopen();
    f.store.recover_interrupted(12).unwrap();
    assert!(f.store.agent_can_dispatch(child.id, view).unwrap());
    let resumed = f
        .store
        .claim_agent_turn(child.id, &f.policy.model, 13)
        .unwrap()
        .unwrap();
    assert_eq!(resumed.run.id, answering.run.id);
    assert!(resumed.answer.is_some());
    assert_eq!(resumed.agent.unwrap().model, FABLE);
    let page = f.store.agent_list_page(f.root, None, 1).unwrap();
    assert_eq!(page[0].state, AgentState::Complete);
    assert_eq!(page[0].effort.as_deref(), Some("max"));
    assert!(
        f.store
            .mailbox_summary(f.root, view, 13)
            .unwrap()
            .active_agents
            .is_empty()
    );
}

#[test]
fn agent_list_follows_model_changes_without_rewriting_the_spawn_receipt() {
    let mut f = Fixture::new();
    f.policy.child_model = Some(fable_choice(true));
    let request = request(f.root);
    let receipt = f.operation(AgentActor::User, &request).unwrap().outcome;
    let AgentCommandResult::Agent(child) = &receipt.result else {
        unreachable!()
    };
    let mut prefs = f.store.chat_model_preferences(child.id).unwrap();
    prefs.model = Some("codex/local".into());
    prefs.agent_route = Some(Box::new(AgentModelRoute::Local {
        provider: "fixture".into(),
    }));
    // The provider's old effort must not override the new local level.
    assert_eq!(prefs.effort.as_deref(), Some("max"));
    prefs.thinking = Some(ReasoningLevel::Low);
    f.store
        .set_chat_model_preferences(child.id, prefs, 5)
        .unwrap();
    f.reopen();
    let page = f.store.agent_list_page(f.root, None, 1).unwrap();
    let [entry] = page.as_slice() else {
        panic!("expected one child")
    };
    assert_eq!(entry.id, child.id);
    assert_eq!(entry.model, "codex/local");
    assert_eq!(entry.effort.as_deref(), Some("low"));
    assert_eq!(entry.state, AgentState::Pending);
    assert_eq!(entry.permissions, child.permissions);
    assert_eq!(entry.workspace, child.workspace);
    assert!(
        f.store
            .agent_list_page(f.root, Some(entry.id), 1)
            .unwrap()
            .is_empty()
    );
    assert_eq!(child.model, FABLE);
    assert_eq!(f.store.list_agents(f.root, None, 1).unwrap()[0], **child);
    assert_eq!(
        f.store
            .replay_agent(request.id, &request.command, AgentActor::User)
            .unwrap(),
        Some(receipt)
    );
}

#[test]
fn active_window_uses_only_the_selected_provider_ceiling() {
    let mut f = Fixture::new();
    let child = start(&mut f);
    let window = |f: &Fixture| {
        f.store
            .mailbox_summary(f.root, f.policy.mail_view(), 6)
            .unwrap()
            .active_agents[0]
            .context_tokens
    };
    assert_eq!(window(&f), Some(1_000_000));
    let mut prefs = f.store.chat_model_preferences(child.id).unwrap();
    prefs.context_tokens = Some(32_768);
    prefs.context_by_model.insert("codex/other".into(), 100_000);
    prefs.context_by_model.insert(FABLE.into(), 400_000);
    let mut prefs = f
        .store
        .set_chat_model_preferences(child.id, prefs, 3)
        .unwrap();
    assert_eq!(window(&f), Some(400_000));
    prefs.context_by_model.remove(FABLE);
    f.store
        .set_chat_model_preferences(child.id, prefs, 4)
        .unwrap();
    assert_eq!(window(&f), None);
}

#[test]
fn stopped_local_engine_rechecks_the_current_destination_at_claim() {
    use quip_store::AgentClaim;
    let mut f = Fixture::new();
    let child = start(&mut f);
    f.policy.engine_available = false;
    f.policy.provider_wakes = true;
    let view = f.policy.mail_view();
    assert!(f.store.agent_can_dispatch(child.id, view).unwrap());
    let summary = f.store.mailbox_summary(f.root, view, 2).unwrap();
    assert_eq!(summary.active_agents[0].effort.as_deref(), Some("max"));

    // A switch made after the scheduler listed this child must prevent
    // the claim. A local route wins over an external-looking spelling.
    let mut preferences = f.store.chat_model_preferences(child.id).unwrap();
    preferences.model = Some("codex/local".into());
    preferences.thinking = Some(ReasoningLevel::Low);
    preferences.agent_route = Some(Box::new(AgentModelRoute::Local {
        provider: "fixture".into(),
    }));
    let mut preferences = f
        .store
        .set_chat_model_preferences(child.id, preferences, 3)
        .unwrap();
    for busy in [false, true] {
        assert_eq!(
            f.store
                .try_claim_scheduled_turn(child.id, &f.policy.model, view, busy, 4)
                .unwrap(),
            AgentClaim::Idle
        );
    }
    assert_eq!(f.store.get_agent(child.id).unwrap(), child);
    assert!(f.store.active_run(child.id).unwrap().is_none());
    let summary = f.store.mailbox_summary(f.root, view, 4).unwrap();
    assert_eq!(summary.active_agents[0].effort.as_deref(), Some("low"));
    assert_eq!(summary.active_agents[0].context_tokens, None);

    preferences.model = Some("codex/fixture".into());
    preferences.effort = Some("high".into());
    preferences.agent_route = Some(Box::new(AgentModelRoute::External {
        provider_id: ExternalProviderId::Codex,
        wire_model: "fixture".into(),
        endpoint_label: "fixture.invalid".into(),
        billing: Billing::Unknown,
        via: None,
    }));
    f.store
        .set_chat_model_preferences(child.id, preferences, 5)
        .unwrap();
    f.reopen();
    assert!(
        matches!(f.store.try_claim_scheduled_turn(child.id, &f.policy.model, view, false, 6).unwrap(),
        AgentClaim::Started(claim) if claim.run.session_id == child.id)
    );
    let summary = f.store.mailbox_summary(f.root, view, 6).unwrap();
    let [row] = summary.active_agents.as_slice() else {
        panic!("expected the switched child");
    };
    assert_eq!(row.agent_id, child.id);
    assert_eq!(row.model.as_deref(), Some("codex/fixture"));
    assert_eq!(row.context_tokens, None);
    assert_eq!(row.effort.as_deref(), Some("high"));
    let (card, _) = f.store.picker_card(child.id, view, 6).unwrap();
    assert_eq!(Some(card.agent.unwrap().model), row.model);
    let page = f.store.agent_list_page(f.root, None, 1).unwrap();
    assert_eq!(Some(page[0].model.as_str()), row.model.as_deref());
    assert_eq!(page[0].effort, row.effort);
    assert_eq!(f.store.get_agent(child.id).unwrap().model, FABLE);
}

#[test]
fn a_missing_child_selection_never_falls_back_to_the_daemon() {
    let mut f = Fixture::new();
    let child = start(&mut f);
    rusqlite::Connection::open(&f.path)
        .unwrap()
        .execute(
            "DELETE FROM chat_model_preferences WHERE session_id = ?1",
            [child.id.to_string()],
        )
        .unwrap();
    assert_eq!(f.store.agent_card(child.id).unwrap().unwrap().model, FABLE);
    let page = f.store.agent_list_page(f.root, None, 1).unwrap();
    assert_eq!(page[0].model, FABLE);
    assert_eq!(page[0].effort, None);
    assert!(matches!(
        f.store.claim_agent_turn(child.id, &f.policy.model, 3),
        Err(StoreError::Conflict(_))
    ));
    assert!(f.store.active_run(child.id).unwrap().is_none());
    assert_eq!(f.store.get_agent(child.id).unwrap(), child);
}

#[test]
fn recovery_matches_the_raw_alias_and_effort_even_after_resolution() {
    let mut f = Fixture::new();
    let lease = f.run(f.root, f.branch);
    let actor = AgentActor::Session { id: f.root, lease };
    f.policy.child_model = Some(fable_choice(true));
    let mut calls = Vec::new();
    for (alias, effort) in [("fable", "max"), (FABLE, "max"), ("fable", "low")] {
        let mut request = request(f.root);
        let AgentCommand::Spawn(spec) = &mut request.command else {
            unreachable!()
        };
        let call = tool_call(
            &mut f,
            lease,
            "agent_spawn",
            serde_json::json!({
                "objective": spec.objective, "name": spec.name, "workspace": "research",
                "model": alias, "effort": effort, "reason": spec.reason, "context": "full"
            }),
            EffectKind::Mutating,
        );
        request.id = CommandId(call.0);
        spec.id = SessionId(call.0);
        spec.branch_id = BranchId(call.0);
        let outcome = f.operation(actor, &request).unwrap().outcome;
        calls.push((call, request, outcome));
    }
    f.reopen();
    f.policy.child_model = None;
    f.store.recover_interrupted(13).unwrap();
    let (call, request, outcome) = &calls[0];
    let recovered = f.store.get_tool(*call).unwrap();
    assert_eq!(recovered.state, ToolState::Settled);
    assert_eq!(
        recovered.outcome.unwrap().structured_content,
        serde_json::to_value(outcome).unwrap()
    );
    let replay = f.operation(actor, request).unwrap();
    assert_eq!(replay.disposition, CommandDisposition::Replayed);
    assert_eq!(&replay.outcome, outcome);
    for (call, _, _) in &calls[1..] {
        assert_eq!(
            f.store.get_tool(*call).unwrap().state,
            ToolState::OutcomeUnknown
        );
    }
}

#[test]
fn a_follow_up_approval_cannot_cover_a_different_request_assignment_or_route() {
    let mut f = Fixture::new();
    let child = start(&mut f);
    f.policy.child_model = None;
    f.policy.root_permissions.shell = false;
    let parent = f.root;
    let actor = AgentActor::Session {
        id: parent,
        lease: f.run(parent, f.branch),
    };
    let work = send(
        parent,
        child.id,
        MailKind::Redirect,
        None,
        "Review the parser",
    );
    let grant = |f: &mut Fixture| {
        let target = f.store.child_follow_up(actor, &work).unwrap().unwrap();
        assert!(target.inherited_approval);
        f.policy.follow_up = Some(Box::new(target));
    };
    assert!(matches!(
        f.operation(actor, &work),
        Err(StoreError::Conflict(_))
    ));
    grant(&mut f);
    let mut changed = work.clone();
    let AgentCommand::SendMail(mail) = &mut changed.command else {
        unreachable!()
    };
    mail.body = "Do something else".into();
    assert!(matches!(
        f.operation(actor, &changed),
        Err(StoreError::Conflict(_))
    ));
    for id in [child.id, parent] {
        let prefs = f.store.chat_model_preferences(id).unwrap();
        f.store
            .set_chat_model_preferences(
                id,
                ChatModelPreferences {
                    effort: Some("high".into()),
                    ..prefs
                },
                4,
            )
            .unwrap();
        assert!(matches!(
            f.operation(actor, &work),
            Err(StoreError::Conflict(_))
        ));
        grant(&mut f);
    }
    let current = f.store.get_agent(child.id).unwrap();
    f.operation(
        AgentActor::Controller,
        &change(&current, AgentState::Complete),
    )
    .unwrap();
    assert!(matches!(
        f.operation(actor, &work),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(f.store.mailbox_cursor(child.id).unwrap().accepted, 0);
    grant(&mut f);
    let result = f.operation(actor, &work).unwrap();
    assert_eq!(
        f.store.get_agent(child.id).unwrap().objective,
        "Review the parser"
    );
    f.policy.follow_up = None;
    let again = f.operation(actor, &work).unwrap();
    assert_eq!(again.disposition, CommandDisposition::Replayed);
    assert_eq!(again.outcome, result.outcome);
    assert_eq!(f.store.mailbox_cursor(child.id).unwrap().accepted, 1);
}

#[test]
fn only_explicit_reopening_can_start_a_failed_external_child_and_needs_review() {
    for kind in [MailKind::Question, MailKind::Redirect] {
        let mut f = Fixture::new();
        let child = start(&mut f);
        f.policy.child_model = None;
        f.policy.root_permissions.shell = false;
        let parent = f.root;
        let actor = AgentActor::Session {
            id: parent,
            lease: f.run(parent, f.branch),
        };
        f.operation(AgentActor::Controller, &change(&child, AgentState::Failed))
            .unwrap();
        let failed = f.store.get_agent(child.id).unwrap();
        let note = send(parent, child.id, MailKind::Update, None, "Thanks.");
        assert!(f.store.child_follow_up(actor, &note).unwrap().is_none());
        let sent = accepted(f.operation(actor, &note).unwrap());
        assert_eq!(sent.delivery.unwrap().decision, DeliveryDecision::Queued);
        let question = send(parent, child.id, MailKind::Question, None, "Why?");
        assert!(f.store.child_follow_up(actor, &question).unwrap().is_none());
        let error = f.operation(actor, &question).unwrap_err();
        assert!(error.to_string().contains("agent_follow_up"));
        assert!(!f.store.agent_wake_pending(child.id).unwrap());

        let work = if kind == MailKind::Question {
            let AgentCommand::SendMail(mail) = question.command else {
                unreachable!()
            };
            AgentRequest {
                id: CommandId::new(),
                command: AgentCommand::FollowUp {
                    id: child.id,
                    mail: Some(mail),
                },
            }
        } else {
            send(parent, child.id, kind, None, "Try a different fixture")
        };
        assert!(matches!(
            f.operation(actor, &work),
            Err(StoreError::Conflict(_))
        ));
        assert_eq!(f.store.mailbox_cursor(child.id).unwrap().accepted, 1);
        let target = f.store.child_follow_up(actor, &work).unwrap().unwrap();
        assert!(target.inherited_approval);
        f.policy.follow_up = Some(Box::new(target));
        let granted = f.operation(actor, &work).unwrap();
        f.policy.follow_up = None;
        f.reopen();
        let replay = f.operation(actor, &work).unwrap();
        assert_eq!(replay.disposition, CommandDisposition::Replayed);
        assert_eq!(replay.outcome, granted.outcome);
        assert_eq!(f.store.mailbox_cursor(child.id).unwrap().accepted, 2);
        let after = f.store.get_agent(child.id).unwrap();
        if kind == MailKind::Question {
            assert_eq!(after, failed);
            assert!(f.store.agent_wake_pending(child.id).unwrap());
        } else {
            assert_eq!(after.state, AgentState::Pending);
            assert_ne!(after.assignment_event, failed.assignment_event);
        }
    }
}
