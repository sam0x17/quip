use super::*;
use crate::update_queue::UpdateQueue;
use std::os::unix::fs::{MetadataExt, symlink};

// Simulate loss of the CLI after the service update settled, before the
// launcher was published and its approval was consumed.
async fn ready() -> (Fixture, UpdateQueue, PathBuf) {
    let mut f =
        Fixture::with_platform(true, InstallationName::Quip, ServicePlatform::Systemd).await;
    let launcher = f.daemon.layout.identity.home.join("quip");
    let queue = UpdateQueue::open(&f.manager.spec.paths).unwrap().unwrap();
    let update = f.pending_update();
    queue
        .stage_for_install(None, &ownership::hash(CANDIDATE), Some(&launcher), |_| {
            Ok(update.candidate.executable.clone())
        })
        .unwrap();
    f.manager.update().await.unwrap();
    f.manager.spec.executable = update.candidate.executable;
    (f, queue, launcher)
}

#[tokio::test]
async fn readiness_accepts_missing_entries_relative_links_and_verified_binary_copies() {
    for kind in [
        "missing",
        "previous link",
        "current link",
        "previous copy",
        "current copy",
    ] {
        let (f, queue, path) = ready().await;
        let owner = f.manifest();
        let previous = owner.previous.unwrap().executable;
        let current = owner.current.executable;
        let source = if kind.starts_with("previous") {
            &previous
        } else {
            &current
        };
        if kind.ends_with("link") {
            symlink(source.strip_prefix(path.parent().unwrap()).unwrap(), &path).unwrap();
        } else if kind.ends_with("copy") {
            fs::copy(source, &path).unwrap();
        }
        let original = fs::symlink_metadata(&path).ok();
        f.manager
            .finish_ready_launcher(|entry, executable, before| {
                assert_eq!(entry, path);
                assert_eq!(executable, current);
                assert_eq!(
                    before.map(MetadataExt::ino),
                    original.as_ref().map(MetadataExt::ino)
                );
                let tmp = entry.with_extension("new");
                symlink(executable, &tmp)?;
                fs::rename(tmp, entry)
            })
            .unwrap();
        assert_eq!(fs::read_link(&path).unwrap(), current, "{kind}");
        assert!(!queue.has_pending().unwrap());
    }
}

#[tokio::test]
async fn readiness_leaves_unrelated_and_ambiguous_entries_alone() {
    let (f, queue, path) = ready().await;
    let approval = queue.pending_approval().unwrap().unwrap();
    let unrelated = path.with_extension("other");
    fs::write(&unrelated, BEFORE).unwrap();
    fs::set_permissions(&unrelated, fs::Permissions::from_mode(0o700)).unwrap();
    for kind in [
        "other link",
        "dangling link",
        "wrong bytes",
        "multiple links",
    ] {
        match kind {
            "other link" => symlink(&unrelated, &path).unwrap(),
            "dangling link" => symlink("missing", &path).unwrap(),
            "wrong bytes" => {
                fs::write(&path, vec![b'x'; BEFORE.len()]).unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            }
            _ => fs::hard_link(&unrelated, &path).unwrap(),
        }
        let inode = fs::symlink_metadata(&path).unwrap().ino();
        assert!(
            f.manager
                .finish_ready_launcher(|_, _, _| panic!("overwriting {kind}"))
                .is_err()
        );
        assert_eq!(fs::symlink_metadata(&path).unwrap().ino(), inode);
        assert_eq!(queue.pending_approval().unwrap(), Some(approval.clone()));
        fs::remove_file(&path).unwrap();
    }
}

#[tokio::test]
async fn retry_after_link_creation_does_not_publish_twice() {
    let (f, queue, launcher) = ready().await;
    assert!(
        f.manager
            .finish_ready_launcher(|path, executable, before| {
                assert!(before.is_none());
                symlink(executable, path)?;
                Err(std::io::Error::other("interrupted before directory sync"))
            })
            .is_err()
    );
    assert!(queue.has_pending().unwrap());
    f.manager
        .finish_ready_launcher(|_, _, _| panic!("already linked"))
        .unwrap();
    assert_eq!(fs::read_link(launcher).unwrap(), f.manager.spec.executable);
    assert!(!queue.has_pending().unwrap());
}
