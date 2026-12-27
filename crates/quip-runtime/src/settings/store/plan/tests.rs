use super::*;
use crate::capacity::{
    elastic::rows_check::save_fixture,
    host::{MacFacts, PlatformFacts},
    write_receipt,
};
use quip_types::fault::{Action, Errno, FaultPlan};
use std::{fs, path::PathBuf};

fn scope() -> Scope {
    Scope {
        target: Target::Running,
        operation: CommandId::new(),
        owner: CommandId::new(),
        approval: CommandId::new(),
        generation: CommandId::new(),
    }
}

fn fixed() -> Choice {
    Choice::Fixed(Rows::new(4, 131_072).unwrap())
}

struct Fixture {
    _root: tempfile::TempDir,
    store: SettingsStore,
    state: PathBuf,
    managed: ManagedOmlxSettings,
    host: HostFacts,
    base: CapacityReceipt,
    initial: SettingsStamp,
    live: Scope,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let store = SettingsStore::open(root.path().join("config")).unwrap();
        let state = root.path().join("state");
        let managed = ManagedOmlxSettings::new("/fixture/python".into());
        let created = store
            .initialize(Settings {
                execution: ExecutionSettings::ManagedOmlx(managed.clone()),
                ..Settings::default()
            })
            .unwrap();
        let initial = store
            .update_document(
                &created.stamp,
                &format!("# Preserve this comment.\n{}", created.toml),
            )
            .unwrap()
            .stamp;
        let host = HostFacts {
            os: "macos".into(),
            arch: "aarch64".into(),
            platform: PlatformFacts::Mac(MacFacts {
                model: Some("Mac17,6".into()),
                chip: Some("Apple M5 Max".into()),
                memory_bytes: Some(256 << 30),
                os_version: Some("27.2.1".into()),
                wired_limit_mb: Some(229_376),
                translated: false,
            }),
        };
        let mut profile = CapacityTarget::omlx(&managed, &host).unwrap().profile;
        profile.instances = 1;
        let base = CapacityReceipt::new(profile, 729_088, 10, "synthetic check");
        write_receipt(&state, &base).unwrap();
        save_fixture(&state, &base);
        Self {
            _root: root,
            store,
            state,
            managed,
            host,
            base,
            initial,
            live: scope(),
        }
    }

    fn review(&self) -> Review<'_> {
        Review {
            managed: &self.managed,
            host: &self.host,
            base: &self.base,
            other_models: false,
        }
    }

    fn start(&self) -> SettingsResult<SettingsStamp> {
        stage(
            &self.store,
            &self.state,
            scope(),
            &self.initial,
            fixed(),
            &self.review(),
        )
        .map(|plan| plan.desired)
    }

    fn candidate(&self, choice: Choice) -> Candidate {
        let before = self.store.load().unwrap();
        let binding = stage(
            &self.store,
            &self.state,
            self.live,
            &before.stamp,
            choice,
            &self.review(),
        )
        .unwrap();
        let target = CapacityTarget::omlx(&self.managed, &self.host).unwrap();
        let mut lookup = target.lookup(&self.state);
        let (rows, capacity) = match choice {
            Choice::Automatic => (None, target.resolve_lookup(lookup.clone())),
            Choice::Fixed(rows) => {
                let checked = rows.resolve(&self.state, &lookup, false).unwrap();
                lookup = ReceiptLookup::Matched(checked.receipt);
                (
                    Some(checked.rows),
                    crate::capacity::ContextCapacity::resolve(
                        checked.rows.window,
                        target.model_limit,
                        lookup.clone(),
                    ),
                )
            }
        };
        Candidate {
            evidence: Evidence::Launch {
                generation: self.live.generation,
            },
            other_capacity: 0,
            binding,
            stamp: self.store.load().unwrap().stamp,
            rows,
            applied: AppliedCapacity::new(
                &target.profile,
                &lookup,
                &capacity,
                capacity.instances,
                12,
            ),
        }
    }

    fn decide(&self, candidate: &Candidate) -> SettingsResult<()> {
        let (settings, receipts) = lock(&self.store, &self.state)?;
        decide_locked(&settings, &receipts, self.live, &self.review(), candidate)
    }

    fn record(&self) -> PathBuf {
        self.state.join("capacity").join(PENDING)
    }

    fn recover(&self) -> SettingsResult<bool> {
        let reopened = SettingsStore::open(self.store.requested())?;
        recover(&reopened, &self.state, Recovery::Startup)
    }
}

#[test]
fn cancel_restores_fixed_or_automatic_with_a_fresh_revision() {
    for choice in [fixed(), Choice::Automatic] {
        let f = Fixture::new();
        if matches!(choice, Choice::Automatic) {
            let settings = fixed().edit(&f.store.load().unwrap().settings).unwrap();
            f.store.update(&f.initial, settings).unwrap();
        }
        let before = f.store.load().unwrap();
        let id = scope();
        let desired = stage(&f.store, &f.state, id, &before.stamp, choice, &f.review())
            .unwrap()
            .desired;
        let staged = f.store.load().unwrap();
        assert_eq!(staged.stamp, desired);
        assert_eq!(desired.revision, before.stamp.revision + 1);
        assert_eq!(
            staged.settings.capacity.plan.is_some(),
            matches!(choice, Choice::Fixed(_))
        );
        assert!(staged.toml.contains("# Preserve this comment."));
        assert!(recover(&f.store, &f.state, Recovery::Cancel(id)).unwrap());
        let restored = f.store.load().unwrap();
        assert_eq!(restored.stamp.revision, desired.revision + 1);
        assert_eq!(
            restored.toml,
            before.toml.replacen(
                &format!("revision = {}", before.stamp.revision),
                &format!("revision = {}", restored.stamp.revision),
                1,
            )
        );
        assert!(!f.record().exists());
        assert!(!f.recover().unwrap());
    }
}

#[test]
fn a_stale_stamp_or_an_edit_without_a_revision_bump_refuses_staging() {
    let f = Fixture::new();
    let before = f.store.load().unwrap();
    let path = f.store.requested().join("settings.toml");
    fs::write(path, format!("{}# Saved by hand.\n", before.toml)).unwrap();
    let edited = f.store.load().unwrap();
    assert_eq!(edited.stamp.revision, f.initial.revision);
    assert_ne!(edited.stamp.digest, f.initial.digest);
    assert!(matches!(f.start(), Err(SettingsError::Conflict)));
    let saved = f
        .store
        .set(&edited.stamp, "auto_update", Some("false"))
        .unwrap();
    assert!(matches!(f.start(), Err(SettingsError::Conflict)));
    assert_eq!(f.store.load().unwrap().stamp, saved.stamp);
    assert!(!f.record().exists());
}

#[test]
fn an_unrelated_later_save_survives_recovery_even_with_the_same_plan() {
    let f = Fixture::new();
    let desired = f.start().unwrap();
    let pending = fs::read(f.record()).unwrap();
    let saved = f.store.set(&desired, "auto_update", Some("false")).unwrap();
    assert!(saved.settings.capacity.plan.is_some());
    assert!(matches!(f.recover(), Err(SettingsError::Conflict)));
    assert_eq!(f.store.load().unwrap().stamp, saved.stamp);
    assert!(fs::read(f.record()).unwrap() == pending);
}

#[test]
fn a_second_change_or_wrong_cancellation_cannot_replace_the_first_intent() {
    let f = Fixture::new();
    let desired = f.start().unwrap();
    let pending = fs::read(f.record()).unwrap();
    let other = scope();
    assert!(matches!(
        stage(
            &f.store,
            &f.state,
            other,
            &desired,
            Choice::Automatic,
            &f.review()
        ),
        Err(SettingsError::Conflict)
    ));
    assert!(matches!(
        recover(&f.store, &f.state, Recovery::Cancel(other)),
        Err(SettingsError::Conflict)
    ));
    assert!(fs::read(f.record()).unwrap() == pending);
    assert_eq!(f.store.load().unwrap().stamp, desired);
    assert!(f.recover().unwrap());
}

#[test]
fn inventory_exact_rows_and_the_reviewed_base_are_required() {
    let f = Fixture::new();
    let try_stage = |choice, review: &Review<'_>| {
        stage(&f.store, &f.state, scope(), &f.initial, choice, review)
    };
    assert!(try_stage(Choice::Fixed(Rows::new(3, 131_072).unwrap()), &f.review()).is_err());
    assert!(
        try_stage(
            fixed(),
            &Review {
                other_models: true,
                ..f.review()
            }
        )
        .is_err()
    );
    let mut newer = f.base.clone();
    newer.measured_at_ms += 1;
    write_receipt(&f.state, &newer).unwrap();
    save_fixture(&f.state, &newer);
    assert!(matches!(f.start(), Err(SettingsError::Conflict)));
    assert_eq!(f.store.load().unwrap().stamp, f.initial);
    assert!(!f.record().exists());
    // Confirm the replacement itself is valid when expressly reviewed.
    try_stage(
        fixed(),
        &Review {
            base: &newer,
            ..f.review()
        },
    )
    .unwrap();
    assert!(f.recover().unwrap());
}

#[test]
fn both_locks_are_required_and_neither_is_left_held() {
    let f = Fixture::new();
    let blocked = |result: SettingsResult<SettingsStamp>| {
        assert!(
            matches!(result, Err(SettingsError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
    };
    let settings = f.store.lock_activation().unwrap();
    blocked(f.start());
    drop(settings);
    let receipts = ReceiptGuard::acquire(&f.state).unwrap();
    blocked(f.start());
    drop(receipts);
    assert!(!f.record().exists());
    f.start().unwrap();
    assert!(f.recover().unwrap());
}

#[test]
fn staging_cannot_remove_an_execution_pin_or_change_a_different_backend() {
    let f = Fixture::new();
    assert!(fixed().edit(&Settings::default()).is_err());
    let mut pinned = f.managed.clone();
    pinned.context_tokens = Some(131_072);
    let mut edited = f.store.load().unwrap().settings;
    edited.execution = ExecutionSettings::ManagedOmlx(pinned.clone());
    let saved = f.store.update(&f.initial, edited).unwrap();
    let review = Review {
        managed: &pinned,
        ..f.review()
    };
    assert!(stage(&f.store, &f.state, scope(), &saved.stamp, fixed(), &review).is_err());
    assert_eq!(f.store.load().unwrap().stamp, saved.stamp);
    assert!(!f.record().exists());
}

#[test]
fn a_foreign_config_or_corrupt_record_cannot_restore_settings() {
    let f = Fixture::new();
    let desired = f.start().unwrap();
    let other = Fixture::new();
    assert_eq!(other.start().unwrap(), desired);
    assert!(recover(&other.store, &f.state, Recovery::Startup).is_err());
    assert_eq!(other.store.load().unwrap().stamp, desired);
    let mut pending: Pending = serde_json::from_slice(&fs::read(f.record()).unwrap()).unwrap();
    pending.before.push_str("# Unexpected edit.\n");
    fs::write(f.record(), serde_json::to_vec(&pending).unwrap()).unwrap();
    assert!(f.recover().is_err());
    assert_eq!(f.store.load().unwrap().stamp, desired);
    assert!(f.record().exists());
}

#[test]
fn restart_on_either_side_of_each_rename() {
    for (point, filename, has_intent, applied) in [
        ("settings.write.before_rename", PENDING, false, false),
        ("settings.write.after_rename", PENDING, true, false),
        ("settings.write.before_rename", "settings.toml", true, false),
        ("settings.write.after_rename", "settings.toml", true, true),
    ] {
        let f = Fixture::new();
        let scope = if filename == PENDING {
            f.state.join("capacity")
        } else {
            f.store.requested().to_owned()
        };
        let fault = FaultPlan::new()
            .at(&format!("{point}/{filename}"), Action::Error(Errno::Eio))
            .scoped(scope.canonicalize().unwrap())
            .install();
        let result = f.start();
        assert_eq!(fault.hits(point), 1);
        drop(fault);
        assert!(matches!(result, Err(SettingsError::Io(_))));
        assert_eq!(f.record().exists(), has_intent);
        assert_eq!(
            f.store.load().unwrap().settings.capacity.plan.is_some(),
            applied
        );
        assert_eq!(f.recover().unwrap(), has_intent);
        let restored = f.store.load().unwrap();
        assert!(restored.settings.capacity.plan.is_none());
        if applied {
            assert_eq!(restored.stamp.revision, f.initial.revision + 2);
        } else {
            assert_eq!(restored.stamp, f.initial);
        }
        assert!(!f.record().exists());
        assert!(!f.recover().unwrap());
        assert_eq!(f.store.load().unwrap().stamp, restored.stamp);
    }
}

#[test]
fn interrupted_rollback_retries_without_another_revision() {
    for point in [
        "settings.write.before_rename",
        "settings.write.after_rename",
    ] {
        let f = Fixture::new();
        let desired = f.start().unwrap();
        let fault = FaultPlan::new()
            .at(&format!("{point}/settings.toml"), Action::Error(Errno::Eio))
            .scoped(f.store.requested().canonicalize().unwrap())
            .install();
        let result = f.recover();
        assert_eq!(fault.hits(point), 1);
        drop(fault);
        assert!(matches!(result, Err(SettingsError::Io(_))));
        assert!(f.record().exists());
        assert!(f.recover().unwrap());
        let restored = f.store.load().unwrap();
        assert!(restored.settings.capacity.plan.is_none());
        assert_eq!(restored.stamp.revision, desired.revision + 1);
        assert!(!f.record().exists());
    }
}

#[test]
fn recovery_rejects_a_rollback_that_would_exceed_the_document_limit() {
    let f = Fixture::new();
    let config = f.store.requested();
    // Bypass staging to exercise an incompatible record on restart.
    // Removing the plan at 9 fits. Restoring the exact plan at 10 does not.
    let mut old = fixed().edit(&f.store.load().unwrap().settings).unwrap();
    old.revision = 8;
    let mut text = old.to_toml().unwrap();
    text.push_str("\n#");
    text.extend(std::iter::repeat_n(
        'x',
        MAX_SETTINGS_BYTES - text.len() - 1,
    ));
    text.push('\n');
    let before = snapshot_from_document(config, text).unwrap();
    let desired = merge_settings(&before, Choice::Automatic.edit(&old).unwrap()).unwrap();
    let staged = snapshot_from_document(config, desired).unwrap();
    assert_eq!(staged.stamp.revision, 9);
    assert!(staged.toml.len() < MAX_SETTINGS_BYTES);
    // The live operation must detect this before it stops production.
    let path = config.join("settings.toml");
    fs::write(&path, &before.toml).unwrap();
    {
        let lock = f.store.lock_activation().unwrap();
        let automatic = Choice::Automatic.edit(&old).unwrap();
        assert!(matches!(
            lock.prepare_plan(&before.stamp, automatic),
            Err(SettingsError::Invalid("document exceeds the byte limit"))
        ));
        assert!(fs::read(&path).unwrap() == before.toml.as_bytes());
    }
    let bytes = {
        let (settings, receipts) = lock(&f.store, &f.state).unwrap();
        let directory = receipts.plan_directory();
        let mut record = Pending {
            schema: 2,
            binding: Binding {
                scope: scope(),
                location_digest: location_digest(&settings, directory),
                expected: before.stamp,
                desired: staged.stamp,
                choice: Choice::Automatic,
                base_digest: f.base.digest(),
                effective_digest: f.base.digest(),
            },
            before: before.toml,
            phase: Phase::Staged,
            checksum: String::new(),
        };
        let bytes = record.encode(Phase::Staged).unwrap();
        directory.write(PENDING, &bytes, || Ok(())).unwrap();
        fs::write(config.join("settings.toml"), &staged.toml).unwrap();
        bytes
    };
    assert!(matches!(
        f.recover(),
        Err(SettingsError::Invalid("document exceeds the byte limit"))
    ));
    assert!(fs::read(f.record()).unwrap() == bytes);
    assert!(fs::read(config.join("settings.toml")).unwrap() == staged.toml.as_bytes());
}

#[test]
fn a_fixed_edit_preserves_explicit_resident_memory_and_refuses_same_dimensions() {
    use crate::capacity::elastic::Memory;
    let f = Fixture::new();
    let mut edited = f.store.load().unwrap().settings;
    let mut plan = CapacityPlanSettings::rows(2, 65_536);
    plan.copies[0].memory = Some(Memory::Resident);
    edited.capacity.plan = Some(plan);
    let before = f.store.update(&f.initial, edited).unwrap();
    let resize = |choice, stamp: &SettingsStamp| {
        stage(&f.store, &f.state, scope(), stamp, choice, &f.review())
    };
    let desired = resize(fixed(), &before.stamp).unwrap().desired;
    let staged = f.store.load().unwrap();
    let mut expected = CapacityPlanSettings::rows(4, 131_072);
    expected.copies[0].memory = Some(Memory::Resident);
    assert_eq!(staged.settings.capacity.plan, Some(expected));
    assert_eq!(staged.stamp, desired);
    assert!(f.recover().unwrap());
    let restored = f.store.load().unwrap();
    assert_eq!(
        restored.settings.capacity.plan,
        before.settings.capacity.plan
    );
    let same = Choice::Fixed(Rows::new(2, 65_536).unwrap());
    assert!(matches!(
        resize(same, &restored.stamp),
        Err(SettingsError::Invalid("the saved plan is unchanged"))
    ));
    assert_eq!(f.store.load().unwrap().stamp, restored.stamp);
    assert!(!f.record().exists());
}

#[test]
fn recovery_refuses_a_replaced_capacity_directory_even_with_identical_intent() {
    let f = Fixture::new();
    let desired = f.start().unwrap();
    let bytes = fs::read(f.record()).unwrap();
    let (settings, receipts) = lock(&f.store, &f.state).unwrap();
    let capacity = f.state.join("capacity");
    let old = f.state.join("previous");
    fs::rename(&capacity, &old).unwrap();
    Directory::create(&capacity)
        .unwrap()
        .write(PENDING, &bytes, || Ok(()))
        .unwrap();
    assert!(matches!(
        recover_locked(&settings, &receipts, Recovery::Startup),
        Err(SettingsError::Conflict)
    ));
    assert_eq!(f.store.load().unwrap().stamp, desired);
    assert!(fs::read(f.record()).unwrap() == bytes);
    assert!(fs::read(old.join(PENDING)).unwrap() == bytes);
}

#[test]
fn publication_keeps_the_exact_saved_plan_and_cannot_be_cancelled() {
    for choice in [fixed(), Choice::Automatic] {
        let f = Fixture::new();
        if matches!(choice, Choice::Automatic) {
            let old = fixed().edit(&f.store.load().unwrap().settings).unwrap();
            f.store.update(&f.initial, old).unwrap();
        }
        let candidate = f.candidate(choice);
        f.decide(&candidate).unwrap();
        let decision = fs::read(f.record()).unwrap();
        assert!(f.decide(&candidate).is_err());
        assert!(
            recover(
                &f.store,
                &f.state,
                Recovery::Cancel(candidate.binding.scope)
            )
            .is_err()
        );
        assert!(fs::read(f.record()).unwrap() == decision);
        // Receipt and applied-capacity files are not the decision.
        let mut newer = f.base.clone();
        newer.measured_at_ms += 1;
        write_receipt(&f.state, &newer).unwrap();
        assert!(f.recover().unwrap());
        assert!(!f.recover().unwrap());
        assert_eq!(f.store.load().unwrap().stamp, candidate.stamp);
        assert_eq!(
            crate::capacity::current_receipt(&f.state, &newer.profile),
            Some(newer)
        );
    }
}

#[test]
fn restart_resolves_an_ambiguous_decision_write_from_the_surviving_record() {
    for (point, keep) in [
        ("settings.write.before_rename", false),
        ("settings.write.after_rename", true),
    ] {
        let f = Fixture::new();
        let candidate = f.candidate(fixed());
        let fault = FaultPlan::new()
            .at(&format!("{point}/{PENDING}"), Action::Error(Errno::Eio))
            .scoped(f.state.join("capacity").canonicalize().unwrap())
            .install();
        let result = f.decide(&candidate);
        assert_eq!(fault.hits(point), 1);
        drop(fault);
        assert!(matches!(result, Err(SettingsError::Io(_))));
        assert!(f.recover().unwrap());
        let saved = f.store.load().unwrap();
        if keep {
            assert_eq!(saved.stamp, candidate.stamp);
        } else {
            assert!(saved.settings.capacity.plan.is_none());
            assert_eq!(saved.stamp.revision, candidate.stamp.revision + 1);
        }
        assert!(!f.recover().unwrap());
        assert_eq!(f.store.load().unwrap().stamp, saved.stamp);
    }
}

#[test]
fn another_owner_generation_or_fallback_cannot_decide() {
    let f = Fixture::new();
    let candidate = f.candidate(fixed());
    let intent = fs::read(f.record()).unwrap();
    {
        let (settings, receipts) = lock(&f.store, &f.state).unwrap();
        let revoked = Scope {
            approval: CommandId::new(),
            ..f.live
        };
        assert!(matches!(
            decide_locked(&settings, &receipts, revoked, &f.review(), &candidate),
            Err(SettingsError::Conflict)
        ));
    }
    for change in 0..13 {
        let mut other = candidate.clone();
        match change {
            0 => other.binding.scope.operation = CommandId::new(),
            1 => other.binding.scope.owner = CommandId::new(),
            2 => other.binding.scope.approval = CommandId::new(),
            3 => other.binding.scope.generation = CommandId::new(),
            4 => other.stamp = f.initial.clone(),
            5 => other.rows = None,
            6 => other.applied.receipt_digest = None,
            7 => other.applied.receipt_digest = Some(f.base.digest()),
            8 => other.applied.instances += 1,
            9 => other.applied.context_tokens -= 1,
            10 => other.applied.model.push('x'),
            11 => other.applied.automatic = true,
            _ => other.applied.backend.push('x'),
        }
        assert!(matches!(f.decide(&other), Err(SettingsError::Conflict)));
    }
    let rows = fs::read_dir(f.state.join("capacity"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("rows-")
        })
        .unwrap();
    fs::remove_file(rows).unwrap();
    assert!(f.decide(&candidate).is_err());
    let mut newer = f.base.clone();
    newer.measured_at_ms += 1;
    write_receipt(&f.state, &newer).unwrap();
    save_fixture(&f.state, &newer);
    assert!(f.decide(&candidate).is_err());
    assert!(fs::read(f.record()).unwrap() == intent);
    assert!(f.recover().unwrap());
    assert!(f.store.load().unwrap().settings.capacity.plan.is_none());
}

#[test]
fn later_manual_edits_survive_decision_and_recovery() {
    for committed in [false, true] {
        let f = Fixture::new();
        let candidate = f.candidate(fixed());
        if committed {
            f.decide(&candidate).unwrap();
        }
        let bytes = fs::read(f.record()).unwrap();
        let path = f.store.requested().join("settings.toml");
        let edited = format!("{}# Later edit.\n", f.store.load().unwrap().toml);
        fs::write(&path, &edited).unwrap();
        if !committed {
            assert!(matches!(f.decide(&candidate), Err(SettingsError::Conflict)));
        }
        assert!(matches!(f.recover(), Err(SettingsError::Conflict)));
        assert!(fs::read(f.record()).unwrap() == bytes);
        assert!(fs::read_to_string(path).unwrap() == edited);
    }
}

#[test]
fn a_corrupt_decision_is_never_interpreted_as_an_abort() {
    let f = Fixture::new();
    let candidate = f.candidate(fixed());
    f.decide(&candidate).unwrap();
    let mut pending: Pending = serde_json::from_slice(&fs::read(f.record()).unwrap()).unwrap();
    pending.phase = Phase::Staged;
    let corrupt = serde_json::to_vec(&pending).unwrap();
    fs::write(f.record(), &corrupt).unwrap();
    assert!(f.recover().is_err());
    assert!(fs::read(f.record()).unwrap() == corrupt);
    assert_eq!(f.store.load().unwrap().stamp, candidate.stamp);
}

#[test]
fn a_stopped_plan_needs_an_inhibited_preview_of_its_own_generation() {
    let mut f = Fixture::new();
    f.live.target = Target::Stopped;
    let mut candidate = f.candidate(fixed());
    let staged = fs::read(f.record()).unwrap();
    let generation = f.live.generation;
    for evidence in [
        Evidence::Launch { generation },
        Evidence::Preview {
            generation,
            inhibited: false,
        },
        Evidence::Preview {
            generation: CommandId::new(),
            inhibited: true,
        },
    ] {
        candidate.evidence = evidence;
        assert!(matches!(f.decide(&candidate), Err(SettingsError::Conflict)));
        assert!(fs::read(f.record()).unwrap() == staged);
    }
    candidate.evidence = Evidence::Preview {
        generation,
        inhibited: true,
    };
    candidate.other_capacity = 1;
    assert!(matches!(f.decide(&candidate), Err(SettingsError::Conflict)));
    candidate.other_capacity = 0;
    f.decide(&candidate).unwrap();
    assert!(f.recover().unwrap());
    assert_eq!(f.store.load().unwrap().stamp, candidate.stamp);
}

#[test]
fn a_preview_or_an_unmeasured_extra_model_cannot_prove_a_launch() {
    let f = Fixture::new();
    let candidate = f.candidate(fixed());
    let mut other = candidate.clone();
    let staged = fs::read(f.record()).unwrap();
    other.other_capacity = 1;
    assert!(matches!(f.decide(&other), Err(SettingsError::Conflict)));
    other.other_capacity = 0;
    for evidence in [
        Evidence::Preview {
            generation: f.live.generation,
            inhibited: true,
        },
        Evidence::Launch {
            generation: CommandId::new(),
        },
    ] {
        other.evidence = evidence;
        assert!(matches!(f.decide(&other), Err(SettingsError::Conflict)));
        assert!(fs::read(f.record()).unwrap() == staged);
    }
    assert!(f.recover().unwrap());
    assert!(f.store.load().unwrap().settings.capacity.plan.is_none());
}

#[test]
fn mac_plans_offer_only_the_live_base_and_its_verified_rows() {
    use crate::capacity::mac_plans::available;
    let f = Fixture::new();
    let initial = f.store.load().unwrap();
    let (plans, receipt) = available(&initial, &f.state, &f.host, false).unwrap();
    assert_eq!(receipt, f.base);
    assert_eq!(plans.model, f.managed.model);
    assert_eq!(plans.stamp, f.initial);
    assert_eq!(plans.saved, None);
    assert_eq!(plans.fixed, Some((4, 131_072)));
    assert_eq!(plans.automatic, 729_088);
    assert!(available(&initial, &f.state, &f.host, true).is_err());
    let saved = f
        .store
        .update(&initial.stamp, fixed().edit(&initial.settings).unwrap())
        .unwrap();
    let mut newer = f.base.clone();
    newer.measured_at_ms += 1;
    write_receipt(&f.state, &newer).unwrap();
    let (plans, receipt) = available(&saved, &f.state, &f.host, false).unwrap();
    assert_eq!(receipt, newer);
    assert_eq!(plans.fixed, None);
    assert_eq!(plans.saved, Some((4, 131_072)));
    let mut foreign = f.host.clone();
    foreign.arch = "x86_64".into();
    assert!(available(&saved, &f.state, &foreign, false).is_err());
    assert!(available(&saved, &f.state.join("empty"), &f.host, false).is_err());
    assert_eq!(f.store.load().unwrap().stamp, saved.stamp);
}
