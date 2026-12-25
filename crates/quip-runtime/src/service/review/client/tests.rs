use super::*;

fn process() -> ProcessIdentity {
    ProcessIdentity {
        pid: if std::process::id() == 23 { 24 } else { 23 },
        start_identity: "fixture-start".into(),
        boot_identity: "fixture-boot".into(),
        process_group: None,
    }
}

struct Inspector(Option<ProcessIdentity>);
impl ProcessInspector for Inspector {
    fn identity(&self, _pid: u32) -> std::io::Result<Option<ProcessIdentity>> {
        Ok(self.0.clone())
    }
}

#[test]
fn only_the_original_process_is_accepted() {
    let peer = process();
    require_peer(&peer, &Inspector(Some(peer.clone()))).unwrap();
    assert!(require_peer(&peer, &Inspector(None)).is_err());
    for change in ["pid", "start", "boot", "group"] {
        let mut observed = peer.clone();
        match change {
            "pid" => observed.pid += 1,
            "start" => observed.start_identity.push('2'),
            "boot" => observed.boot_identity.push('2'),
            "group" => observed.process_group = Some(42),
            _ => unreachable!(),
        }
        assert!(
            require_peer(&peer, &Inspector(Some(observed))).is_err(),
            "{change}"
        );
    }
    for pid in [0, u32::MAX, std::process::id()] {
        let invalid = ProcessIdentity {
            pid,
            ..peer.clone()
        };
        assert!(require_peer(&invalid, &Inspector(Some(invalid.clone()))).is_err());
    }
}

async fn evidence(fixture: &update::tests::Fixture) -> InstalledClient {
    let status = fixture.daemon.inspect().await.unwrap().unwrap();
    let daemon = status.identity;
    let image = Image::from_metadata(&std::fs::symlink_metadata(&daemon.executable).unwrap());
    let server = InstalledDaemon {
        process: ProcessIdentity {
            pid: daemon.pid,
            ..process()
        },
        daemon,
        generation: status.generation,
        owner: fixture.manifest(),
        image,
    };
    InstalledClient {
        server,
        peer: process(),
    }
}

#[tokio::test]
async fn same_bytes_do_not_carry_a_witness_across_a_generation_or_instance() {
    let fixture = update::tests::Fixture::new(true).await;
    let original = evidence(&fixture).await;
    assert!(original == evidence(&fixture).await);
    for change in ["service", "lifecycle", "instance", "inode", "peer"] {
        let mut current = evidence(&fixture).await;
        match change {
            "service" => current.server.owner.generation += 1,
            "lifecycle" => current.server.generation += 1,
            "instance" => current.server.daemon.instance_id = CommandId::new(),
            "inode" => current.server.image.ino ^= 1,
            "peer" => current.peer.start_identity.push('2'),
            _ => unreachable!(),
        }
        assert!(original != current, "{change}");
    }
    let image = &original.server.image;
    let pid = original.peer.pid;
    let fields = format!("p{pid}\nftxt\nD0x{:x}\ni{}\n", image.dev, image.ino);
    assert!(maps_image(fields.as_bytes(), pid, image));
    assert!(!maps_image(fields.as_bytes(), pid + 1, image));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn mapping_rejects_a_copy_and_a_replacement_at_the_original_name() {
    use std::{fs, os::unix::fs::symlink};
    let fixture = update::tests::Fixture::new(true).await;
    let client = evidence(&fixture).await;
    let tree = tempfile::tempdir().unwrap();
    let pid = client.peer.pid;
    let task = tree.path().join(pid.to_string());
    fs::create_dir(&task).unwrap();
    let exe = task.join("exe");
    let selected = &client.server.daemon.executable;
    let check = || require_linux_mapping(tree.path(), pid, &client.server);
    assert!(check().is_err());
    symlink(selected, &exe).unwrap();
    check().unwrap();
    let copy = selected.with_extension("copy");
    fs::copy(selected, &copy).unwrap();
    fs::remove_file(&exe).unwrap();
    symlink(&copy, &exe).unwrap();
    assert!(check().is_err());
    fs::remove_file(&exe).unwrap();
    symlink(selected, &exe).unwrap();
    fs::rename(copy, selected).unwrap();
    assert!(check().is_err());
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod mapping;

pub(in crate::service) mod installed;
