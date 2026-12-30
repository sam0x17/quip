use super::*;
use quip_secrets::active::Vault;
use quip_types::{
    CommandId,
    fault::{Action, Errno, FaultPlan},
    secret_use::Reference,
};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::time::Duration;

impl Memory {
    fn save(&self, id: SessionId, previous: &str, text: &str) -> Result<(), String> {
        self.persist(id, stamp(previous), &self.sample(text.to_owned()).text)
    }
}

fn active_fixture(memory: Memory) -> (Memory, Vault<Reference>) {
    let vault = Vault::default();
    let secrets = SecretRedactor::default().with_active(vault.filter());
    (memory.with_secrets(Arc::new(secrets)), vault)
}

fn mark(vault: &Vault<Reference>, text: &str) -> Reference {
    let reference = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
    assert!(
        vault
            .insert_bytes(reference.clone(), text.as_bytes())
            .is_ok()
    );
    reference
}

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
fn observer_edits_replace_both_private_copies_and_advance_the_baseline() {
    let (_temp, memory, id, path) = fixture();
    let original = "- Stable\n- Obsolete\n";
    let revised = "- Stable\n";
    let copy = memory.session_working(id).unwrap();
    assert!(copy.refine("", original, || true).is_err());
    assert!(!path.exists());
    fs::write(copy.path(), original).unwrap();
    copy.flush().unwrap();
    copy.refine(original, revised, || true).unwrap();
    for file in [copy.path(), &path.join(NOTES)] {
        assert_eq!(fs::read_to_string(file).unwrap(), revised);
        assert_eq!(fs::metadata(file).unwrap().mode() & 0o777, 0o600);
    }
    assert!(copy.refine(original, "stale", || true).is_err());
    fs::write(copy.path(), "Correction").unwrap();
    copy.settle(|| true);
    assert!(copy.refine("Correction", "late", || true).is_err());
    assert_eq!(memory.read(id).unwrap(), "Correction");
}

#[test]
fn observer_edits_preserve_pending_local_changes_and_newer_saved_notes() {
    let (_temp, memory, id, _) = fixture();
    memory.save(id, "", "Original").unwrap();
    let copy = memory.working(id).unwrap();
    let checks = std::cell::Cell::new(0);
    let allowed = || {
        if checks.replace(1) == 1 {
            fs::write(copy.path(), "Editing").unwrap();
        }
        true
    };
    assert!(copy.refine("Original", "Proposal", allowed).is_err());
    assert_eq!(fs::read_to_string(copy.path()).unwrap(), "Editing");
    assert_eq!(memory.read(id).unwrap(), "Original");

    fs::write(copy.path(), "Original").unwrap();
    memory.save(id, "Original", "Newer").unwrap();
    assert!(copy.refine("Original", "Proposal", || true).is_err());
    assert!(copy.refine("Original", "Newer", || true).is_err());
    assert_eq!(fs::read_to_string(copy.path()).unwrap(), "Original");
    copy.settle(|| true);
    assert_eq!(memory.read(id).unwrap(), "Newer");
}

// Edit the working file at the permission check between publication and
// refresh. No timer or watcher scheduling is needed to hit this window.
fn edit_during_observer_refresh(copy: &Working, saved: &std::path::Path) {
    copy.refine("Original", "Published", || {
        if fs::read_to_string(saved).unwrap() == "Published" {
            fs::write(copy.path(), "Later edit").unwrap();
        }
        true
    })
    .unwrap();
    assert_eq!(fs::read_to_string(copy.path()).unwrap(), "Later edit");
    assert_eq!(fs::read_to_string(saved).unwrap(), "Published");
}

#[test]
fn observer_refresh_preserves_a_later_local_edit_through_settlement_and_reuse() {
    let (_temp, memory, id, path) = fixture();
    memory.save(id, "", "Original").unwrap();
    let copy = memory.session_working(id).unwrap();
    edit_during_observer_refresh(&copy, &path.join(NOTES));
    // Recall cannot discard pending local work.
    assert_eq!(copy.notes().unwrap_err(), CONFLICT);
    copy.settle(|| true);
    copy.park();
    assert_eq!(memory.read(id).unwrap(), "Later edit");
    let next = memory.session_working(id).unwrap();
    assert_eq!(next.path(), copy.path());
    assert_eq!(fs::read_to_string(next.path()).unwrap(), "Later edit");
}

#[test]
fn observer_refresh_does_not_advance_past_another_writers_save() {
    let (_temp, memory, id, path) = fixture();
    memory.save(id, "", "Original").unwrap();
    let copy = memory.working(id).unwrap();
    edit_during_observer_refresh(&copy, &path.join(NOTES));
    memory.save(id, "Published", "Other writer").unwrap();
    assert_eq!(copy.flush().unwrap_err(), CONFLICT);
    assert_eq!(copy.notes().unwrap_err(), CONFLICT);
    assert_eq!(fs::read_to_string(copy.path()).unwrap(), "Later edit");
    copy.settle(|| true);
    assert_eq!(memory.read(id).unwrap(), "Other writer");
}

#[test]
fn observer_confirms_a_visible_rename_after_an_ambiguous_write_error() {
    for durable in [true, false] {
        let (_temp, memory, id, path) = fixture();
        memory.save(id, "", "Original").unwrap();
        let copy = memory.working(id).unwrap();
        let scope = if durable {
            path.as_path()
        } else {
            copy.path().parent().unwrap()
        };
        let fault = FaultPlan::new()
            .at(
                "settings.write.after_rename/MEMORY.md",
                Action::Error(Errno::Enospc),
            )
            .scoped(scope)
            .install();
        copy.refine("Original", "Published", || true).unwrap();
        assert_eq!(fault.hits("settings.write.after_rename"), 1);
        drop(fault);
        assert_eq!(memory.read(id).unwrap(), "Published");
        assert_eq!(fs::read_to_string(copy.path()).unwrap(), "Published");
        assert_eq!(copy.notes().unwrap(), "Published");
        fs::write(copy.path(), "Later edit").unwrap();
        copy.flush().unwrap();
        assert_eq!(memory.read(id).unwrap(), "Later edit");
    }
}

#[test]
fn observer_edits_survive_a_failed_refresh_of_the_disposable_file() {
    let (_temp, memory, id, _) = fixture();
    memory.save(id, "", "Original").unwrap();
    let copy = memory.working(id).unwrap();
    let fault = FaultPlan::new()
        .at(
            "settings.write.before_rename/MEMORY.md",
            Action::Error(Errno::Enospc),
        )
        .scoped(copy.path().parent().unwrap())
        .install();
    copy.refine("Original", "Saved", || true).unwrap();
    assert_eq!(fault.hits("settings.write.before_rename"), 1);
    drop(fault);
    assert_eq!(fs::read_to_string(copy.path()).unwrap(), "Original");
    copy.flush().unwrap();
    assert_eq!(copy.notes().unwrap(), "Saved");
    assert_eq!(fs::read_to_string(copy.path()).unwrap(), "Saved");
}

#[test]
fn observer_edits_recheck_permission_secrets_and_storage_before_publication() {
    let (_temp, memory, id, path) = fixture();
    let (memory, vault) = active_fixture(memory);
    memory.save(id, "", "Original").unwrap();
    let copy = memory.working(id).unwrap();
    let allowed = std::cell::Cell::new(true);
    assert!(
        copy.refine("Original", "Denied", || allowed.replace(false))
            .is_err()
    );
    let reference = mark(&vault, "/fixture-value");
    for invalid in [
        "Keep /fixture-value",
        "password=synthetic-fixture",
        "control\0",
    ] {
        assert!(copy.refine("Original", invalid, || true).is_err());
    }
    let fault = FaultPlan::new()
        .at(
            "settings.write.before_rename/MEMORY.md",
            Action::Error(Errno::Enospc),
        )
        .scoped(&path)
        .install();
    assert!(copy.refine("Original", "Unpublished", || true).is_err());
    assert_eq!(fault.hits("settings.write.before_rename"), 1);
    drop(fault);
    assert!(vault.clear(&reference));
    assert!(copy.refine("Original", "Revoked", || true).is_err());
    copy.settle(|| true);
    assert_eq!(fs::read_to_string(copy.path()).unwrap(), "Original");
    assert_eq!(memory.read(id).unwrap(), "Original");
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
    assert!(copy.observe(Some(stamp(&pending)), || true).is_none());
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

#[test]
fn active_values_are_filtered_in_the_working_copy_and_on_disk() {
    let (_temp, memory, id, path) = fixture();
    let (memory, vault) = active_fixture(memory);
    let copy = memory.working(id).unwrap();
    let reference = mark(&vault, "/fixture-a");
    mark(&vault, "a\nfixture-b");
    mark(&vault, "★");
    let text = format!(
        "Keep {} here.\n/fixture-a\nfixture-b ★\n",
        reference.label()
    );
    fs::write(copy.path(), &text).unwrap();
    copy.flush().unwrap();
    let saved = fs::read_to_string(path.join(NOTES)).unwrap();
    assert!(saved.starts_with(&format!("Keep {} here.", reference.label())));
    for part in ["/fixture", "fixture-b", "★"] {
        assert!(!saved.contains(part));
    }
    assert_eq!(fs::read_to_string(copy.path()).unwrap(), saved);
    assert_eq!(copy.notes().unwrap(), saved);
    assert_eq!(fs::metadata(copy.path()).unwrap().mode() & 0o777, 0o600);
    fs::write(copy.path(), "password=unknown-fixture ★").unwrap();
    assert!(copy.flush().is_err());
    assert_eq!(fs::read_to_string(path.join(NOTES)).unwrap(), saved);
}

#[test]
fn reopened_secret_filtered_notes_stay_identical_even_after_clear() {
    let (_temp, memory, id, path) = fixture();
    let (memory, vault) = active_fixture(memory);
    let reference = mark(&vault, "fixture\nphrase");
    let public = format!("Keep {} here.", reference.label());
    {
        let copy = memory.working(id).unwrap();
        fs::write(copy.path(), format!("{public}\nfixture\nphrase\n")).unwrap();
        copy.flush().unwrap();
    }
    let saved = fs::read_to_string(path.join(NOTES)).unwrap();
    assert!(saved.starts_with(&public) && !saved.contains("fixture") && !saved.contains("phrase"));
    for clear in [false, true] {
        if clear {
            assert!(vault.clear(&reference));
        }
        let next = memory.working(id).unwrap();
        assert_eq!(fs::read_to_string(next.path()).unwrap(), saved);
        for _ in 0..2 {
            next.flush().unwrap();
            assert_eq!(next.notes().unwrap(), saved);
            assert_eq!(fs::read_to_string(path.join(NOTES)).unwrap(), saved);
        }
    }
}

#[test]
fn watcher_compares_raw_edits_and_rechecks_during_publication() {
    let (_temp, memory, id, path) = fixture();
    let (memory, vault) = active_fixture(memory);
    let copy = memory.working(id).unwrap();
    fs::write(copy.path(), "Keep /demo").unwrap();
    let first = copy.observe(None, || true).unwrap();
    mark(&vault, "/demo");
    assert!(copy.observe(Some(first), || false).is_some());
    assert!(!path.join(NOTES).exists());
    let second = copy.observe(Some(first), || {
        fs::write(copy.path(), "New /demo").unwrap();
        true
    });
    assert!(second.is_some());
    assert!(!path.join(NOTES).exists());
    let third = copy.observe(second, || true).unwrap();
    assert!(!path.join(NOTES).exists());
    assert!(copy.observe(Some(third), || true).is_none());
    let saved = fs::read_to_string(path.join(NOTES)).unwrap();
    assert!(saved.starts_with("New "));
    assert!(!saved.contains("/demo"));
    assert_eq!(fs::read_to_string(copy.path()).unwrap(), saved);
}

#[test]
fn unverified_edits_stay_out_of_saved_memory_after_clear_or_disconnect() {
    for disconnect in [false, true] {
        let (_temp, memory, id, path) = fixture();
        let (memory, vault) = active_fixture(memory);
        memory.save(id, "", "Keep").unwrap();
        let copy = memory.working(id).unwrap();
        // A command captured the value after this turn opened its editor.
        let key = mark(&vault, "/fixture-value");
        fs::write(copy.path(), "Keep /fixture-value").unwrap();
        let pending = copy.observe(None, || true).unwrap();
        if disconnect {
            drop(vault);
        } else {
            assert!(vault.clear(&key));
            mark(&vault, "/replacement");
        }
        assert!(copy.observe(Some(pending), || true).is_some());
        assert_eq!(copy.flush().unwrap_err(), PRIVATE_CHANGED);
        copy.settle(|| true);
        assert_eq!(fs::read_to_string(path.join(NOTES)).unwrap(), "Keep");
    }
}

#[test]
fn delayed_inheritance_cannot_publish_after_registration_and_clear() {
    let (_temp, memory, parent, _) = fixture();
    let (memory, vault) = active_fixture(memory);
    memory.save(parent, "", "Keep /fixture-value").unwrap();
    let child = SessionId::new();
    let snapshot = memory.prepare_snapshot(parent, child).unwrap().unwrap();
    let key = mark(&vault, "/fixture-value");
    assert!(vault.clear(&key));
    assert_eq!(snapshot.publish().unwrap_err(), PRIVATE_CHANGED);
    assert!(memory.read(child).unwrap().is_empty());
}

#[test]
fn recall_and_snapshot_scrub_values_registered_after_the_first_read() {
    let (_temp, memory, parent, path) = fixture();
    let (memory, vault) = active_fixture(memory);
    let child = SessionId::new();
    let initial = "Keep this\n/remove-this";
    memory.save(parent, "", initial).unwrap();
    let copy = memory.working(parent).unwrap();
    let snapshot = memory.prepare_snapshot(parent, child).unwrap().unwrap();
    let key = mark(&vault, "/remove-this");
    snapshot.publish().unwrap();
    let visible = copy.notes().unwrap();
    assert!(visible.starts_with("Keep this"));
    assert!(!visible.contains("/remove-this"));
    assert_eq!(fs::read_to_string(copy.path()).unwrap(), visible);
    // A read or permission denial must never authorize changing the parent.
    copy.settle(|| false);
    assert_eq!(fs::read_to_string(path.join(NOTES)).unwrap(), initial);
    copy.resume();
    assert!(vault.clear(&key));
    assert_eq!(copy.notes().unwrap(), visible);
    copy.flush().unwrap();
    assert_eq!(fs::read_to_string(path.join(NOTES)).unwrap(), visible);
    assert_eq!(memory.read(child).unwrap(), visible);
}

#[test]
fn late_filtering_preserves_a_conflicting_edit_and_another_writers_save() {
    let (_temp, memory, id, path) = fixture();
    let (memory, vault) = active_fixture(memory);
    memory.save(id, "", "Original /cut").unwrap();
    let copy = memory.working(id).unwrap();
    mark(&vault, "/cut");
    fs::write(copy.path(), "Local /cut").unwrap();
    memory.save(id, "Original /cut", "Newer").unwrap();
    assert_eq!(copy.flush().unwrap_err(), CONFLICT);
    assert_eq!(copy.notes().unwrap_err(), CONFLICT);
    let local = fs::read_to_string(copy.path()).unwrap();
    assert!(local.starts_with("Local "));
    assert!(!local.contains("/cut"));
    assert_eq!(fs::read_to_string(path.join(NOTES)).unwrap(), "Newer");
}

#[test]
fn session_path_survives_a_turn_but_old_writers_and_grants_do_not() {
    use std::io::Write;

    let (_temp, memory, id, _) = fixture();
    let first = memory.session_working(id).unwrap();
    let path = first.path().to_owned();
    fs::write(&path, "saved").unwrap();
    let mut stale = fs::OpenOptions::new().append(true).open(&path).unwrap();
    let backup = path.with_extension("md.bak");
    fs::write(&backup, "old note").unwrap();
    first.settle(|| true);
    first.park();
    assert!(!backup.exists());
    assert_eq!(fs::read_to_string(&path).unwrap(), "saved");

    fs::write(&path, "late edit").unwrap();
    let reviewer = memory.working(id).unwrap();
    assert_ne!(reviewer.path(), path);
    fs::write(reviewer.path(), "reviewed").unwrap();
    reviewer.settle(|| true);

    let second = memory.session_working(id).unwrap();
    assert_eq!(second.path(), path);
    stale.write_all(b"old descriptor").unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "reviewed");
    first.resume();
    fs::write(&path, "second").unwrap();
    assert!(first.flush().is_err());
    assert!(first.notes().is_err());
    assert_eq!(memory.read(id).unwrap(), "reviewed");
    second.settle(|| true);
    second.park();
    memory.forget_working_files(&[id]);
    assert!(!path.parent().unwrap().exists());
    assert_eq!(memory.read(id).unwrap(), "second");
}

#[test]
fn session_path_never_reuses_or_removes_a_replaced_directory() {
    let (_temp, memory, id, _) = fixture();
    let first = memory.session_working(id).unwrap();
    fs::write(first.path(), "saved").unwrap();
    first.settle(|| true);
    first.park();
    let dir = first.path().parent().unwrap();
    let moved = tempfile::tempdir_in(dir.parent().unwrap()).unwrap();
    fs::rename(dir, moved.path().join("retired")).unwrap();
    fs::create_dir(dir).unwrap();
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(first.path(), "other").unwrap();

    let second = memory.session_working(id).unwrap();
    assert_ne!(second.path(), first.path());
    assert_eq!(fs::read_to_string(second.path()).unwrap(), "saved");
    assert_eq!(fs::read_to_string(first.path()).unwrap(), "other");
    fs::remove_file(first.path()).unwrap();
    fs::remove_dir(dir).unwrap();
}

#[test]
fn session_path_discards_rejected_edits_and_renews_secret_filtering() {
    let (_temp, memory, id, _) = fixture();
    let first = memory.session_working(id).unwrap();
    fs::write(first.path(), "first /later").unwrap();
    first.settle(|| true);
    first.park();

    let (filtered, vault) = active_fixture(memory.clone());
    mark(&vault, "/later");
    let next = filtered.session_working(id).unwrap();
    assert_eq!(next.path(), first.path());
    assert!(!fs::read_to_string(next.path()).unwrap().contains("/later"));
    fs::write(next.path(), "disallowed").unwrap();
    next.settle(|| false);
    next.park();
    assert!(!next.path().exists());
    assert_eq!(memory.read(id).unwrap(), "first /later");
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_idle_memory_watch_never_opens_the_file_to_poll_it() {
    use rustix::fs::inotify::{self, CreateFlags, Reader, WatchFlags};
    use std::mem::MaybeUninit;
    let (_temp, memory, id, _) = fixture();
    let copy = Arc::new(memory.session_working(id).unwrap());
    let watch = copy.watch(|| true);
    let events = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC).unwrap();
    inotify::add_watch(&events, copy.path(), WatchFlags::OPEN).unwrap();
    // More than two periods of the former 400 ms poll.
    tokio::time::sleep(Duration::from_millis(950)).await;
    let mut buffer = [MaybeUninit::uninit(); 512];
    let mut reader = Reader::new(&events, &mut buffer);
    assert!(matches!(reader.next(), Err(rustix::io::Errno::AGAIN)));
    drop(copy);
    tokio::time::timeout(Duration::from_secs(3), watch)
        .await
        .unwrap()
        .unwrap();
}
