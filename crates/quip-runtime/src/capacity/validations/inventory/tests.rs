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
    guard
        .replace_verified(UNDO, &undo.encode().unwrap())
        .unwrap();
    for file in undo.files.iter().take(count) {
        guard
            .replace_verified(&slot.name(&file.model), file.after.as_bytes())
            .unwrap();
    }
    undo
}

#[test]
fn restart_undoes_each_uncommitted_prefix_and_preserves_a_newer_measurement() {
    for count in 0..=2 {
        for replace in [false, true] {
            let (_root, state) = state();
            let dir = state.join(RECEIPT_DIRECTORY);
            let primary = dir.join(Kind::Receipt.name(PRIMARY));
            let companion = dir.join(Kind::Receipt.name(COMPANION));
            interrupted(&state, count);
            if replace {
                fs::write(&primary, receipt(PRIMARY, 3)).unwrap();
            }
            for _ in 0..2 {
                ReceiptGuard::before_launch(&state).unwrap();
                assert_eq!(
                    fs::read(&primary).unwrap(),
                    receipt(PRIMARY, if replace { 3 } else { 1 })
                );
                assert!(!companion.exists());
                assert!(!dir.join(UNDO).exists());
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
