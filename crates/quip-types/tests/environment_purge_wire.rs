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

#[test]
fn a_listing_request_and_its_page_carry_ids_sizes_times_and_counts_only() {
    let after = EnvironmentId::new();
    let action = ClientAction::Environments(EnvironmentAction::List {
        after: Some(after),
        limit: MAX_ENVIRONMENT_PAGE,
    });
    let value = serde_json::to_value(&action).unwrap();
    assert_eq!(
        value,
        json!({
            "type": "environments",
            "data": {"type": "list", "data": {"after": after, "limit": 500}},
        })
    );
    let ClientAction::Environments(decoded) = serde_json::from_value(value).unwrap() else {
        panic!("expected an environments action");
    };
    assert_eq!(
        decoded,
        EnvironmentAction::List {
            after: Some(after),
            limit: 500
        }
    );

    let (listed, gone, chat) = (EnvironmentId::new(), EnvironmentId::new(), SessionId::new());
    let page = EnvironmentPage {
        items: vec![EnvironmentSummary {
            id: listed,
            bytes: 1024,
            modified_at: 1_700_000_000_000,
            sessions: 3,
            root_sessions: 1,
            archived_sessions: 2,
        }],
        next: Some(listed),
        missing: vec![SnapshotHolder {
            environment: gone,
            session_id: chat,
        }],
        unreadable: Vec::new(),
    };
    let value = serde_json::to_value(ServerResult::EnvironmentList(page.clone())).unwrap();
    assert_eq!(
        value,
        json!({
            "type": "environment_list",
            "data": {
                "items": [{
                    "id": listed,
                    "bytes": 1024,
                    "modified_at": 1_700_000_000_000_u64,
                    "sessions": 3,
                    "root_sessions": 1,
                    "archived_sessions": 2,
                }],
                "next": listed,
                "missing": [{"session_id": chat, "environment": gone}],
            },
        })
    );
    let ServerResult::EnvironmentList(decoded) = serde_json::from_value(value).unwrap() else {
        panic!("expected a snapshot page");
    };
    assert_eq!(decoded, page);

    // A snapshot whose entry chats cannot load is listed with its chats too,
    // and a page without such snapshots omits the field.
    let unusable = EnvironmentId::new();
    let page = EnvironmentPage {
        unreadable: vec![SnapshotHolder {
            environment: unusable,
            session_id: chat,
        }],
        ..EnvironmentPage::default()
    };
    let value = serde_json::to_value(&page).unwrap();
    assert_eq!(
        value,
        json!({
            "items": [],
            "next": null,
            "missing": [],
            "unreadable": [{"environment": unusable, "session_id": chat}],
        })
    );
    assert_eq!(
        serde_json::from_value::<EnvironmentPage>(value).unwrap(),
        page
    );
}

#[test]
fn snapshot_holders_sort_by_snapshot_then_chat_as_a_page_lists_them() {
    let mut snapshots = [EnvironmentId::new(), EnvironmentId::new()];
    snapshots.sort();
    let mut chats = [SessionId::new(), SessionId::new(), SessionId::new()];
    chats.sort();
    // The later snapshot's chat sorts first by chat ID.
    let listed = vec![
        SnapshotHolder {
            environment: snapshots[0],
            session_id: chats[1],
        },
        SnapshotHolder {
            environment: snapshots[0],
            session_id: chats[2],
        },
        SnapshotHolder {
            environment: snapshots[1],
            session_id: chats[0],
        },
    ];
    let mut sorted = listed.clone();
    sorted.reverse();
    sorted.sort();
    assert_eq!(sorted, listed);
}
