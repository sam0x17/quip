use super::*;
use quip_types::fault::{Action, Errno, FaultPlan};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::time::Duration;

fn fixture() -> (tempfile::TempDir, Memory, SessionId, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let state = Directory::create(&temp.path().join("state")).unwrap();
    let memory = Memory::new(state.path());
    let id = SessionId::new();
    let path = state.path().join("memory").join(id.to_string());
    (temp, memory, id, path)
}

#[test]
fn chat_notes_are_private_lazy_and_inherited_only_once() {
    let (_temp, memory, parent, path) = fixture();
    let child = SessionId::new();
    assert_eq!(memory.read(parent).unwrap(), "");
    assert!(memory.prepare_snapshot(parent, child).unwrap().is_none());
    assert!(!memory.state.join("memory").exists());

    let text = "# Decisions\n\n- Use stable\n";
    memory.save(parent, "", text).unwrap();
    assert_eq!(memory.read(child).unwrap(), "");
    let pending = memory.prepare_snapshot(parent, child).unwrap().unwrap();
    assert_eq!(memory.read(child).unwrap(), "");
    drop(pending);
    assert_eq!(memory.read(child).unwrap(), "");
    memory
        .prepare_snapshot(parent, child)
        .unwrap()
        .unwrap()
        .publish()
        .unwrap();
    assert!(memory.prepare_snapshot(parent, child).unwrap().is_none());
    assert_eq!(memory.read(child).unwrap(), text);
    for dir in [&path, path.parent().unwrap()] {
        assert_eq!(fs::metadata(dir).unwrap().mode() & 0o777, 0o700);
    }
    for name in [LOCK, NOTES] {
        assert_eq!(fs::metadata(path.join(name)).unwrap().mode() & 0o777, 0o600);
    }
    memory.save(child, text, "Run checks").unwrap();
    assert!(memory.prepare_snapshot(parent, child).is_err());
    assert_eq!(memory.read(parent).unwrap(), text);
    memory.save(parent, text, "").unwrap();
    assert_eq!(memory.read(parent).unwrap(), "");
    assert_eq!(memory.read(child).unwrap(), "Run checks");
}

#[test]
fn full_size_notes_survive_oversized_edits_and_can_be_shortened_in_place() {
    let (_temp, memory, id, _) = fixture();
    let copy = memory.working(id).unwrap();
    let line = "- Keep this ★\n";
    let notes = line.repeat(1024 * 1024 / line.len());
    assert_eq!(notes.len(), 1024 * 1024);
    fs::write(copy.path(), &notes).unwrap();
    copy.flush().unwrap();

    fs::write(copy.path(), format!("{notes}x")).unwrap();
    assert_eq!(copy.flush().unwrap_err(), FULL);
    assert_eq!(memory.read(id).unwrap(), notes);

    let revised = notes.strip_suffix(line).unwrap();
    fs::write(copy.path(), revised).unwrap();
    copy.flush().unwrap();
    let reopened = Memory::new(&memory.state).working(id).unwrap();
    assert_eq!(fs::read_to_string(reopened.path()).unwrap(), revised);
}

#[test]
fn recall_refreshes_a_clean_copy_and_keeps_a_conflicting_edit_private() {
    let (_temp, memory, id, _) = fixture();
    let parent = memory.working(id).unwrap();
    let reviewer = memory.working(id).unwrap();
    fs::write(reviewer.path(), "reviewed").unwrap();
    reviewer.flush().unwrap();
    assert_eq!(parent.notes().unwrap(), "reviewed");
    assert_eq!(fs::read_to_string(parent.path()).unwrap(), "reviewed");
    fs::write(parent.path(), "correction").unwrap();
    parent.flush().unwrap();
    fs::write(reviewer.path(), "still editing").unwrap();
    assert_eq!(reviewer.flush().unwrap_err(), CONFLICT);
    assert_eq!(reviewer.notes().unwrap_err(), CONFLICT);
    assert_eq!(
        fs::read_to_string(reviewer.path()).unwrap(),
        "still editing"
    );
    assert_eq!(reviewer.flush().unwrap_err(), CONFLICT);
    assert_eq!(memory.read(id).unwrap(), "correction");
    fs::write(reviewer.path(), "reviewed").unwrap();
    assert_eq!(reviewer.notes().unwrap(), "correction");
}

#[test]
fn working_copies_detect_conflicts_nonfiles_and_unsafe_updates() {
    let (temp, memory, id, _path) = fixture();
    let first = memory.working(id).unwrap();
    let stale = memory.working(id).unwrap();
    fs::write(first.path(), "first").unwrap();
    first.flush().unwrap();
    fs::write(stale.path(), "second").unwrap();
    assert!(stale.flush().is_err());
    assert_eq!(memory.read(id).unwrap(), "first");
    for invalid in [
        vec![0xff],
        vec![0],
        b"password=synthetic-fixture".to_vec(),
        vec![b'x'; MAX_BYTES + 1],
    ] {
        fs::write(first.path(), invalid).unwrap();
        let error = first.flush().unwrap_err();
        assert!(!error.contains("fixture"));
        assert_eq!(memory.read(id).unwrap(), "first");
    }
    let outside = temp.path().join("other");
    fs::write(&outside, "outside").unwrap();
    fs::remove_file(first.path()).unwrap();
    assert!(first.flush().is_err());
    symlink(&outside, first.path()).unwrap();
    assert!(first.flush().is_err());
    fs::remove_file(first.path()).unwrap();
    fs::hard_link(&outside, first.path()).unwrap();
    assert!(first.flush().is_err());
    assert_eq!(memory.read(id).unwrap(), "first");
    let path = first.path().to_owned();
    drop(first);
    assert!(!path.parent().unwrap().exists());
    assert_eq!(fs::read_to_string(outside).unwrap(), "outside");
}

#[test]
fn settling_memory_saves_the_last_edit_and_excludes_late_writes() {
    let (_temp, memory, id, _path) = fixture();
    let copy = memory.working(id).unwrap();
    fs::write(copy.path(), "first").unwrap();
    copy.settle(|| true);
    assert_eq!(memory.read(id).unwrap(), "first");
    let pending = String::from("too late");
    fs::write(copy.path(), &pending).unwrap();
    // Even a worker with a matching first sample cannot publish it now.
    assert!(copy.observe(Some(&pending), || true).is_none());
    assert!(copy.flush().is_err());
    copy.settle(|| true);
    assert_eq!(memory.read(id).unwrap(), "first");

    // The store delivered queued input instead of ending this run.
    copy.resume();
    fs::write(copy.path(), "next").unwrap();
    copy.flush().unwrap();
    fs::write(copy.path(), "revoked").unwrap();
    copy.settle(|| false);
    assert!(copy.flush().is_err());
    assert_eq!(memory.read(id).unwrap(), "next");
}

#[tokio::test]
async fn watcher_observes_replaced_files_and_never_follows_a_link() {
    let (_temp, memory, id, _path) = fixture();
    let copy = Arc::new(memory.working(id).unwrap());
    let watch = copy.watch(|| true);
    fs::write(copy.path(), "first value").unwrap();
    copy.flush().unwrap();
    assert!(
        std::process::Command::new("sed")
            .args(["-i.bak", "s/first value/replace by rename/"])
            .arg(copy.path())
            .status()
            .unwrap()
            .success()
    );
    tokio::time::timeout(Duration::from_secs(8), async {
        while memory.read(id).unwrap() != "replace by rename" {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
    drop(copy);
    tokio::time::timeout(Duration::from_secs(3), watch)
        .await
        .unwrap()
        .unwrap();
}

#[test]
fn chat_memory_checks_each_directory_and_private_file() {
    let (temp, memory, id, path) = fixture();
    let elsewhere = Directory::create(&temp.path().join("elsewhere")).unwrap();
    let root = path.parent().unwrap();
    for linked in [root, &path] {
        symlink(elsewhere.path(), linked).unwrap();
        assert!(memory.read(id).is_err());
        assert!(memory.save(id, "", "v").is_err());
        assert!(
            memory
                .compare_migration(id, None, Some(&Migration::Skipped))
                .is_err()
        );
        assert_eq!(fs::read_dir(elsewhere.path()).unwrap().count(), 0);
        fs::remove_file(linked).unwrap();
        Directory::create(linked).unwrap();
    }
    fs::set_permissions(root, fs::Permissions::from_mode(0o750)).unwrap();
    assert!(memory.save(id, "", "v").is_err());
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();

    elsewhere
        .write(NOTES, b"- [a] outside\n", || Ok(()))
        .unwrap();
    let external = elsewhere.path().join(NOTES);
    let local = path.join(NOTES);
    symlink(&external, &local).unwrap();
    assert!(memory.read(id).is_err());
    assert!(memory.save(id, "", "v").is_err());
    fs::remove_file(&local).unwrap();
    fs::hard_link(&external, &local).unwrap();
    assert!(memory.read(id).is_err());
    assert!(memory.save(id, "", "v").is_err());
    assert_eq!(fs::read_to_string(&external).unwrap(), "- [a] outside\n");
}

#[test]
fn state_nested_in_a_checkout_cannot_create_notes() {
    let (temp, memory, id, _path) = fixture();
    fs::write(temp.path().join(".git"), "gitdir: elsewhere").unwrap();
    assert!(memory.save(id, "", "v").is_err());
    assert!(!memory.state.join("memory").exists());
}

#[test]
fn notes_and_decisions_share_a_nonblocking_lock_and_atomic_writes() {
    let (_temp, memory, id, path) = fixture();
    memory.save(id, "", "first").unwrap();
    let (dir, lock) = memory.locked(id).unwrap();
    assert!(memory.save(id, "first", "locked").is_err());
    assert!(
        memory
            .compare_migration(id, None, Some(&Migration::Skipped))
            .is_err()
    );
    assert_eq!(memory.read(id).unwrap(), "first");
    assert!(replace(&dir, NOTES, MAX_BYTES, Some(b"stale"), Some(b"new")).is_err());
    drop(lock);
    let fault = FaultPlan::new()
        .at(
            "settings.write.before_rename/MEMORY.md",
            Action::Error(Errno::Enospc),
        )
        .scoped(&path)
        .install();
    assert!(memory.save(id, "first", "second").is_err());
    assert_eq!(fault.hits("settings.write.before_rename"), 1);
    drop(fault);
    assert_eq!(memory.read(id).unwrap(), "first");
    assert_eq!(fs::read_dir(path).unwrap().count(), 2);
}

#[test]
fn migration_decisions_survive_restart_and_reject_stale_changes() {
    let (_temp, memory, id, path) = fixture();
    let running = Migration::Approved {
        child: SessionId::new(),
        branch: BranchId::new(),
        head: NodeId::new(),
    };
    assert!(memory.compare_migration(id, None, Some(&running)).unwrap());
    assert!(
        !memory
            .compare_migration(id, None, Some(&Migration::Skipped))
            .unwrap()
    );
    assert_eq!(
        Memory::new(&memory.state).migration(id).unwrap().as_ref(),
        Some(&running)
    );
    assert_eq!(memory.migration(SessionId::new()).unwrap(), None);
    assert!(memory.compare_migration(id, Some(&running), None).unwrap());
    assert!(
        memory
            .compare_migration(id, None, Some(&Migration::Skipped))
            .unwrap()
    );
    assert!(
        !memory
            .compare_migration(id, Some(&running), Some(&Migration::Skipped))
            .unwrap()
    );
    let file = path.join(DECISION);
    fs::write(&file, "malformed").unwrap();
    assert!(
        memory
            .compare_migration(id, None, Some(&Migration::Skipped))
            .is_err()
    );
    assert_eq!(fs::read_to_string(file).unwrap(), "malformed");
}
