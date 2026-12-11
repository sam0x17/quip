use super::*;
use std::os::unix::fs::symlink;

fn stage_fixture(root: &Directory) -> CommandId {
    let id = CommandId::new();
    let stage = generation_path(root, id);
    DirBuilder::new().mode(0o700).create(&stage).unwrap();
    fs::create_dir_all(stage.join("venv/bin")).unwrap();
    fs::create_dir_all(stage.join("python/bin")).unwrap();
    let python = stage.join("python/bin/python3.13");
    fs::write(&python, b"fixture interpreter").unwrap();
    fs::set_permissions(&python, fs::Permissions::from_mode(0o700)).unwrap();
    symlink("../../python/bin/python3.13", stage.join("venv/bin/python")).unwrap();
    id
}

#[test]
fn abandoned_generation_is_ignored_and_a_receipt_cannot_be_replaced() {
    let directory = tempfile::tempdir().unwrap();
    let root = open_root(&directory.path().join("engine")).unwrap();
    let old = stage_fixture(&root);
    let identity = Pins::identity();
    assert!(installed(root.path()).unwrap().is_none());

    let generation = stage_fixture(&root);
    publish(&root, &identity, generation).unwrap();
    assert!(publish(&root, &identity, old).is_err());
    let installed = installed(root.path()).unwrap().unwrap();
    assert_eq!(installed.directory(), generation_path(&root, generation));
    assert_eq!(
        installed.python(),
        installed.directory().join("venv/bin/python")
    );
}

#[test]
fn a_receipt_cannot_select_an_interpreter_from_outside_the_generation() {
    let directory = tempfile::tempdir().unwrap();
    let root = open_root(&directory.path().join("engine")).unwrap();
    let generation = stage_fixture(&root);
    publish(&root, &Pins::identity(), generation).unwrap();
    let python = generation_path(&root, generation).join("venv/bin/python");
    fs::remove_file(&python).unwrap();
    symlink("/bin/sh", python).unwrap();
    assert!(matches!(
        installed(root.path()),
        Err(ProvisionError::Invalid(_))
    ));
}

#[test]
fn the_environment_lock_is_exclusive_and_explicitly_released() {
    let directory = tempfile::tempdir().unwrap();
    let root = open_root(&directory.path().join("engine")).unwrap();
    let guard = operation_lock(&root).unwrap();
    let duplicate = guard.file().try_clone().unwrap();
    assert!(matches!(operation_lock(&root), Err(ProvisionError::Busy)));
    drop(guard);
    assert!(operation_lock(&root).is_ok());
    drop(duplicate);
}

#[test]
fn the_mac_manifest_pins_the_bootstrap_and_all_engine_dependencies() {
    let pins = Pins::load().unwrap();
    let manifest = pins.manifest(&Pins::identity()).unwrap();
    assert_eq!(manifest.artifacts().len(), 119);
    assert_eq!(manifest.total_bytes(), 552_800_776);
    let distributions: std::collections::BTreeSet<_> =
        pins.engine_distributions().map(|pin| &pin.name).collect();
    assert_eq!(distributions.len(), 114);
    assert!(distributions.iter().any(|name| *name == "omlx"));
    assert!(!distributions.iter().any(|name| *name == "setuptools-scm"));
}

#[tokio::test]
async fn extracts_git_commit_archives_without_publishing_global_metadata_as_a_file() {
    let directory = tempfile::tempdir().unwrap();
    let input = directory.path().join("commit.tar.gz");
    let output = directory.path().join("extracted");
    fs::create_dir(&output).unwrap();
    let mut archive = tar::Builder::new(flate2::write::GzEncoder::new(
        File::create(&input).unwrap(),
        flate2::Compression::fast(),
    ));
    for (path, kind, content) in [
        ("pax_global_header", b'g', &b"19 comment=fixture\n"[..]),
        ("package/pyproject.toml", b'0', &b"[project]\n"[..]),
    ] {
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(tar::EntryType::new(kind));
        header.set_mode(0o600);
        header.set_size(content.len() as u64);
        archive.append_data(&mut header, path, content).unwrap();
    }
    archive.into_inner().unwrap().finish().unwrap();

    archive::unpack(&input, &output, &DownloadCancellation::new())
        .await
        .unwrap();
    assert_eq!(
        archive::single_source(&output).unwrap(),
        output.join("package")
    );
    assert!(!output.join("pax_global_header").exists());
}

#[tokio::test]
async fn installer_process_cancellation_terminates_a_child_with_inherited_pipes() {
    let directory = tempfile::tempdir().unwrap();
    let ready = directory.path().join("ready");
    let mut command = tokio::process::Command::new("/bin/sh");
    command
        .args(["-c", "sleep 60 & printf ready > \"$1\"; wait", "fixture"])
        .arg(&ready);
    let token = DownloadCancellation::new();
    let probe = async {
        while !ready.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        token.cancel();
    };
    let work = async { tokio::join!(process::run(command, "running a fixture", &token), probe).0 };
    let result = tokio::time::timeout(std::time::Duration::from_secs(3), work)
        .await
        .unwrap();
    assert!(matches!(result, Err(ProvisionError::Cancelled)));
}
