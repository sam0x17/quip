//! Additive lifecycle inspection fields need no new client action or protocol
//! version change.

use quip_types::*;
use serde::Deserialize;
use serde_json::{Value, json};

fn identity() -> DaemonIdentity {
    DaemonIdentity {
        instance_id: CommandId::new(),
        pid: 42,
        state_dir: "/state".into(),
        config_dir: "/config".into(),
        executable: "/bin/quip".into(),
        service_id: None,
    }
}

fn status(settings: Option<LiveSettingsStatus>) -> LifecycleStatus {
    LifecycleStatus {
        identity: identity(),
        generation: 3,
        admission_open: true,
        operation: None,
        settings,
        goals_paused_at_startup: 0,
        update_busy: false,
    }
}

fn revision(revision: u64) -> SettingsRevision {
    SettingsRevision {
        revision,
        digest: format!("sha256:{revision:064}"),
    }
}

/// `LifecycleStatus` as clients before live settings declared it.
#[derive(Debug, Deserialize, PartialEq)]
struct OlderLifecycleStatus {
    identity: DaemonIdentity,
    generation: u64,
    admission_open: bool,
    operation: Option<ShutdownOperation>,
}

#[test]
fn an_older_client_ignores_the_live_settings_field() {
    let current = status(Some(LiveSettingsStatus {
        structural: Some(revision(1)),
        hot: Some(revision(2)),
        restart_pending: vec!["execution.model".into()],
        error: None,
    }));
    let encoded = serde_json::to_value(ServerResult::Lifecycle(current.clone())).unwrap();
    assert_eq!(encoded["data"]["settings"]["hot"]["revision"], 2);
    let older: OlderLifecycleStatus = serde_json::from_value(encoded["data"].clone()).unwrap();
    assert_eq!(older.identity, current.identity);
    assert_eq!(older.generation, 3);
    let ServerResult::Lifecycle(decoded) = serde_json::from_value(encoded).unwrap() else {
        panic!("expected a lifecycle reply");
    };
    assert_eq!(decoded, current);
}

#[test]
fn a_reply_from_an_older_daemon_has_no_live_settings() {
    let mut encoded = serde_json::to_value(status(None)).unwrap();
    assert!(encoded.get("settings").is_none(), "{encoded}");
    encoded.as_object_mut().unwrap().remove("settings");
    let decoded: LifecycleStatus = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded.settings, None);
}

#[test]
fn empty_restart_lists_and_absent_errors_are_omitted() {
    let live = LiveSettingsStatus {
        structural: None,
        hot: Some(revision(1)),
        restart_pending: Vec::new(),
        error: None,
    };
    let encoded: Value = serde_json::to_value(&live).unwrap();
    assert_eq!(
        encoded,
        json!({"structural": null, "hot": {"revision": 1, "digest": revision(1).digest}})
    );
    let decoded: LiveSettingsStatus =
        serde_json::from_value(json!({"structural": null, "hot": null})).unwrap();
    assert_eq!(decoded, LiveSettingsStatus::default());
}

#[test]
fn update_busy_is_omitted_when_false_and_ignored_by_older_clients() {
    let mut current = status(None);
    let encoded = serde_json::to_value(&current).unwrap();
    assert!(encoded.get("update_busy").is_none());
    let decoded: LifecycleStatus = serde_json::from_value(encoded).unwrap();
    assert!(!decoded.update_busy);

    current.update_busy = true;
    let encoded = serde_json::to_value(ServerResult::Lifecycle(current.clone())).unwrap();
    assert_eq!(encoded["data"]["update_busy"], true);
    let older: OlderLifecycleStatus = serde_json::from_value(encoded["data"].clone()).unwrap();
    assert_eq!(older.identity, current.identity);
    assert!(older.admission_open);
    let ServerResult::Lifecycle(decoded) = serde_json::from_value(encoded).unwrap() else {
        panic!("expected a lifecycle reply");
    };
    assert_eq!(decoded, current);
}

#[test]
fn goals_paused_at_startup_is_omitted_at_zero_and_ignored_by_older_clients() {
    let mut current = status(None);
    let encoded = serde_json::to_value(&current).unwrap();
    assert!(
        encoded.get("goals_paused_at_startup").is_none(),
        "{encoded}"
    );
    // A reply from an older daemon has no count.
    let decoded: LifecycleStatus = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded.goals_paused_at_startup, 0);

    current.goals_paused_at_startup = 3;
    let encoded = serde_json::to_value(ServerResult::Lifecycle(current.clone())).unwrap();
    assert_eq!(encoded["data"]["goals_paused_at_startup"], 3);
    let older: OlderLifecycleStatus = serde_json::from_value(encoded["data"].clone()).unwrap();
    assert_eq!(older.identity, current.identity);
    let ServerResult::Lifecycle(decoded) = serde_json::from_value(encoded).unwrap() else {
        panic!("expected a lifecycle reply");
    };
    assert_eq!(decoded, current);
}
