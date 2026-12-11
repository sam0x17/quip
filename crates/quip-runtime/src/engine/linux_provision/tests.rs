use super::*;
use flate2::{Compression, write::GzEncoder};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{io::Write, os::unix::fs::symlink};

fn sample(bytes: &[u8]) -> String {
    pins::hex(&Sha256::digest(bytes))
}

fn fixture(archive: &[u8], kind: &str, content: &[u8]) -> Pins {
    serde_json::from_value(json!({
        "source": "fixture", "oci_manifest": "fixture", "packages": [{
            "kind": kind, "cache_name": "payload", "bytes": archive.len(),
            "sha256": sample(archive), "url":"https://example.com/generation",
            "members": [{"member":"app/llama-server","name":"llama-server",
                "bytes":content.len(), "sha256":sample(content)}],
        }]
    }))
    .unwrap()
}

fn archive(entries: &[(&str, &[u8], Option<&str>)]) -> Vec<u8> {
    let zip = GzEncoder::new(Vec::new(), Compression::fast());
    let mut tar = tar::Builder::new(zip);
    for &(path, data, link) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o755);
        header.set_size(data.len() as u64);
        if let Some(target) = link {
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_link_name(target).unwrap();
        }
        tar.append_data(&mut header, path, data).unwrap();
    }
    tar.into_inner().unwrap().finish().unwrap()
}

#[test]
fn generation_preserves_receipt_and_detects_replacement_and_library_injection() {
    let root = tempfile::tempdir().unwrap();
    let store = Directory::create(&root.path().join("cache")).unwrap();
    let image = archive(&[
        ("app/llama-server", b"server", None),
        ("app/ignored", b"", Some("/outside")),
    ]);
    fs::write(store.path().join("payload"), &image).unwrap();
    let pins = fixture(&image, "oci", b"server");
    let id = CommandId::new();
    let mut staged = build_generation(
        store.path(),
        id,
        store.path(),
        &pins,
        &DownloadCancellation::new(),
    )
    .unwrap();
    let environment = &staged.environment;
    let files = std::mem::take(&mut staged.files);
    assert_eq!(fs::read(environment.executable()).unwrap(), b"server");
    assert!(!environment.library_directory().join("ignored").exists());
    let receipt = serde_json::to_vec(&Receipt {
        version: 1,
        generation: id,
        files,
    })
    .unwrap();
    assert_eq!(
        verify_receipt(&store, &pins, &receipt).unwrap(),
        *environment
    );
    let extra = environment.library_directory().join("rogue.so");
    symlink("/tmp", &extra).unwrap();
    assert!(verify_receipt(&store, &pins, &receipt).is_err());
    fs::remove_file(extra).unwrap();
    fs::write(environment.executable(), b"changed").unwrap();
    assert!(verify_receipt(&store, &pins, &receipt).is_err());
}

#[test]
fn malformed_layers_and_cancellation_leave_no_installable_generation() {
    let temp = tempfile::tempdir().unwrap();
    let root = Directory::create(&temp.path().join("state")).unwrap();
    let cancel = DownloadCancellation::new();
    let link = archive(&[("app/llama-server", b"", Some("../foreign"))]);
    let duplicate = archive(&[
        ("app/llama-server", b"ok", None),
        ("app/llama-server", b"ok", None),
    ]);
    let corrupt = archive(&[("app/llama-server", b"no", None)]);
    for bytes in [link, duplicate, corrupt] {
        fs::write(root.path().join("payload"), &bytes).unwrap();
        let pins = fixture(&bytes, "oci", b"ok");
        let id = CommandId::new();
        assert!(build_generation(root.path(), id, root.path(), &pins, &cancel).is_err());
        assert!(!root.path().join(format!("generation-{id}")).exists());
    }
    cancel.cancel();
    assert!(matches!(
        build_generation(
            root.path(),
            CommandId::new(),
            root.path(),
            &fixture(b"", "file", b""),
            &cancel
        ),
        Err(ProvisionError::Cancelled)
    ));
}

#[test]
fn malformed_deb_does_not_run_package_scripts() {
    let temp = tempfile::tempdir().unwrap();
    let marker = temp.path().join("executed");
    let script = format!("#!/bin/sh\ntouch '{}'\n", marker.display());
    let mut deb = ar::Builder::new(Vec::new());
    deb.append(
        &ar::Header::new(b"control.tar".to_vec(), script.len() as u64),
        script.as_bytes(),
    )
    .unwrap();
    let bytes = deb.into_inner().unwrap();
    fs::write(temp.path().join("payload"), &bytes).unwrap();
    let pins = fixture(&bytes, "deb", b"ok");
    assert!(
        build_generation(
            temp.path(),
            CommandId::new(),
            temp.path(),
            &pins,
            &DownloadCancellation::new()
        )
        .is_err()
    );
    assert!(!marker.exists());
}

#[test]
fn pinned_generation_contains_the_server_cpu_cuda_and_vision_libraries() {
    let pins = Pins::load().unwrap();
    assert_eq!(pins.manifest(None).unwrap().artifacts().len(), 6);
    for required in [
        "llama-server",
        "libllama-server-impl.so",
        "libmtmd.so.1",
        "libggml-cpu-x64.so",
        "libggml-cuda.so",
        "libcudart.so.12",
        "libcublas.so.12",
        "libcublasLt.so.12",
        "libnccl.so.2",
        "libnccl2-LICENSE",
        "cuda-cudart-12-8-LICENSE",
        "libcublas-12-8-LICENSE",
        "llama.cpp-LICENSE",
    ] {
        assert!(pins.members().any(|m| m.name == required), "{required}");
    }
    assert!(!pins.members().any(|m| m.name.starts_with("libcuda.so.")));
}

#[test]
fn component_identities_follow_only_their_own_files() {
    let pins = Pins::load().unwrap();
    let binary = binary_identity();
    let runtime = runtime_identity();
    assert_eq!(binary, pins.component_identity(pins::Format::Oci));
    assert_eq!(runtime, pins.component_identity(pins::Format::Deb));
    assert_ne!(binary, runtime);
    assert!(binary.len() == 64 && runtime.len() == 64);

    let mut changed = Pins::load().unwrap();
    let cuda = changed
        .packages
        .iter_mut()
        .find(|pkg| pkg.kind == pins::Format::Deb)
        .unwrap();
    cuda.members[0].sha256 = sample(b"another CUDA build");
    assert_eq!(changed.component_identity(pins::Format::Oci), binary);
    assert_ne!(changed.component_identity(pins::Format::Deb), runtime);
}

#[tokio::test]
#[ignore = "requires the private cache of digest-pinned Linux CUDA runtime archives"]
async fn real_offline_generation() {
    // The supplied root contains assets-<identity>/ with the six pinned files.
    // Only populate this test variable with a disposable provisioning root.
    let root = PathBuf::from(std::env::var_os("QUIP_TEST_CUDA_PROVISION_ROOT").unwrap());
    assert!(root.is_absolute());
    let called = std::cell::Cell::new(false);
    let cancel = DownloadCancellation::new();
    let first = install(&root, &cancel, |event| {
        if matches!(event, ProvisionProgress::Step(_)) {
            called.set(true);
        }
    })
    .await
    .unwrap();
    assert!(called.get(), "use a fresh disposable destination");
    assert_eq!(installed(&root).unwrap().unwrap(), first);
    assert_eq!(
        install(&root, &cancel, |_| panic!(
            "cached setup performed extra work"
        ))
        .await
        .unwrap(),
        first
    );
    writeln!(
        io::stdout(),
        "Verified executable {}",
        first.executable().display()
    )
    .unwrap();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64", target_env = "gnu"))]
#[tokio::test]
async fn host_linker_checks_both_the_server_and_cuda_module() {
    let root = tempfile::tempdir().unwrap();
    let app = root.path().canonicalize().unwrap();
    let executable = std::env::current_exe().unwrap();
    let environment = LinuxEnvironment {
        directory: app.clone(),
        app: app.clone(),
        executable: executable.clone(),
    };
    let error = environment.check_host_libraries().await.unwrap_err();
    assert!(error.to_string().contains("libggml-cuda.so"));
    symlink(executable, app.join("libggml-cuda.so")).unwrap();
    environment.check_host_libraries().await.unwrap();
}

/// A process that another thread starts while provisioning holds a copy of
/// the operation lock's open file description until the process execs. A
/// duplicate descriptor stands in for that child's copy: dropping the lock
/// lets the next provisioning start anyway.
#[test]
fn a_dropped_operation_lock_is_free_while_a_starting_process_shares_it() {
    let temp = tempfile::tempdir().unwrap();
    let root = Directory::create(&temp.path().join("cuda")).unwrap();
    let lock = operation_lock(&root).unwrap();
    assert!(matches!(operation_lock(&root), Err(ProvisionError::Busy)));
    let shared = lock.file().try_clone().unwrap();
    drop(lock);
    assert!(operation_lock(&root).is_ok());
    drop(shared);
}
