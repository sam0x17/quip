use super::{
    journal::{client, create},
    *,
};
use quip_test_support::{
    bounded::bounded,
    fault::{Action, Errno, FaultPlan},
    store_oracle::consistent,
};
use quip_types::*;
use std::fs;

#[tokio::test]
async fn environment_enospc_creates_no_session() {
    let dirs = RuntimeDirs::new("snapshot");
    let mut owner = daemon(&dirs, None);
    owner.ready().await;
    let fault = FaultPlan::new().cli(
        "environment.save.before_rename",
        Action::Error(Errno::Enospc),
    );
    let output = run(
        cli(&dirs).args(["session", "new"]).envs(fault.to_env()),
        &[],
    );
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("No space left on device"),
        "{output:?}"
    );
    let mut rpc = client(&dirs).await;
    assert!(matches!(
        bounded(rpc.request(ClientAction::Status)).await.unwrap(),
        ServerResult::Status { last_event: 0, .. }
    ));
    let snapshots = dirs.state.join("environments");
    assert_eq!(fs::read_dir(&snapshots).unwrap().count(), 0);
    let chat = new_chat(&dirs);
    assert!(
        snapshots
            .join(format!("{}.json", chat.environment.unwrap()))
            .is_file()
    );
    owner.sigkill();
    consistent(&dirs.state.join("journal.sqlite3"));
}

#[tokio::test]
async fn journal_and_upload_refusals_name_the_area_and_leave_reads_available() {
    let dirs = RuntimeDirs::new("areas");
    let plan = FaultPlan::new()
        .daemon(
            "journal.commit.before/create_session",
            Action::Error(Errno::Enospc),
        )
        .on_hit(1)
        .daemon("blob.write.data", Action::Error(Errno::Edquot))
        .on_hit(1);
    let mut owner = daemon(&dirs, Some(&plan));
    owner.ready().await;
    let mut rpc = client(&dirs).await;
    for (action, area) in [
        (
            ClientAction::Execute(Box::new(create(&dirs, 0))),
            StorageArea::Journal,
        ),
        (
            ClientAction::StoreTextBlob {
                base64: "eA==".into(),
            },
            StorageArea::Blobs,
        ),
    ] {
        let before = bounded(rpc.request(ClientAction::Status)).await.unwrap();
        let error = bounded(rpc.request(action.clone())).await.unwrap_err();
        let quip_runtime::RuntimeError::Remote(error) = error else {
            panic!("{error}")
        };
        assert_eq!(error, ProtocolError::storage_full(area));
        let after = bounded(rpc.request(ClientAction::Status)).await.unwrap();
        assert_eq!(
            serde_json::to_value(before).unwrap(),
            serde_json::to_value(after).unwrap()
        );
        let first = bounded(rpc.request(action.clone())).await.unwrap();
        let again = bounded(rpc.request(action)).await.unwrap();
        assert_eq!(
            serde_json::to_value(first).unwrap(),
            serde_json::to_value(again).unwrap()
        );
    }
    owner.sigkill();
    consistent(&dirs.state.join("journal.sqlite3"));
}

#[tokio::test]
async fn exiting_before_blob_publication_leaves_only_a_hidden_partial() {
    let dirs = RuntimeDirs::new("publish");
    let plan = FaultPlan::new().daemon("blob.write.before_publish", Action::Exit(73));
    let mut owner = daemon(&dirs, Some(&plan));
    owner.ready().await;
    let mut rpc = client(&dirs).await;
    let upload = ClientAction::StoreTextBlob {
        base64: "eA==".into(),
    };
    assert!(bounded(rpc.request(upload.clone())).await.is_err());
    let status = bounded(async {
        loop {
            if let Some(status) = owner.try_wait() {
                break status;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await;
    assert_eq!(status.code(), Some(73));
    let blobs = dirs.state.join("blobs");
    let entries: Vec<_> = fs::read_dir(&blobs)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(entries.len(), 1);
    assert!(entries[0].to_str().unwrap().starts_with(".partial-"));
    let mut next = daemon(&dirs, None);
    next.ready().await;
    let mut rpc = client(&dirs).await;
    let ServerResult::StoredBlob(reference) = bounded(rpc.request(upload)).await.unwrap() else {
        panic!("expected blob")
    };
    assert_eq!(fs::read(blobs.join(reference.sha256)).unwrap(), b"x");
    next.sigkill();
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "storage/full.rs"]
mod full;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn full_volume_refuses_mutations_and_fail_stops_unpersistable_fences() {
    let Some(volume) = quip_test_support::small_volume::SmallVolume::acquire() else {
        return;
    };
    full::idle(&volume).await;
    volume.wait_for_cleanup().await;
    full::active(&volume).await;
    volume.wait_for_cleanup().await;
}
