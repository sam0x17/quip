use super::*;
use quip_store::{SecretFacts, SecretInvocation, SecretParticipant, SecretScope};
use quip_types::secret_use::{
    ASK, Actor, Call, GitHubRepository, Handoff, Operation, REQUEST, RUN, Reference, Request,
    SHARE, Share, WAIT,
};

fn actor(session: SessionId, lease: RunLease) -> SecretParticipant {
    SecretParticipant { session, lease }
}

fn root(f: &mut Fixture) -> SecretParticipant {
    actor(f.root, f.run(f.root, f.branch))
}

fn assigned(f: &mut Fixture, parent: SessionId) -> AgentRecord {
    let mut spawn = child_request(parent);
    let AgentCommand::Spawn(spec) = &mut spawn.command else {
        unreachable!()
    };
    spec.permissions = AgentPermissions::FULL;
    spec.workspace = AgentWorkspace::Shared;
    let AgentCommandResult::Agent(child) = f
        .operation(AgentActor::User, &spawn)
        .unwrap()
        .outcome
        .result
    else {
        panic!("child")
    };
    *child
}

fn child(f: &mut Fixture, parent: SessionId) -> SecretParticipant {
    let child = assigned(f, parent);
    actor(child.id, f.run_agent(&child))
}

fn action() -> Operation {
    Operation::LatestWorkflowRun {
        repository: GitHubRepository::new("fixture", "checks").unwrap(),
    }
}

fn own() -> Call {
    Call::Request(Request {
        action: action(),
        reference: None,
    })
}

fn share(recipient: SessionId) -> Call {
    Call::Share(Share {
        action: action(),
        reference: Reference::new(CommandId::new(), std::num::NonZeroU64::MIN),
        recipient,
    })
}

fn request(proposal: &Call) -> Call {
    let Call::Share(share) = proposal else {
        panic!("expected share")
    };
    Call::Request(Request {
        action: share.action.clone(),
        reference: Some(share.reference.clone()),
    })
}

fn scope(f: &Fixture, caller: SecretParticipant) -> quip_store::Result<SecretScope> {
    f.store.secret_scope(caller, &ToolSettings::default())
}

fn begin(f: &mut Fixture, caller: SecretParticipant, call: &Call) -> ToolInvocationId {
    tool_call(
        f,
        caller.lease,
        call.name(),
        call.arguments(),
        EffectKind::Mutating,
    )
}

fn facts(
    f: &Fixture,
    caller: SecretParticipant,
    relative: Option<SecretParticipant>,
    id: ToolInvocationId,
    call: &Call,
) -> quip_store::Result<SecretFacts> {
    facts_with(f, caller, relative, id, call, &ToolSettings::default())
}

fn facts_with(
    f: &Fixture,
    caller: SecretParticipant,
    relative: Option<SecretParticipant>,
    id: ToolInvocationId,
    call: &Call,
    settings: &ToolSettings,
) -> quip_store::Result<SecretFacts> {
    f.store.secret_facts(
        SecretInvocation {
            caller,
            relative,
            invocation: id,
            call_id: &id.to_string(),
            call,
        },
        settings,
    )
}

#[test]
fn ask_requires_the_root_alone_and_the_exact_started_tool() {
    let mut f = Fixture::new();
    let r = root(&mut f);
    let a = child(&mut f, r.session);
    let generated = scope(&f, r).unwrap();
    assert!(generated.allows(ASK));
    assert!(!scope(&f, a).unwrap().allows(ASK));
    let id = begin(&mut f, r, &Call::Ask);
    let live = facts(&f, r, None, id, &Call::Ask).unwrap();
    assert!(live.matches_scope(&generated));
    assert!(facts(&f, r, Some(a), id, &Call::Ask).is_err());
    assert!(facts(&f, r, None, id, &own()).is_err());
    let disabled = ToolSettings {
        exclude: vec![ASK.into()],
        ..Default::default()
    };
    assert!(facts_with(&f, r, None, id, &Call::Ask, &disabled).is_err());
    settle_wait_call(&mut f, r.lease, id);
    assert!(facts(&f, r, None, id, &Call::Ask).is_err());
    let id = begin(&mut f, a, &Call::Ask);
    assert!(facts(&f, a, None, id, &Call::Ask).is_err());
    assert!(facts(&f, a, Some(r), id, &Call::Ask).is_err());
}

#[test]
fn root_request_is_bound_to_the_exact_started_tool_and_lease() {
    let mut f = Fixture::new();
    let r = root(&mut f);
    let before_generation = version(&f);
    let generated = scope(&f, r).unwrap();
    assert_eq!(generated.root(), r.session);
    assert_eq!(generated.caller(), r);
    assert_eq!(generated.ancestors().collect::<Vec<_>>(), [r.session]);
    assert_eq!(
        generated.actor(),
        Actor {
            session: r.session,
            root: r.session,
            parent: None,
            branch: f.branch,
            assignment: 0,
            lease: r.lease,
        }
    );
    assert_eq!(generated.branch_id(), f.branch);
    assert_eq!(before_generation, version(&f));
    let call = own();
    let id = begin(&mut f, r, &call);
    let before = version(&f);
    let a = facts(&f, r, None, id, &call).unwrap();
    assert!(a.matches_scope(&generated));
    assert_eq!(a.actor(), generated.actor());
    assert_eq!(a.relative_actor(), None);
    assert_eq!(a.ancestors().collect::<Vec<_>>(), [r.session]);
    assert_eq!(a.root, f.root);
    assert_eq!(a, facts(&f, r, None, id, &call).unwrap());
    assert_eq!(before, version(&f));
    let mut stale = r;
    stale.lease.epoch += 1;
    assert!(scope(&f, stale).is_err());
    assert!(facts(&f, stale, None, id, &call).is_err());
    assert!(facts(&f, r, None, id, &share(f.root)).is_err());
    let other = Call::Request(Request {
        action: Operation::LatestWorkflowRun {
            repository: GitHubRepository::new("another", "checks").unwrap(),
        },
        reference: None,
    });
    assert!(facts(&f, r, None, id, &other).is_err());
    let input = SecretInvocation {
        caller: r,
        relative: None,
        invocation: id,
        call_id: "different",
        call: &call,
    };
    assert!(
        f.store
            .secret_facts(input, &ToolSettings::default())
            .is_err()
    );
    settle_wait_call(&mut f, r.lease, id);
    assert!(facts(&f, r, None, id, &call).is_err());
}

#[test]
fn share_requires_a_live_direct_edge_in_either_direction() {
    for (from, to, permitted) in [
        (0, 1, true),
        (1, 0, true),
        (1, 3, true),
        (3, 1, true),
        (1, 2, false),
        (2, 1, false),
        (0, 3, false),
        (3, 0, false),
        (1, 1, false),
    ] {
        let mut f = Fixture::new();
        let r = root(&mut f);
        let a = child(&mut f, r.session);
        let b = child(&mut f, r.session);
        let c = child(&mut f, a.session);
        let people = [r, a, b, c];
        let (caller, other) = (people[from], people[to]);
        let call = share(other.session);
        let id = begin(&mut f, caller, &call);
        let result = facts(&f, caller, Some(other), id, &call);
        assert_eq!(result.is_ok(), permitted, "edge {from} to {to}: {result:?}");
        assert!(facts(&f, caller, None, id, &call).is_err());
        let mut stale = other;
        stale.lease.epoch += 1;
        assert!(facts(&f, caller, Some(stale), id, &call).is_err());
    }
}

fn handoff(peer: SessionId, sending: bool) -> Call {
    Call::Handoff(if sending {
        Handoff::Send {
            peer,
            reference: Reference::new(CommandId::new(), std::num::NonZeroU64::MIN),
        }
    } else {
        Handoff::Receive { peer }
    })
}

#[test]
fn native_handoff_requires_the_exact_live_edge_and_cannot_redeem_a_grant() {
    for sending in [true, false] {
        for (from, to, allowed) in [
            (0, 1, true),
            (1, 0, true),
            (1, 2, false),
            (0, 3, false),
            (1, 1, false),
        ] {
            let mut f = Fixture::new();
            let r = root(&mut f);
            let a = child(&mut f, r.session);
            let b = child(&mut f, r.session);
            let c = child(&mut f, a.session);
            let sessions = [r, a, b, c];
            let (caller, other) = (sessions[from], sessions[to]);
            let call = handoff(other.session, sending);
            let id = begin(&mut f, caller, &call);
            let before = version(&f);
            let result = facts(&f, caller, Some(other), id, &call);
            assert_eq!(result.is_ok(), allowed);
            assert!(facts(&f, caller, Some(b), id, &call).is_err());
            assert!(
                facts(
                    &f,
                    caller,
                    Some(other),
                    id,
                    &handoff(other.session, !sending)
                )
                .is_err()
            );
            let mut stale = other;
            stale.lease.epoch += 1;
            assert!(facts(&f, caller, Some(stale), id, &call).is_err());
            if allowed {
                let current = result.unwrap();
                assert!(current.matches_scope(&scope(&f, caller).unwrap()));
                assert_eq!(
                    current.relative_actor(),
                    Some(scope(&f, other).unwrap().actor())
                );
                assert!(!current.matches_grant(&current));
                for blocked in [WAIT, SHARE, RUN, "bash"] {
                    let settings = ToolSettings {
                        exclude: vec![blocked.into()],
                        ..Default::default()
                    };
                    assert!(facts_with(&f, caller, Some(other), id, &call, &settings).is_err());
                }
            }
            assert_eq!(before, version(&f));
            settle_wait_call(&mut f, caller.lease, id);
            assert!(facts(&f, caller, Some(other), id, &call).is_err());
        }
    }
}

#[test]
fn handoff_checks_the_childs_own_policy_on_each_side() {
    for sending in [true, false] {
        for blocked in [SHARE, RUN, "bash"] {
            let mut f = Fixture::new();
            let r = root(&mut f);
            let a = child(&mut f, r.session);
            let call = handoff(a.session, sending);
            let id = begin(&mut f, r, &call);
            assert!(facts(&f, r, Some(a), id, &call).is_ok());
            f.store
                .execute(
                    &CommandRequest::new(Command::SetChatTools {
                        session_id: a.session,
                        expected_revision: 0,
                        flags: ToolFlags {
                            exclude: vec![blocked.into()],
                            ..Default::default()
                        },
                    }),
                    11,
                )
                .unwrap();
            // Only the owner requires SHARE. Both sides require RUN and shell access.
            assert_eq!(
                facts(&f, r, Some(a), id, &call).is_ok(),
                sending && blocked == SHARE
            );
        }
    }
}

#[test]
fn ancestor_tool_policy_is_checked_again_even_if_it_is_restored() {
    let mut f = Fixture::new();
    let r = root(&mut f);
    let a = child(&mut f, r.session);
    let generated = scope(&f, a).unwrap();
    let call = own();
    let id = begin(&mut f, a, &call);
    let old = facts(&f, a, None, id, &call).unwrap();
    let disabled = ToolFlags {
        exclude: vec!["secret_*".into()],
        ..ToolFlags::default()
    };
    for (rev, flags) in [(0, disabled), (1, ToolFlags::default())] {
        f.store
            .execute(
                &CommandRequest::new(Command::SetChatTools {
                    session_id: r.session,
                    expected_revision: rev,
                    flags,
                }),
                11 + rev,
            )
            .unwrap();
        let current = facts(&f, a, None, id, &call);
        if rev == 0 {
            assert!(current.is_err());
            assert!(scope(&f, a).is_err());
        } else {
            let current = current.unwrap();
            assert_ne!(current, old);
            assert!(!current.matches_scope(&generated));
            assert!(current.matches_scope(&scope(&f, a).unwrap()));
        }
    }
}

#[test]
fn queued_redirect_invalidates_the_review_before_mail_is_consumed() {
    let mut f = Fixture::new();
    let r = root(&mut f);
    let a = child(&mut f, r.session);
    let call = share(a.session);
    let id = begin(&mut f, r, &call);
    let old = facts(&f, r, Some(a), id, &call).unwrap();
    let actor = AgentActor::Session {
        id: r.session,
        lease: r.lease,
    };
    f.operation(
        actor,
        &send(r.session, a.session, MailKind::Update, None, "first"),
    )
    .unwrap();
    assert_eq!(facts(&f, r, Some(a), id, &call).unwrap(), old);
    f.operation(
        actor,
        &send(r.session, a.session, MailKind::Redirect, None, "new task"),
    )
    .unwrap();
    assert!(facts(&f, r, Some(a), id, &call).is_err());
}

#[test]
fn a_read_only_invocation_and_a_research_agent_cannot_authorize_service_use() {
    let mut f = Fixture::new();
    let r = root(&mut f);
    let call = own();
    let id = tool_call(
        &mut f,
        r.lease,
        call.name(),
        call.arguments(),
        EffectKind::ReadOnly,
    );
    assert!(facts(&f, r, None, id, &call).is_err());
    let research = f.spawn(f.root);
    let child = actor(research.id, f.run_agent(&research));
    assert!(scope(&f, child).is_err());
    let id = begin(&mut f, child, &call);
    assert!(facts(&f, child, None, id, &call).is_err());
}

#[test]
fn generation_exposes_only_allowed_names_and_binds_the_exact_settings() {
    let mut f = Fixture::new();
    let r = root(&mut f);
    let generated = scope(&f, r).unwrap();
    assert!(generated.allows(REQUEST) && generated.allows(SHARE));
    assert!(!generated.allows("read"));
    let call = own();
    let id = begin(&mut f, r, &call);
    let original = facts(&f, r, None, id, &call).unwrap();
    for excluded in [REQUEST, SHARE, "read", "secret_*", " secret_request"] {
        let settings = ToolSettings {
            exclude: vec![excluded.into()],
            ..ToolSettings::default()
        };
        let before = f.store.secret_scope(r, &settings);
        let after = facts_with(&f, r, None, id, &call, &settings);
        if matches!(excluded, "secret_*" | " secret_request") {
            assert!(before.is_err() && after.is_err());
            continue;
        }
        let before = before.unwrap();
        assert_ne!(generated, before);
        assert_eq!(before.allows(REQUEST), excluded != REQUEST);
        assert_eq!(before.allows(SHARE), excluded != SHARE);
        assert!(!original.matches_scope(&before));
        if excluded == REQUEST {
            assert!(after.is_err());
        } else {
            let after = after.unwrap();
            assert_ne!(after, original);
            assert!(after.matches_scope(&before));
            assert!(!after.matches_scope(&generated));
        }
    }
}

#[test]
fn a_settled_share_matches_only_the_same_live_pair_operation_and_reference() {
    for upward in [false, true] {
        let mut f = Fixture::new();
        let r = root(&mut f);
        let a = child(&mut f, r.session);
        let (owner, user) = if upward { (a, r) } else { (r, a) };
        let before = scope(&f, owner).unwrap();
        let proposal = share(user.session);
        let id = begin(&mut f, owner, &proposal);
        let grant = facts(&f, owner, Some(user), id, &proposal).unwrap();
        assert!(grant.matches_scope(&before));
        assert_eq!(grant.actor(), before.actor());
        settle_wait_call(&mut f, owner.lease, id);
        let generated = scope(&f, user).unwrap();
        assert_eq!(grant.relative_actor(), Some(generated.actor()));
        assert!(!grant.matches_scope(&generated));
        let exact = request(&proposal);
        let mut different_action = exact.clone();
        let Call::Request(other) = &mut different_action else {
            unreachable!()
        };
        other.action = Operation::LatestWorkflowRun {
            repository: GitHubRepository::new("fixture", "different").unwrap(),
        };
        for call in [
            different_action,
            request(&share(user.session)),
            exact.clone(),
        ] {
            let id = begin(&mut f, user, &call);
            let live = facts(&f, user, Some(owner), id, &call).unwrap();
            assert!(live.matches_scope(&generated));
            assert_eq!(live.actor(), generated.actor());
            assert_eq!(live.relative_actor(), Some(grant.actor()));
            assert_eq!(live.matches_grant(&grant), call == exact);
            assert!(!grant.matches_grant(&live));
            assert!(
                !facts(&f, user, None, id, &call)
                    .unwrap()
                    .matches_grant(&grant)
            );
            let changed = ToolSettings {
                exclude: vec!["read".into()],
                ..ToolSettings::default()
            };
            let revised = facts_with(&f, user, Some(owner), id, &call, &changed).unwrap();
            assert!(!revised.matches_grant(&grant));
            settle_wait_call(&mut f, user.lease, id);
        }
    }
}

#[test]
fn ancestor_redirect_during_generation_invalidates_a_settled_grant_on_the_same_leases() {
    let mut f = Fixture::new();
    let r = root(&mut f);
    let owner = child(&mut f, r.session);
    let user = child(&mut f, owner.session);
    let proposal = share(user.session);
    let id = begin(&mut f, owner, &proposal);
    let grant = facts(&f, owner, Some(user), id, &proposal).unwrap();
    settle_wait_call(&mut f, owner.lease, id);
    let before = scope(&f, user).unwrap();
    let branch = scope(&f, owner).unwrap().branch_id();
    assert_eq!(
        before.ancestors().collect::<Vec<_>>(),
        [user.session, owner.session, r.session]
    );
    assert_eq!(
        grant.ancestors().collect::<Vec<_>>(),
        [
            owner.session,
            r.session,
            user.session,
            owner.session,
            r.session
        ]
    );
    for kind in [MailKind::Update, MailKind::Redirect] {
        f.operation(
            AgentActor::User,
            &send(r.session, owner.session, kind, None, "new context"),
        )
        .unwrap();
        if kind == MailKind::Update {
            assert_eq!(scope(&f, user).unwrap(), before);
        }
    }
    assert!(scope(&f, owner).is_err() && scope(&f, user).is_err());
    comms::stage(&mut f, owner.session, branch, owner.lease);
    let after = scope(&f, user).unwrap();
    assert_ne!(before, after);
    let call = request(&proposal);
    let id = begin(&mut f, user, &call);
    let live = facts(&f, user, Some(owner), id, &call).unwrap();
    assert_eq!(live.actor(), before.actor());
    assert_ne!(
        live.relative_actor().unwrap().assignment,
        grant.actor().assignment
    );
    assert!(live.matches_scope(&after));
    assert!(!live.matches_scope(&before));
    assert!(!live.matches_grant(&grant));
}

#[test]
fn a_new_run_in_the_same_chat_cannot_inherit_either_end_of_a_share() {
    for upward in [false, true] {
        let mut f = Fixture::new();
        let r = root(&mut f);
        let a = child(&mut f, r.session);
        let (owner, user) = if upward { (a, r) } else { (r, a) };
        let proposal = share(user.session);
        let id = begin(&mut f, owner, &proposal);
        let grant = facts(&f, owner, Some(user), id, &proposal).unwrap();
        settle_wait_call(&mut f, owner.lease, id);
        let generated = scope(&f, user).unwrap();
        run_state(&mut f, r.lease, RunState::Completed);
        let replacement = root(&mut f);
        let (owner, user) = if upward {
            (a, replacement)
        } else {
            (replacement, a)
        };
        let call = request(&proposal);
        let id = begin(&mut f, user, &call);
        let live = facts(&f, user, Some(owner), id, &call).unwrap();
        assert!(!live.matches_grant(&grant));
        if upward {
            assert!(!live.matches_scope(&generated));
        }
    }
}

#[test]
fn a_typed_reference_must_also_pass_the_public_call_parser() {
    let mut f = Fixture::new();
    let r = root(&mut f);
    let call = Call::Request(Request {
        action: action(),
        reference: Some(Reference::new(
            CommandId(uuid::Uuid::nil()),
            std::num::NonZeroU64::MIN,
        )),
    });
    let id = begin(&mut f, r, &call);
    assert!(facts(&f, r, None, id, &call).is_err());
}

#[test]
fn an_answer_or_a_finished_turn_has_no_generation_scope() {
    let mut f = Fixture::new();
    let r = root(&mut f);
    run_state(&mut f, r.lease, RunState::Completed);
    assert!(scope(&f, r).is_err());
    let mut f = Fixture::new();
    child_awaiting_answer(&mut f);
    let quip_store::AgentClaim::Started(answer) = f
        .store
        .try_claim_answer_run(f.root, "fixture-qwen", PausedRootMail::Hold, 6)
        .unwrap()
    else {
        panic!("expected a root answer run");
    };
    assert!(answer.answer.is_some());
    assert!(scope(&f, actor(f.root, answer.run.lease())).is_err());
}

#[test]
fn initial_child_has_a_registered_parent_and_assignment() {
    let mut f = Fixture::new();
    let r = root(&mut f);
    let child = assigned(&mut f, r.session);
    let turn = f
        .store
        .claim_agent_turn(child.id, "fixture-qwen", 7)
        .unwrap()
        .unwrap();
    assert_eq!(turn.trigger, AgentTurnTrigger::Initial);
    let user = actor(child.id, turn.run.lease());
    let generated = scope(&f, user).unwrap();
    assert_eq!(generated.caller(), user);
    assert_eq!(
        generated.ancestors().collect::<Vec<_>>(),
        [child.id, r.session]
    );
    assert_ne!(child.assignment_event, 0);
    assert_eq!(
        generated.actor(),
        Actor {
            session: child.id,
            root: r.session,
            parent: Some(r.session),
            branch: child.branch_id,
            assignment: child.assignment_event,
            lease: user.lease,
        }
    );
}

#[test]
fn active_goal_excludes_its_chat_and_live_descendants() {
    let mut f = Fixture::new();
    let r = root(&mut f);
    let a = child(&mut f, r.session);
    let call = own();
    let id = begin(&mut f, a, &call);
    assert!(facts(&f, a, None, id, &call).is_ok());
    let state = f
        .blobs
        .put(b"{}".as_slice(), GOAL_STATE_MEDIA_TYPE, 2)
        .unwrap();
    f.store
        .execute_goal_operation(&f.blobs, CommandId::new(), &"create", 20, |tx| {
            tx.create_goal(
                GoalId::new(),
                r.session,
                GoalSlot::Active,
                GoalCheckpoint {
                    controller_revision: 1,
                    status: GoalStatusKind::Running,
                    wake_at: Some(100),
                    attempt: None,
                    state,
                },
            )?;
            Ok(())
        })
        .unwrap();
    assert!(scope(&f, r).is_err());
    assert!(scope(&f, a).is_err());
    assert!(facts(&f, a, None, id, &call).is_err());
}

#[test]
fn a_scheduled_wake_cannot_authorize_use_in_its_own_chat_or_a_child() {
    let mut f = Fixture::new();
    let r = root(&mut f);
    let timer = WakeTimerAction::Schedule {
        name: "test".into(),
        prompt: "Report progress.".into(),
        after_seconds: Some(1),
        every_seconds: None,
    };
    let id = tool_call(
        &mut f,
        r.lease,
        "wake_timer",
        serde_json::json!(&timer),
        EffectKind::Mutating,
    );
    f.store.wake_timer(r.lease, id, timer, 10).unwrap();
    settle_wait(&mut f, r.lease, id);
    f.store.send_due_agent_notices(1010).unwrap();
    let wake = f
        .store
        .claim_agent_turn(r.session, "fixture-qwen", 1011)
        .unwrap()
        .unwrap();
    assert!(matches!(
        wake.trigger,
        AgentTurnTrigger::WaitResolved { .. }
    ));
    let woken = actor(r.session, wake.run.lease());
    assert!(scope(&f, woken).is_err());
    let a = child(&mut f, r.session);
    assert!(scope(&f, a).is_err());
}

#[test]
fn a_running_lease_cannot_authorize_an_inactive_branch() {
    let mut f = Fixture::new();
    let other = BranchId::new();
    f.store
        .execute(
            &CommandRequest::new(Command::ForkBranch {
                session_id: f.root,
                id: other,
                from: None,
            }),
            1,
        )
        .unwrap();
    let r = root(&mut f);
    let call = own();
    let id = begin(&mut f, r, &call);
    assert!(facts(&f, r, None, id, &call).is_ok());
    // The public switch command fences a running lease. Simulate a
    // mismatched persisted run directly in this disposable journal.
    let c = rusqlite::Connection::open(&f.path).unwrap();
    assert_eq!(
        c.execute(
            "UPDATE runs SET branch_id = ?1, record = json_set(record, '$.branch_id', ?1)
             WHERE id = ?2",
            [other.to_string(), r.lease.run_id.to_string()],
        )
        .unwrap(),
        1
    );
    assert!(scope(&f, r).is_err());
    assert!(facts(&f, r, None, id, &call).is_err());
}
