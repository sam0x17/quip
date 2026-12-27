use super::*;
use ContextRequest::{Default as Automatic, Full, Tokens};
use quip_store::ContextGrantTable;

fn windows() -> ContextGrantTable {
    ContextGrantTable::Ready {
        fallback: false,
        offered: vec![32_768, 65_536, 84_992, 131_072, 170_496],
        default: 84_992,
        full: 170_496,
        minimum: 32_768,
        model_limit: FULL_CONTEXT_TOKENS,
    }
}

fn request(parent: SessionId, context: Option<ContextRequest>) -> AgentRequest {
    let mut request = child_request(parent);
    let AgentCommand::Spawn(spec) = &mut request.command else {
        unreachable!()
    };
    spec.context = context;
    request
}

fn start(fixture: &mut Fixture, request: &AgentRequest) -> AgentRecord {
    let result = fixture
        .operation(AgentActor::User, request)
        .unwrap()
        .outcome
        .result;
    let AgentCommandResult::Agent(agent) = result else {
        unreachable!()
    };
    *agent
}

fn active_window(fixture: &Fixture) -> Option<u64> {
    fixture
        .store
        .mailbox_summary(fixture.root, fixture.policy.mail_view(), 10)
        .unwrap()
        .active_agents[0]
        .context_tokens
}

fn parent_pin(fixture: &mut Fixture, model: Option<&str>) {
    fixture
        .store
        .set_chat_model_preferences(
            fixture.root,
            ChatModelPreferences {
                model: model.map(str::to_owned),
                context_tokens: Some(32_768),
                ..Default::default()
            },
            1,
        )
        .unwrap();
}

#[test]
fn grants_ignore_parent_ceiling_preserve_other_preferences_and_reopen() {
    for (context, window, stored) in [
        (None, 84_992, None),
        (Some(Automatic), 84_992, None),
        (Some(Full), 170_496, Some(170_496)),
        (Some(Tokens(82_000)), 65_536, Some(65_536)),
        (Some(Tokens(84_992)), 84_992, Some(84_992)),
        (Some(Tokens(900_000)), 170_496, Some(170_496)),
    ] {
        let mut fixture = Fixture::new();
        fixture.policy.context_grants = Some(windows());
        fixture
            .policy
            .context_by_model
            .insert("another-local".into(), windows());
        parent_pin(&mut fixture, Some("another-local"));
        let request = request(fixture.root, context);
        let child = start(&mut fixture, &request);
        fixture.reopen();
        assert_eq!(fixture.store.get_agent(child.id).unwrap(), child);
        assert_eq!(
            child.context,
            Some(ContextGrant {
                fallback: false,
                requested: context.unwrap_or_default(),
                window_tokens: Some(window)
            })
        );
        let preferences = fixture.store.chat_model_preferences(child.id).unwrap();
        assert_eq!(preferences.revision, 0);
        assert_eq!(preferences.model.as_deref(), Some("another-local"));
        assert_eq!(preferences.context_tokens, stored);
        assert_eq!(active_window(&fixture), Some(window));
        assert_eq!(
            fixture
                .store
                .chat_model_preferences(fixture.root)
                .unwrap()
                .context_tokens,
            Some(32_768)
        );
    }
}

#[test]
fn a_child_grant_cannot_trigger_a_reload_but_a_later_user_pin_can() {
    for context in [Full, Tokens(FULL_CONTEXT_TOKENS)] {
        let mut fixture = Fixture::new();
        fixture.policy.context_grants = Some(ContextGrantTable::Ready {
            fallback: false,
            offered: vec![32_768, FULL_CONTEXT_TOKENS],
            default: 32_768,
            full: FULL_CONTEXT_TOKENS,
            minimum: 32_768,
            model_limit: FULL_CONTEXT_TOKENS,
        });
        let request = request(fixture.root, Some(context));
        let child = start(&mut fixture, &request);
        assert_eq!(
            child.context.unwrap().window_tokens,
            Some(FULL_CONTEXT_TOKENS)
        );
        let mut preferences = fixture.store.chat_model_preferences(child.id).unwrap();
        assert_eq!(preferences.context_tokens, None);
        preferences.context_tokens = Some(FULL_CONTEXT_TOKENS);
        fixture
            .store
            .set_chat_model_preferences(child.id, preferences, 2)
            .unwrap();
        fixture.reopen();
        assert_eq!(
            fixture
                .store
                .chat_model_preferences(child.id)
                .unwrap()
                .context_tokens,
            Some(FULL_CONTEXT_TOKENS)
        );
    }
}

#[test]
fn an_oversized_prompt_requires_an_explicit_usable_window() {
    for context in [Automatic, Tokens(65_536), Tokens(140_000), Full] {
        let mut fixture = Fixture::new();
        fixture.policy.context_grants = Some(ContextGrantTable::Ready {
            fallback: false,
            minimum: 131_072,
            default: 65_536,
            full: 170_496,
            offered: vec![131_072, 170_496],
            model_limit: FULL_CONTEXT_TOKENS,
        });
        let input = request(fixture.root, Some(context));
        if context == Automatic || context == Tokens(65_536) {
            let error = fixture.operation(AgentActor::User, &input).unwrap_err();
            assert!(error.to_string().contains("131072"), "{error}");
            continue;
        }
        let child = start(&mut fixture, &input);
        let expected = if context == Full { 170_496 } else { 131_072 };
        assert_eq!(child.context.unwrap().window_tokens, Some(expected));
        let saved = fixture.store.chat_model_preferences(child.id).unwrap();
        assert_eq!(saved.context_tokens, Some(expected));
    }
}

#[test]
fn receipt_replays_original_grant_after_a_plan_change_and_rejects_changed_intent() {
    let mut fixture = Fixture::new();
    fixture.policy.context_grants = Some(windows());
    let mut request = request(fixture.root, Some(Full));
    let child = start(&mut fixture, &request);
    fixture.reopen();
    fixture.policy.context_grants = None;
    assert_eq!(start(&mut fixture, &request), child);
    let AgentCommand::Spawn(ref mut spec) = request.command else {
        unreachable!()
    };
    spec.context = Some(Automatic);
    assert!(matches!(
        fixture.operation(AgentActor::User, &request),
        Err(StoreError::Conflict(_))
    ));
}

#[test]
fn full_window_warning_survives_measurement_and_legacy_grants_remain_readable() {
    let mut fixture = Fixture::new();
    let mut table = windows();
    let ContextGrantTable::Ready { fallback, .. } = &mut table else {
        unreachable!()
    };
    *fallback = true;
    fixture.policy.context_grants = Some(table);
    let request = request(fixture.root, Some(Full));
    let original = start(&mut fixture, &request);
    assert!(original.context.unwrap().fallback);
    fixture.reopen();
    fixture.policy.context_grants = Some(windows());
    assert_eq!(start(&mut fixture, &request), original);
    let legacy = serde_json::json!({"requested":"full","window_tokens":170496});
    let grant: ContextGrant = serde_json::from_value(legacy.clone()).unwrap();
    assert!(!grant.fallback);
    assert_eq!(serde_json::to_value(grant).unwrap(), legacy);
}

#[test]
fn old_spawn_commands_and_records_omit_context() {
    let mut fixture = Fixture::new();
    let request = request(fixture.root, None);
    let AgentCommand::Spawn(spec) = &request.command else {
        unreachable!()
    };
    assert!(serde_json::to_value(spec).unwrap().get("context").is_none());
    let child = start(&mut fixture, &request);
    let wire = serde_json::to_value(&child).unwrap();
    assert!(wire.get("context").is_none());
    assert_eq!(active_window(&fixture), None);
    assert_eq!(serde_json::from_value::<AgentRecord>(wire).unwrap(), child);
    fixture.policy.context_grants = Some(windows());
    assert_eq!(start(&mut fixture, &request), child);
}

#[test]
fn active_window_uses_the_grant_then_a_matching_automatic_observation() {
    let mut f = Fixture::new();
    f.policy.context_grants = Some(ContextGrantTable::Ready {
        fallback: false,
        offered: vec![32_768, 65_536],
        default: 65_536,
        full: 65_536,
        minimum: 32_768,
        model_limit: 131_072,
    });
    let spec = request(f.root, Some(Full));
    let child = start(&mut f, &spec);
    let mut prefs = f.store.chat_model_preferences(child.id).unwrap();
    assert_eq!(prefs.context_tokens, Some(131_072));
    assert_eq!(active_window(&f), Some(65_536));

    prefs.model = Some(child.model.clone());
    prefs.context_tokens = Some(32_768);
    let mut prefs = f
        .store
        .set_chat_model_preferences(child.id, prefs, 3)
        .unwrap();
    assert_eq!(active_window(&f), Some(32_768));

    prefs.context_tokens = None;
    let mut prefs = f
        .store
        .set_chat_model_preferences(child.id, prefs, 4)
        .unwrap();
    assert_eq!(active_window(&f), None);
    assert_eq!(
        f.store
            .observe_chat_window(child.id, prefs.revision, &child.model, 84_992)
            .unwrap(),
        None
    );
    f.reopen();
    assert_eq!(active_window(&f), Some(84_992));

    prefs.model = Some("another-local".into());
    f.store
        .set_chat_model_preferences(child.id, prefs, 5)
        .unwrap();
    assert_eq!(active_window(&f), None);
}

#[test]
fn stopped_engine_defers_full_and_automatic_to_first_use() {
    for context in [Automatic, Full] {
        let mut fixture = Fixture::new();
        fixture.policy.context_grants = Some(ContextGrantTable::Stopped {
            model_limit: FULL_CONTEXT_TOKENS,
        });
        let request = request(fixture.root, Some(context));
        let child = start(&mut fixture, &request);
        assert_eq!(active_window(&fixture), None);
        assert_eq!(
            child.context,
            Some(ContextGrant {
                fallback: false,
                requested: context,
                window_tokens: None
            })
        );
        assert_eq!(
            fixture
                .store
                .chat_model_preferences(child.id)
                .unwrap()
                .context_tokens,
            None
        );
    }
}

#[test]
fn invalid_grants_fail_in_preflight_and_registration_without_partial_writes() {
    for (table, context, expected) in [
        (Some(windows()), Tokens(12_000), "32768"),
        (
            Some(ContextGrantTable::Stopped {
                model_limit: FULL_CONTEXT_TOKENS,
            }),
            Tokens(65_536),
            "engine is stopped",
        ),
        (None, Full, "no child context choices"),
    ] {
        let mut fixture = Fixture::new();
        fixture.policy.context_grants = table;
        let request = request(fixture.root, Some(context));
        let AgentCommand::Spawn(spec) = &request.command else {
            unreachable!()
        };
        let error = fixture
            .store
            .preflight_agent_spawn(AgentActor::User, &fixture.policy, spec)
            .unwrap_err();
        assert!(error.to_string().contains(expected), "{error}");
        assert!(matches!(
            fixture.operation(AgentActor::User, &request),
            Err(StoreError::Invalid(_))
        ));
        assert!(fixture.store.get_session(spec.id).is_err());
        assert!(fixture.store.get_agent(spec.id).is_err());
        assert!(
            fixture
                .store
                .replay_agent(request.id, &request.command, AgentActor::User)
                .unwrap()
                .is_none()
        );
    }
}

#[test]
fn external_model_cannot_borrow_a_local_grant() {
    let mut fixture = Fixture::new();
    parent_pin(&mut fixture, Some("external/model"));
    fixture.policy.context_grants = Some(windows());
    fixture
        .policy
        .context_by_model
        .insert("local".into(), windows());
    let explicit = request(fixture.root, Some(Full));
    assert!(matches!(
        fixture.operation(AgentActor::User, &explicit),
        Err(StoreError::Invalid(_))
    ));
    let child = fixture.spawn(fixture.root);
    assert_eq!(child.context, None);
    assert_eq!(
        fixture
            .store
            .chat_model_preferences(child.id)
            .unwrap()
            .model
            .as_deref(),
        Some("external/model")
    );
}
