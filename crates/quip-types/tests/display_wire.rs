use quip_types::*;
use serde_json::json;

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
        "fixed_tokens": 41_210,
    }))
    .unwrap();
    assert_eq!(newer.trigger_tokens, 983_040);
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
