use super::*;
use flate2::{Compression, write::GzEncoder};
use std::{
    os::unix::fs::{MetadataExt, symlink},
    sync::OnceLock,
};
use tar::EntryType;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

// The fixture "executables" contain only their two-letter names. No test
// executes a file or uses a public release URL for a download.
const TOOLS: [Tool; 2] = [
    Tool {
        name: "rg",
        notice: pins::LINUX[0].notice,
        url: "",
        bytes: 2,
        sha256: "5a5000a3f3ff868603876ea774d1d272912a4949e738597a944cfc6050b8d097",
        archive: Some(pins::Archive {
            member: "release/rg",
            bytes: 4096,
            sha256: "",
        }),
    },
    Tool {
        name: "jq",
        notice: pins::LINUX[1].notice,
        url: "",
        bytes: 2,
        sha256: "c84d384f2a25cca2a8fde5eb61b0f81f728e5f778a232211b176ea80143877bc",
        archive: None,
    },
];

fn temporary() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

fn archive(entries: &[(&str, EntryType, &[u8])]) -> Vec<u8> {
    let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    for &(name, kind, bytes) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(kind);
        header.set_size(bytes.len() as u64);
        header.set_mode(0o7777);
        tar.append_data(&mut header, name, bytes).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

#[test]
fn both_platform_manifests_pin_the_release_and_executable_separately() {
    for pins in [pins::LINUX, pins::MACOS] {
        let [rg, jq] = pins;
        let archive = rg.archive.unwrap();
        assert_eq!(rg.artifact().unwrap().sha256(), archive.sha256);
        assert_eq!(rg.artifact().unwrap().size(), archive.bytes);
        assert_ne!(archive.sha256, rg.sha256);
        assert!(rg.bytes < MAX_TAR_BYTES);
        assert_eq!(jq.artifact().unwrap().sha256(), jq.sha256);
        assert_eq!(jq.artifact().unwrap().size(), jq.bytes);
        assert_ne!(rg.notice, jq.notice);
        assert_ne!(generation(rg), generation(jq));
    }
}

#[test]
fn accepts_only_one_regular_member_of_the_pinned_size_at_the_exact_path() {
    let rg = TOOLS[0];
    let member = ("release/rg", EntryType::Regular, &b"rg"[..]);
    let other = ("other/rg", EntryType::Regular, &b"xx"[..]);
    assert_eq!(extract(rg, archive(&[other, member])).unwrap(), b"rg");
    assert!(extract(rg, archive(&[other])).is_err());
    assert!(extract(rg, archive(&[member, member])).is_err());
    assert!(extract(rg, archive(&[("release/rg", EntryType::Symlink, b"rg")])).is_err());
    assert!(extract(rg, archive(&[("release/rg", EntryType::Regular, b"r")])).is_err());
    let mut excess = vec![other; 64];
    excess.push(member);
    assert!(extract(rg, archive(&excess)).is_err());
}

async fn request(listener: &TcpListener, name: &str) -> TcpStream {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut lines = BufReader::new(&mut stream).lines();
        assert_eq!(
            lines.next_line().await.unwrap().unwrap(),
            format!("GET /{name} HTTP/1.1")
        );
        while !lines.next_line().await.unwrap().unwrap().is_empty() {}
        stream
    })
    .await
    .expect("loopback utility download request")
}

async fn serve(listener: &TcpListener, name: &str, asset: &[u8]) {
    let mut stream = request(listener, name).await;
    let header = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", asset.len());
    stream.write_all(header.as_bytes()).await.unwrap();
    stream.write_all(asset).await.unwrap();
}

#[tokio::test]
async fn skips_system_commands_and_cleans_up_cancelled_and_completed_downloads() {
    let root = temporary();
    let system = temporary();
    let path = system.path().as_os_str();
    for tool in TOOLS {
        let file = system.path().join(tool.name);
        fs::write(&file, []).unwrap();
        fs::set_permissions(file, Permissions::from_mode(0o700)).unwrap();
    }
    let token = DownloadCancellation::new();
    install(root.path(), path, &TOOLS, &token).await.unwrap();
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);

    fs::set_permissions(system.path().join("jq"), Permissions::from_mode(0o600)).unwrap();
    static URL: OnceLock<String> = OnceLock::new();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut tools = TOOLS;
    tools[1].url = URL.get_or_init(|| format!("http://{}/jq", listener.local_addr().unwrap()));

    let stop = token.child_token();
    let (result, _) = tokio::join!(install(root.path(), path, &tools, &stop), async {
        let _connection = request(&listener, "jq").await;
        stop.cancel();
    });
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);

    let (result, ()) = tokio::join!(
        install(root.path(), path, &tools, &token),
        serve(&listener, "jq", b"jq"),
    );
    result.unwrap();
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    let bins = directories(root.path(), &TOOLS);
    assert_eq!(bins.len(), 1);
    assert_eq!(fs::read(bins[0].join("jq")).unwrap(), b"jq");
    assert!(!bins[0].join("rg").exists());
    // Both fixture URLs are invalid here, so a second transfer would fail.
    install(root.path(), path, &TOOLS, &token).await.unwrap();
}

#[tokio::test]
async fn failed_jq_download_preserves_rg_and_only_jq_retries() {
    static RG_URL: OnceLock<String> = OnceLock::new();
    static JQ_URL: OnceLock<String> = OnceLock::new();
    static HASH: OnceLock<String> = OnceLock::new();
    let rg = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let jq = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let asset = archive(&[("release/rg", EntryType::Regular, b"rg")]);
    let mut tools = TOOLS;
    tools[0].url = RG_URL.get_or_init(|| format!("http://{}/rg", rg.local_addr().unwrap()));
    tools[1].url = JQ_URL.get_or_init(|| format!("http://{}/jq", jq.local_addr().unwrap()));
    let pin = tools[0].archive.as_mut().unwrap();
    pin.bytes = asset.len() as u64;
    pin.sha256 = HASH.get_or_init(|| digest(&asset));

    let root = temporary();
    let token = DownloadCancellation::new();
    let path = OsStr::new("");
    let (result, (), ()) = tokio::join!(
        install(root.path(), path, &tools, &token),
        serve(&rg, "rg", &asset),
        serve(&jq, "jq", b"xx"),
    );
    assert!(result.is_err());
    let first = directories(root.path(), &tools);
    assert_eq!(first.len(), 1);
    let inode = fs::metadata(first[0].join("rg")).unwrap().ino();

    tools[0].url = "";
    let (result, ()) = tokio::join!(
        install(root.path(), path, &tools, &token),
        serve(&jq, "jq", b"jq"),
    );
    result.unwrap();
    let bins = directories(root.path(), &tools);
    assert_eq!(bins.len(), 2);
    assert_eq!(bins[0], first[0]);
    assert_eq!(fs::metadata(bins[0].join("rg")).unwrap().ino(), inode);
    assert_eq!(fs::read(bins[1].join("jq")).unwrap(), b"jq");
}

fn stage(state: &Directory, tool: Tool, data: &[u8]) -> Directory {
    let stage = state.child(tool.name, true).unwrap().unwrap();
    stage.write(tool.name, data, || Ok(())).unwrap();
    stage
}

#[tokio::test]
async fn only_setup_renews_a_receipt_for_an_identical_private_copy() {
    let root = temporary();
    let state = private(root.path()).unwrap();
    let cancel = DownloadCancellation::new();
    let jq = TOOLS[1];
    publish(&state, &stage(&state, jq, b"jq"), jq, &cancel).unwrap();
    let bin = installed(&state, jq).unwrap().unwrap();
    let file = bin.join("jq");
    let receipt = bin.parent().unwrap().join("receipt.json");
    let previous = fs::read(&receipt).unwrap();
    let copy = root.path().join("copy");
    fs::copy(&file, &copy).unwrap();
    let inode = fs::metadata(&copy).unwrap().ino();
    assert_ne!(fs::metadata(&file).unwrap().ino(), inode);
    fs::rename(&copy, &file).unwrap();
    assert!(directories(root.path(), &TOOLS).is_empty());
    assert_eq!(fs::read(&receipt).unwrap(), previous);

    // The fixture URL is empty, so recovery must work offline.
    install_one(root.path(), OsStr::new(""), jq, &cancel)
        .await
        .unwrap();
    assert_eq!(directories(root.path(), &TOOLS), [bin]);
    assert_eq!(fs::metadata(file).unwrap().ino(), inode);
    assert_ne!(fs::read(receipt).unwrap(), previous);
}

#[tokio::test]
async fn setup_preserves_damaged_files_and_unrecognized_receipts() {
    let root = temporary();
    let state = private(root.path()).unwrap();
    let cancel = DownloadCancellation::new();
    let jq = TOOLS[1];
    publish(&state, &stage(&state, jq, b"jq"), jq, &cancel).unwrap();
    let bin = installed(&state, jq).unwrap().unwrap();
    let file = bin.join("jq");
    let receipt = bin.parent().unwrap().join("receipt.json");
    let previous = fs::read(&receipt).unwrap();
    let copy = root.path().join("copy");
    fs::write(&copy, b"xx").unwrap();
    fs::set_permissions(&copy, Permissions::from_mode(0o700)).unwrap();
    fs::rename(copy, &file).unwrap();
    let setup = || install_one(root.path(), OsStr::new(""), jq, &cancel);
    assert!(setup().await.is_err());
    assert_eq!(fs::read(&file).unwrap(), b"xx");
    assert_eq!(fs::read(&receipt).unwrap(), previous);

    fs::write(&file, b"jq").unwrap();
    fs::set_permissions(&file, Permissions::from_mode(0o600)).unwrap();
    assert!(setup().await.is_err());
    assert_eq!(fs::metadata(&file).unwrap().mode() & 0o7777, 0o600);
    fs::set_permissions(&file, Permissions::from_mode(0o700)).unwrap();
    fs::write(&receipt, b"unrelated").unwrap();
    assert!(setup().await.is_err());
    assert_eq!(fs::read(receipt).unwrap(), b"unrelated");
    assert!(directories(root.path(), &TOOLS).is_empty());
}

#[test]
fn concurrent_first_installs_keep_the_first_complete_generation() {
    let root = temporary();
    let state = private(root.path()).unwrap();
    let cancel = DownloadCancellation::new();
    let jq = TOOLS[1];
    let first = stage(&state, jq, b"jq");
    let peer = state.child("peer", true).unwrap().unwrap();
    let second = stage(&peer, jq, b"jq");
    publish(&state, &first, jq, &cancel).unwrap();
    let file = installed(&state, jq).unwrap().unwrap().join("jq");
    let inode = fs::metadata(&file).unwrap().ino();
    publish(&state, &second, jq, &cancel).unwrap();
    assert_eq!(fs::metadata(file).unwrap().ino(), inode);
    assert!(installed(&state, jq).unwrap().is_some());
}

#[test]
fn interrupted_receipt_write_leaves_first_install_retryable() {
    use quip_types::fault::{Action, Errno, FaultPlan};
    let root = temporary();
    let state = private(root.path()).unwrap();
    let cancel = DownloadCancellation::new();
    let jq = TOOLS[1];
    let interrupted = stage(&state, jq, b"jq");
    let fault = FaultPlan::new()
        .at(
            "settings.write.before_rename/receipt.json",
            Action::Error(Errno::Enospc),
        )
        .scoped(interrupted.path())
        .install();
    assert!(publish(&state, &interrupted, jq, &cancel).is_err());
    drop(fault);
    assert!(generation_dir(&state, jq).unwrap().is_none());
    let retry = state.child("retry", true).unwrap().unwrap();
    publish(&state, &stage(&retry, jq, b"jq"), jq, &cancel).unwrap();
    assert!(installed(&state, jq).unwrap().is_some());
}

#[test]
fn a_damaged_command_never_removes_the_other_directory_from_path() {
    let root = temporary();
    let state = private(root.path()).unwrap();
    let cancel = DownloadCancellation::new();
    let [rg, jq] = TOOLS;
    let asset = archive(&[("release/rg", EntryType::Regular, b"rg")]);
    publish(&state, &stage(&state, jq, b"jq"), jq, &cancel).unwrap();
    publish(&state, &stage(&state, rg, &asset), rg, &cancel).unwrap();
    let bins = directories(root.path(), &TOOLS);
    assert_eq!(bins.len(), 2);
    for (tool, bin) in TOOLS.into_iter().zip(&bins) {
        assert_eq!(
            fs::read(bin.parent().unwrap().join("NOTICE")).unwrap(),
            tool.notice
        );
        let file = bin.join(tool.name);
        assert_eq!(fs::read(&file).unwrap(), tool.name.as_bytes());
        assert_eq!(fs::metadata(file).unwrap().mode() & 0o7777, 0o700);
    }
    fs::write(bins[0].join("other"), []).unwrap();
    assert_eq!(directories(root.path(), &TOOLS), bins[1..]);
    fs::remove_file(bins[0].join("other")).unwrap();
    let replacement = state.path().join("replacement");
    fs::write(&replacement, b"xx").unwrap();
    fs::set_permissions(&replacement, Permissions::from_mode(0o700)).unwrap();
    fs::rename(replacement, bins[1].join("jq")).unwrap();
    assert_eq!(directories(root.path(), &TOOLS), bins[..1]);
}

#[test]
fn failed_verification_cancellation_and_collisions_leave_no_partial_installation() {
    let root = temporary();
    let state = private(root.path()).unwrap();
    let cancel = DownloadCancellation::new();
    let bad = archive(&[("release/rg", EntryType::Regular, b"xx")]);
    let bad_stage = stage(&state, TOOLS[0], &bad);
    assert!(publish(&state, &bad_stage, TOOLS[0], &cancel).is_err());
    assert!(directories(root.path(), &TOOLS).is_empty());

    let good = stage(&state, TOOLS[1], b"jq");
    let stop = cancel.child_token();
    stop.cancel();
    assert_eq!(
        publish(&state, &good, TOOLS[1], &stop).unwrap_err().kind(),
        io::ErrorKind::Interrupted
    );
    assert!(directories(root.path(), &TOOLS).is_empty());
    let destination = root.path().join(generation(TOOLS[1]));
    symlink(good.path(), &destination).unwrap();
    assert!(publish(&state, &good, TOOLS[1], &cancel).is_err());
    assert_eq!(fs::read_link(destination).unwrap(), good.path());
    assert!(installed(&state, TOOLS[1]).is_err());
}

#[test]
fn unsafe_state_paths_and_nonprivate_binaries_are_rejected() {
    let root = temporary();
    let state = private(root.path()).unwrap();
    let link = root.path().join("link");
    symlink(root.path(), &link).unwrap();
    assert!(private(&link.join(".")).is_err());
    assert!(private(Path::new("relative")).is_err());
    assert!(private(&root.path().join("link/..")).is_err());
    let unsafe_path = state.child("a:b", true).unwrap().unwrap();
    assert!(private(unsafe_path.path()).is_err());

    let staged = stage(&state, TOOLS[1], b"jq");
    publish(&state, &staged, TOOLS[1], &DownloadCancellation::new()).unwrap();
    let current = installed(&state, TOOLS[1]).unwrap().unwrap();
    let file = current.join("jq");
    fs::set_permissions(&file, Permissions::from_mode(0o755)).unwrap();
    assert!(installed(&state, TOOLS[1]).is_err());
    fs::remove_file(&file).unwrap();
    symlink(staged.path().join("jq"), file).unwrap();
    assert!(installed(&state, TOOLS[1]).is_err());
}

#[tokio::test]
async fn source_activation_installs_missing_ripgrep_only_after_the_launcher_switches() {
    use crate::{RuntimePaths, update_queue::UpdateQueue};

    static URL: OnceLock<String> = OnceLock::new();
    static HASH: OnceLock<String> = OnceLock::new();
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let asset = archive(&[("release/rg", EntryType::Regular, b"rg")]);
    let mut tools = TOOLS;
    tools[0].url = URL.get_or_init(|| format!("http://{}/rg", server.local_addr().unwrap()));
    let archive = tools[0].archive.as_mut().unwrap();
    archive.bytes = asset.len() as u64;
    archive.sha256 = HASH.get_or_init(|| digest(&asset));

    let root = temporary();
    let state = temporary();
    let paths = RuntimePaths::new(state.path(), root.path()).unwrap();
    let config = paths.config.canonicalize().unwrap();
    let queue = UpdateQueue::open(&paths).unwrap().unwrap();
    let launcher = config.join("quip");
    let rev = "e".repeat(40);
    let sha = "a".repeat(64);
    let staged = |digest: &str| Ok(config.join("service/bin").join(digest).join("quip"));
    let mut check = queue.begin_source_check(true, 1000).unwrap().unwrap();
    let candidate = check
        .stage_automatic(None, &sha, &launcher, staged)
        .unwrap();
    let exe = &candidate.executable;
    let mut receipt = tempfile::NamedTempFile::new_in(&config).unwrap();
    writeln!(receipt, "{rev}").unwrap();
    receipt
        .persist(config.join(format!("source-update-{sha}.rev")))
        .unwrap();
    let capture = || activation_install(&paths, exe, &rev, "".into(), tools[0], |_| Ok(true));
    assert!(capture().is_none());
    let claim = queue.claim(staged).unwrap().unwrap();
    assert!(
        activation_install(&paths, exe, &"f".repeat(40), "".into(), tools[0], |_| Ok(
            true
        ))
        .is_none()
    );
    assert!(
        activation_install(&paths, &launcher, &rev, "".into(), tools[0], |_| Ok(true)).is_none()
    );
    let pending = capture().unwrap();
    tokio::pin!(pending);
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut pending)
            .await
            .is_err()
    );
    assert!(directories(state.path(), &tools).is_empty());
    symlink(exe, &launcher).unwrap();
    claim.complete().unwrap();
    drop(check);
    let (result, ()) = tokio::join!(pending, serve(&server, "rg", &asset));
    result.unwrap();
    let bins = directories(state.path(), &tools);
    assert_eq!(bins.len(), 1);
    assert_eq!(fs::read(bins[0].join("rg")).unwrap(), b"rg");
    assert!(capture().is_none());
}

#[tokio::test]
async fn an_abandoned_or_replaced_source_approval_cannot_fetch_ripgrep() {
    use crate::{RuntimePaths, update_queue::UpdateQueue};
    let root = temporary();
    let state = temporary();
    let paths = RuntimePaths::new(state.path(), root.path()).unwrap();
    let config = paths.config.canonicalize().unwrap();
    let queue = UpdateQueue::open(&paths).unwrap().unwrap();
    let launcher = config.join("quip");
    let rev = "e".repeat(40);
    let sha = "a".repeat(64);
    let staged = |digest: &str| Ok(config.join("service/bin").join(digest).join("quip"));
    let candidate = queue.stage_explicit(None, &sha, &launcher, staged).unwrap();
    let exe = &candidate.executable;
    let mut receipt = tempfile::NamedTempFile::new_in(&config).unwrap();
    writeln!(receipt, "{rev}").unwrap();
    receipt
        .persist(config.join(format!("source-update-{sha}.rev")))
        .unwrap();

    // This tool has an invalid URL, so any attempted fetch would fail.
    let capture = || activation_install(&paths, exe, &rev, "".into(), TOOLS[0], |_| Ok(true));
    let claim = queue.claim(staged).unwrap().unwrap();
    assert!(capture().is_none());
    drop(claim);
    let _check = queue.begin_source_check(false, 1000).unwrap().unwrap();
    let claim = queue.claim(staged).unwrap().unwrap();
    let first = capture().unwrap();
    let abandoned = capture().unwrap();
    drop(claim);
    tokio::time::timeout(Duration::from_secs(2), abandoned)
        .await
        .unwrap()
        .unwrap();
    queue
        .stage_explicit(Some(candidate.id), &sha, &launcher, staged)
        .unwrap();
    let claim = queue.claim(staged).unwrap().unwrap();
    let second = capture().unwrap();
    let pinned = activation_install(&paths, exe, &rev, "".into(), TOOLS[0], |_| Ok(false)).unwrap();
    let system = temporary();
    let rg = system.path().join("rg");
    fs::write(&rg, b"existing").unwrap();
    fs::set_permissions(&rg, Permissions::from_mode(0o700)).unwrap();
    let on_path = activation_install(
        &paths,
        exe,
        &rev,
        system.path().as_os_str().to_owned(),
        TOOLS[0],
        |_| Ok(true),
    )
    .unwrap();
    // A replacement with the same digest must not authorize a stale worker.
    symlink(exe, &launcher).unwrap();
    claim.complete().unwrap();
    first.await.unwrap();
    pinned.await.unwrap();
    on_path.await.unwrap();
    assert_eq!(fs::read(rg).unwrap(), b"existing");
    fs::remove_file(&launcher).unwrap();
    second.await.unwrap();
    assert!(directories(state.path(), &TOOLS).is_empty());
}
