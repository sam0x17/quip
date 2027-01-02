use super::*;
use quip_models::{
    catalog::{catalog_entry, mac_dflash},
    download::Artifact,
};
use sha2::{Digest, Sha256};
use std::{fs, os::unix::fs::symlink, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    time::timeout,
};

const PAYLOAD: &[u8] = b"draft";
const FILE: &str = "model.safetensors";

fn fixture(root: &Path, listener: &TcpListener, model: &str) -> Arc<Companion> {
    let pin = mac_dflash(catalog_entry(model).unwrap()).unwrap();
    let mut draft = Companion::new(root, pin).unwrap();
    let artifact = Artifact::new(
        FILE,
        &format!("http://{}/{FILE}", listener.local_addr().unwrap()),
        PAYLOAD.len() as u64,
        &Sha256::digest(PAYLOAD)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>(),
    )
    .unwrap();
    draft.manifest = ArtifactManifest::new(pin.revision, vec![artifact]).unwrap();
    Arc::new(draft)
}

// Hold the connection open during cancellation so the transfer cannot
// complete or fail for another reason before the generation is revoked.
async fn transfer(draft: &Arc<Companion>, listener: &TcpListener, reply: Option<&[u8]>) -> bool {
    let ready = Arc::new(AtomicBool::new(false));
    let wake = Arc::new(Notify::new());
    let revoked = Cancellation::new();
    draft
        .clone()
        .start(revoked.clone(), ready.clone(), wake.clone());
    timeout(Duration::from_secs(10), async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut lines = BufReader::new(&mut stream).lines();
        assert_eq!(
            lines.next_line().await.unwrap().unwrap(),
            format!("GET /{FILE} HTTP/1.1")
        );
        while !lines.next_line().await.unwrap().unwrap().is_empty() {}
        assert!(!ready.load(Ordering::Acquire));
        assert!(draft.ready().is_none());
        if let Some(bytes) = reply {
            let headers = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", bytes.len());
            stream.write_all(headers.as_bytes()).await.unwrap();
            stream.write_all(bytes).await.unwrap();
        } else {
            revoked.cancel();
        }
        // Wait for the detached installer to release its notifier before
        // checking for the absence of a wake, without guessing a sleep.
        while Arc::strong_count(&wake) > 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("companion transfer did not settle");
    let notified = timeout(Duration::ZERO, wake.notified()).await.is_ok();
    assert_eq!(ready.load(Ordering::Acquire), notified);
    assert_eq!(draft.ready().is_some(), notified);
    notified
}

#[tokio::test]
async fn verified_download_wakes_the_generation_and_both_muse_variants_reuse_it() {
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let draft = fixture(root.path(), &listener, "muse-glimmer-1-5-qad-abliterated");
    assert!(transfer(&draft, &listener, Some(PAYLOAD)).await);
    let weights = draft.weights.canonicalize().unwrap();
    assert_eq!(draft.ready(), Some(weights.clone()));
    assert_eq!(fs::read(weights.join(FILE)).unwrap(), PAYLOAD);

    let standard = fixture(root.path(), &listener, "muse-glimmer-1-5-standard");
    assert_eq!(standard.ready(), Some(weights.clone()));
    tokio::select! {
        result = standard.install(DownloadCancellation::new()) => result.unwrap(),
        _ = listener.accept() => panic!("verified companion downloaded twice"),
    }

    let extra = weights.join("unreviewed.safetensors");
    fs::write(&extra, PAYLOAD).unwrap();
    assert!(draft.ready().is_none());
    fs::remove_file(extra).unwrap();
    assert_eq!(draft.ready(), Some(weights.clone()));

    let moved = root.path().join("moved");
    fs::rename(&weights, &moved).unwrap();
    symlink(&moved, &weights).unwrap();
    assert!(draft.ready().is_none());
    fs::remove_file(&weights).unwrap();
    fs::rename(moved, &weights).unwrap();
    assert_eq!(draft.ready(), Some(weights.clone()));

    let changed = root.path().join("changed");
    fs::write(&changed, b"stale").unwrap();
    fs::rename(changed, weights.join(FILE)).unwrap();
    assert!(draft.ready().is_none());
}

#[tokio::test]
async fn revoked_or_corrupt_download_never_wakes_the_generation() {
    for reply in [None, Some(&b"wrong"[..])] {
        let root = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let draft = fixture(root.path(), &listener, "muse-glimmer-1-5-qad-abliterated");
        assert!(!transfer(&draft, &listener, reply).await);
    }
}
