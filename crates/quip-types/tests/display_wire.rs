use quip_types::*;
use serde_json::json;

#[test]
fn queued_image_references_leave_text_only_previews_wire_compatible() {
    let old = json!({"kind": "steering", "preview": "look here"});
    let mut item: QueuedInputPreview = serde_json::from_value(old.clone()).unwrap();
    assert!(item.images.is_empty());
    assert_eq!(serde_json::to_value(&item).unwrap(), old);

    item.id = Some(NodeId::new());
    item.images.push(BlobRef {
        sha256: "a".repeat(64),
        media_type: "image/jpeg".into(),
        byte_length: 128,
    });
    let wire = serde_json::to_value(&item).unwrap();
    assert_eq!(
        wire["images"],
        json!([{
            "sha256": "a".repeat(64),
            "media_type": "image/jpeg",
            "byte_length": 128
        }])
    );
    assert_eq!(
        serde_json::from_value::<QueuedInputPreview>(wire).unwrap(),
        item
    );
}

/// A daemon from before the `[context]` settings sends four fields, and a
/// profile without a policy encodes exactly as it did then.
#[test]
fn a_display_profile_without_a_context_policy_keeps_its_older_form() {
    let older = json!({
        "model": "local-qwen4",
        "thinking": "high",
        "context_tokens": 1_048_576,
        "automatic_compaction": true,
    });
    let profile: DisplayProfile = serde_json::from_value(older.clone()).unwrap();
    assert_eq!(profile.context_policy, None);
    assert_eq!(serde_json::to_value(&profile).unwrap(), older);
}

#[test]
fn a_context_policy_has_a_stable_wire_form() {
    let profile = DisplayProfile {
        model: "local-qwen4".into(),
        thinking: "high".into(),
        context_tokens: 32_768,
        automatic_compaction: false,
        context_policy: Some(ContextPolicyView {
            automatic: false,
            trigger_tokens: 24_576,
            reserve: ContextBudget {
                tokens: 8_192,
                configured: Some(65_536),
                clamp: Some(ContextClamp::Backend),
            },
            keep_recent: ContextBudget {
                tokens: 2_048,
                configured: None,
                clamp: None,
            },
            reconstruction: None,
            recent_tools: None,
            fixed_tokens: None,
            fixed_counted: false,
        }),
    };
    let wire = json!({
        "model": "local-qwen4",
        "thinking": "high",
        "context_tokens": 32_768,
        "automatic_compaction": false,
        "context_policy": {
            "automatic": false,
            "trigger_tokens": 24_576,
            "reserve": {"tokens": 8_192, "configured": 65_536, "clamp": "backend"},
            "keep_recent": {"tokens": 2_048},
        },
    });
    assert_eq!(serde_json::to_value(&profile).unwrap(), wire);
    assert_eq!(
        serde_json::from_value::<DisplayProfile>(wire).unwrap(),
        profile
    );
    assert_eq!(
        serde_json::to_value(ContextClamp::SystemPrompt).unwrap(),
        json!("system_prompt")
    );
    // A client ignores fields a newer daemon adds to the view.
    let newer: ContextPolicyView = serde_json::from_value(json!({
        "automatic": true,
        "trigger_tokens": 983_040,
        "reserve": {"tokens": 65_536},
        "keep_recent": {"tokens": 16_384},
        "measured_at": 1_765_000_000,
    }))
    .unwrap();
    assert_eq!(newer.trigger_tokens, 983_040);
}

#[test]
fn the_reconstruction_budget_is_optional_on_the_wire() {
    let mut wire = json!({
        "automatic": true,
        "trigger_tokens": 196_608,
        "reserve": {"tokens": 65_536},
        "keep_recent": {"tokens": 16_384},
    });
    let mut view: ContextPolicyView = serde_json::from_value(wire.clone()).unwrap();
    assert_eq!(view.reconstruction, None);
    assert_eq!(view.recent_tools, None);
    assert_eq!(serde_json::to_value(view).unwrap(), wire);

    view.reconstruction = Some(ContextBudget {
        tokens: 65_536,
        configured: Some(100_000),
        clamp: Some(ContextClamp::Backend),
    });
    wire["reconstruction"] = json!({"tokens": 65_536, "configured": 100_000, "clamp": "backend"});
    view.recent_tools = Some(ContextBudget {
        tokens: 5_000,
        configured: None,
        clamp: None,
    });
    wire["recent_tools"] = json!({"tokens": 5_000});
    assert_eq!(serde_json::to_value(view).unwrap(), wire);
    assert_eq!(
        serde_json::from_value::<ContextPolicyView>(wire).unwrap(),
        view
    );
}

/// The fixed system prompt and tool cost rides the view as two optional
/// fields: a daemon from before them sends neither, and an estimate leaves
/// out `fixed_counted`.
#[test]
fn the_fixed_cost_of_a_context_policy_is_optional_on_the_wire() {
    let older = json!({
        "automatic": true,
        "trigger_tokens": 983_040,
        "reserve": {"tokens": 65_536},
        "keep_recent": {"tokens": 16_384},
    });
    let view: ContextPolicyView = serde_json::from_value(older.clone()).unwrap();
    assert_eq!((view.fixed_tokens, view.fixed_counted), (None, false));
    assert_eq!(serde_json::to_value(view).unwrap(), older);

    let estimated = ContextPolicyView {
        fixed_tokens: Some(1_036_874),
        ..view
    };
    let mut wire = older.clone();
    wire["fixed_tokens"] = json!(1_036_874);
    assert_eq!(serde_json::to_value(estimated).unwrap(), wire);

    let counted = ContextPolicyView {
        fixed_tokens: Some(41_210),
        fixed_counted: true,
        ..view
    };
    wire["fixed_tokens"] = json!(41_210);
    wire["fixed_counted"] = json!(true);
    assert_eq!(serde_json::to_value(counted).unwrap(), wire);
    assert_eq!(
        serde_json::from_value::<ContextPolicyView>(wire).unwrap(),
        counted
    );
}

/// A profile rides inside every chat's model state, so a clamp reason from a
/// newer daemon must not make that state undecodable.
#[test]
fn a_clamp_reason_from_a_newer_quip_decodes_as_unknown() {
    let profile: DisplayProfile = serde_json::from_value(json!({
        "model": "local-qwen4",
        "thinking": "high",
        "context_tokens": 32_768,
        "automatic_compaction": true,
        "context_policy": {
            "automatic": true,
            "trigger_tokens": 24_576,
            "reserve": {"tokens": 8_192, "configured": 65_536, "clamp": "measured"},
            "keep_recent": {"tokens": 2_048},
        },
    }))
    .unwrap();
    let policy = profile.context_policy.unwrap();
    assert_eq!(policy.reserve.clamp, Some(ContextClamp::Unknown));
    assert_eq!(policy.reserve.tokens, 8_192);
    assert_eq!(policy.keep_recent.clamp, None);
}
