use quip_types::*;
use serde_json::json;

#[test]
fn a_purge_request_and_its_report_carry_ids_and_counts_only() {
    let action = ClientAction::Environments(EnvironmentAction::Purge {
        grace_ms: DEFAULT_PURGE_GRACE_MS,
        dry_run: true,
    });
    let value = serde_json::to_value(&action).unwrap();
    assert_eq!(
        value,
        json!({
            "type": "environments",
            "data": {"type": "purge", "data": {"grace_ms": 3_600_000, "dry_run": true}},
        })
    );
    let ClientAction::Environments(decoded) = serde_json::from_value(value).unwrap() else {
        panic!("expected an environments action");
    };
    assert_eq!(
        decoded,
        EnvironmentAction::Purge {
            grace_ms: 3_600_000,
            dry_run: true
        }
    );

    let deleted = EnvironmentId::new();
    let report = PurgeReport {
        dry_run: false,
        deleted: vec![deleted],
        temporaries_removed: 1,
        kept_referenced: 2,
        kept_recent: 3,
        skipped: 4,
        failed: 5,
    };
    let value = serde_json::to_value(ServerResult::EnvironmentPurge(report.clone())).unwrap();
    assert_eq!(
        value,
        json!({
            "type": "environment_purge",
            "data": {
                "dry_run": false,
                "deleted": [deleted],
                "temporaries_removed": 1,
                "kept_referenced": 2,
                "kept_recent": 3,
                "skipped": 4,
                "failed": 5,
            },
        })
    );
    let ServerResult::EnvironmentPurge(decoded) = serde_json::from_value(value).unwrap() else {
        panic!("expected a purge report");
    };
    assert_eq!(decoded, report);
    assert_eq!(MIN_PURGE_GRACE_MS, 300_000);
}
