use quip_types::*;
use serde_json::json;

#[test]
fn engine_activity_reports_sleeping_models_and_reads_older_daemons() {
    let sleeping = EngineActivity {
        loaded_models: 0,
        loading_models: 0,
        sleeping_models: 1,
        active_requests: 0,
        queued_requests: 0,
    };
    assert_eq!(
        serde_json::to_value(sleeping).unwrap(),
        json!({
            "loaded_models": 0,
            "loading_models": 0,
            "sleeping_models": 1,
            "active_requests": 0,
            "queued_requests": 0
        })
    );
    // A daemon from before this field reports no sleeping models.
    let older: EngineActivity = serde_json::from_value(json!({
        "loaded_models": 1,
        "loading_models": 0,
        "active_requests": 2,
        "queued_requests": 3
    }))
    .unwrap();
    assert_eq!(
        older,
        EngineActivity {
            loaded_models: 1,
            loading_models: 0,
            sleeping_models: 0,
            active_requests: 2,
            queued_requests: 3,
        }
    );
}
