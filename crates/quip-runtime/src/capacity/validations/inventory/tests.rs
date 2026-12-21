use super::*;
use crate::capacity::tests::state;
use std::fs;

const PRIMARY: &str = "qwen4-abliterated";
const COMPANION: &str = "qwen4-standard";

fn receipt(model: &str, time: u64) -> Vec<u8> {
    let profile = CapacityProfile {
        host: "fixture host".into(),
        backend: BACKEND.into(),
        backend_revision: "fixture backend".into(),
        model: model.into(),
        weights: "fixture weights".into(),
        instances: 1,
        ple_ssd_offload: false,
    };
    serde_json::to_vec(&CapacityReceipt::new(profile, 262_144, time, "fixture")).unwrap()
}

fn history(version: u32, size: usize) -> String {
    let mut json = format!(r#"{{"schema_version":{version},"entries":[]}}"#);
    // The history limit can exceed the formatter's maximum field width.
    json.extend(std::iter::repeat_n(' ', size - json.len()));
    json
}

fn interrupted(root: &Path, count: usize) -> Undo {
    let guard = ReceiptGuard::acquire(root).unwrap();
    let mut undo = Undo::new();
    let slot = Kind::Receipt;
    guard
        .replace_verified(&slot.name(PRIMARY), &receipt(PRIMARY, 1))
        .unwrap();
    for model in [PRIMARY, COMPANION] {
        undo.add(&guard.directory, model, slot, receipt(model, 2))
            .unwrap();
    }
    // Upgrade one legacy history while replacing a larger current history.
    // Trailing spaces distinguish exact snapshots of the same empty list.
    for (model, before) in [
        (PRIMARY, history(1, OLD_BYTES)),
        (COMPANION, history(2, OLD_BYTES + 1)),
    ] {
        guard
            .replace_verified(&Kind::History.name(model), before.as_bytes())
            .unwrap();
        undo.add(
            &guard.directory,
            model,
            Kind::History,
            history(2, MAX_VALIDATIONS_BYTES).into_bytes(),
        )
        .unwrap();
    }
    guard
        .replace_verified(UNDO, &undo.encode().unwrap())
        .unwrap();
    for file in undo.files.iter().take(count) {
        guard
            .replace_verified(&file.kind.name(&file.model), file.after.as_bytes())
            .unwrap();
    }
    undo
}

#[test]
fn restart_undoes_each_uncommitted_prefix_and_preserves_a_newer_measurement() {
    for count in 0..=4 {
        for replacement in [
            None,
            Some(history(2, OLD_BYTES + 2)),
            Some(history(3, MAX_VALIDATIONS_BYTES + 1)),
        ] {
            let (_root, state) = state();
            let dir = state.join(RECEIPT_DIRECTORY);
            let primary = dir.join(Kind::Receipt.name(PRIMARY));
            let companion = dir.join(Kind::Receipt.name(COMPANION));
            let legacy = dir.join(Kind::History.name(PRIMARY));
            let current = dir.join(Kind::History.name(COMPANION));
            interrupted(&state, count);
            if let Some(newer) = &replacement {
                fs::write(&primary, receipt(PRIMARY, 3)).unwrap();
                fs::write(&current, newer).unwrap();
            }
            let expected_receipt = receipt(PRIMARY, if replacement.is_some() { 3 } else { 1 });
            let expected_history = replacement.unwrap_or_else(|| history(2, OLD_BYTES + 1));
            for _ in 0..2 {
                ReceiptGuard::before_launch(&state).unwrap();
                assert_eq!(fs::read(&primary).unwrap(), expected_receipt);
                assert!(!companion.exists());
                assert!(fs::read_to_string(&legacy).unwrap() == history(1, OLD_BYTES));
                assert!(fs::read_to_string(&current).unwrap() == expected_history);
                assert!(!dir.join(UNDO).exists());
            }
        }
    }
}

#[test]
fn invalid_history_snapshots_block_the_entire_undo_even_with_a_valid_checksum() {
    for invalid in [
        history(1, OLD_BYTES + 1),
        history(3, 64),
        r#"{"schema_version":3,"schema_version":2,"entries":[]}"#.into(),
        r#"{"schema_version":2,"entries":[{}]}"#.into(),
    ] {
        for before in [false, true] {
            let (_root, state) = state();
            let dir = state.join(RECEIPT_DIRECTORY);
            let mut undo = interrupted(&state, 4);
            if before {
                undo.files[2].before = Some(invalid.clone());
            } else {
                undo.files[2].after = invalid.clone();
            }
            undo.checksum = undo.checksum().unwrap();
            let corrupt = serde_json::to_vec(&undo).unwrap();
            fs::write(dir.join(UNDO), &corrupt).unwrap();
            assert!(ReceiptGuard::before_launch(&state).is_err());
            assert!(fs::read(dir.join(UNDO)).unwrap() == corrupt);
            for model in [PRIMARY, COMPANION] {
                assert_eq!(
                    fs::read(dir.join(Kind::Receipt.name(model))).unwrap(),
                    receipt(model, 2)
                );
                assert!(
                    fs::read_to_string(dir.join(Kind::History.name(model))).unwrap()
                        == history(2, MAX_VALIDATIONS_BYTES)
                );
            }
        }
    }
}

#[test]
fn a_corrupt_or_newer_undo_record_never_restores_or_removes_any_file() {
    for issue in 0..4 {
        let (_root, state) = state();
        let dir = state.join(RECEIPT_DIRECTORY);
        let mut undo = interrupted(&state, 2);
        match issue {
            0 => undo.schema += 1,
            1 => undo.files[0].before = None,
            2 => undo.files[0].model = COMPANION.into(),
            _ => undo.files[0].model = "../other".into(),
        }
        // Recompute even a bad identity's checksum. Shape and model
        // validation must reject it independently of the integrity check.
        if issue != 1 {
            undo.checksum = undo.checksum().unwrap();
        }
        let corrupt = serde_json::to_vec(&undo).unwrap();
        fs::write(dir.join(UNDO), &corrupt).unwrap();
        assert!(ReceiptGuard::before_launch(&state).is_err());
        assert!(ReceiptGuard::acquire(&state).is_err());
        assert_eq!(fs::read(dir.join(UNDO)).unwrap(), corrupt);
        for model in [PRIMARY, COMPANION] {
            assert_eq!(
                fs::read(dir.join(Kind::Receipt.name(model))).unwrap(),
                receipt(model, 2)
            );
        }
    }
}

#[test]
fn a_writer_exit_after_each_rename_leaves_recoverable_measurements() {
    use quip_types::fault::{Action, DEFAULT_EXIT_CODE, FaultPlan};
    use std::process::{Command, Stdio};

    const CHILD: &str = "QUIP_TEST_RECEIPT_EXIT";
    const TEST: &str = "capacity::validations::inventory::tests::a_writer_exit_after_each_rename_leaves_recoverable_measurements";
    let names = [Kind::Receipt.name(PRIMARY), Kind::Receipt.name(COMPANION)];
    if let Ok(owner) = std::env::var(CHILD) {
        let root = std::env::current_dir().unwrap();
        assert_eq!(fs::read_to_string("owner").unwrap(), owner);
        let step: u32 = fs::read_to_string("step").unwrap().parse().unwrap();
        let guard = ReceiptGuard::acquire(&root).unwrap();
        let mut undo = Undo::new();
        for model in [PRIMARY, COMPANION] {
            undo.add(&guard.directory, model, Kind::Receipt, receipt(model, 2))
                .unwrap();
        }
        // Quit while holding the inventory lock, before the directory sync.
        let _fault = FaultPlan::new()
            .at(
                "settings.write.after_rename",
                Action::Exit(DEFAULT_EXIT_CODE),
            )
            .on_hit(step)
            .scoped(root.join(RECEIPT_DIRECTORY))
            .install();
        undo.apply(&guard).unwrap();
        panic!("the writer did not exit at the requested rename");
    }
    for step in 1..=3 {
        let (_root, state) = state();
        let dir = state.join(RECEIPT_DIRECTORY);
        let owner = quip_types::CommandId::new().to_string();
        fs::write(state.join("owner"), &owner).unwrap();
        fs::write(state.join("step"), step.to_string()).unwrap();
        ReceiptGuard::acquire(&state)
            .unwrap()
            .replace_verified(&names[0], &receipt(PRIMARY, 1))
            .unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--test-threads=1"])
            .env_clear()
            .env(CHILD, owner)
            .current_dir(&state)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(child.status.code(), Some(DEFAULT_EXIT_CODE), "{child:?}");
        assert!(dir.join(UNDO).exists());
        assert_eq!(
            fs::read(dir.join(&names[0])).unwrap(),
            receipt(PRIMARY, if step == 1 { 1 } else { 2 })
        );
        assert_eq!(dir.join(&names[1]).exists(), step == 3);
        ReceiptGuard::before_launch(&state).unwrap();
        assert_eq!(fs::read(dir.join(&names[0])).unwrap(), receipt(PRIMARY, 1));
        assert!(!dir.join(&names[1]).exists());
        assert!(!dir.join(UNDO).exists());
    }
}
