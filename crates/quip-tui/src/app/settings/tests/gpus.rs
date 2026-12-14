use super::*;
use crate::{
    keymap::{KeyId, Platform},
    settings::{GpuAvailability, GpuCapacity, GpuDraft, GpuInventoryView, GpuRow},
};

fn device(index: usize, availability: GpuAvailability) -> GpuRow {
    GpuRow {
        uuid: format!("id{index}"),
        label: format!("GPU {index}"),
        description: format!("GPU {index} · 24,564 MiB"),
        availability,
    }
}

fn view(measured: bool) -> GpuInventoryView {
    GpuInventoryView {
        rows: vec![
            device(0, GpuAvailability::Eligible),
            device(1, GpuAvailability::Eligible),
            device(2, GpuAvailability::Ineligible("needs compute 8.9".into())),
        ],
        active: Some(vec!["GPU 1".into(), "GPU 0".into()]),
        pending: None,
        error: None,
        hardware_probe: "measured yesterday".into(),
        capacity: Box::new(move |_, model| {
            assert_eq!(model, "qwen4-abliterated");
            GpuCapacity {
                note: if measured {
                    "Measured for this choice."
                } else {
                    "No matching measurement."
                }
                .into(),
                confirmation: (!measured).then(|| "Quip uses 32,768 tokens until measured.".into()),
            }
        }),
    }
}

fn open(choice: GpuDraft, read: Result<GpuInventoryView, String>) -> (Host, Modal) {
    let (mut host, _) = measured_modal();
    host.initial.gpus = Some(choice);
    host.hardware_probe = Some("checking GPUs…".into());
    host.overview.backend.mode = BackendMode::ManagedLlamaCpp;
    *host.session.inventory.lock().unwrap() = Some(Box::pin(async move { read }));
    let paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
    let modal = Modal::open(&host, &paths, None).unwrap();
    (host, modal)
}

async fn refresh(modal: &mut Modal) {
    assert!(modal.polling(false));
    assert_eq!(option(modal, MainRow::Gpus), "GPUs: reading…");
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while !modal.progress_changed() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!modal.polling(false));
}

#[tokio::test]
async fn gpu_inventory_does_not_block_open_and_never_moves_the_focused_row() {
    for modal in [fixture(false).1, measured_modal().1] {
        assert!(!modal.main_rows().contains(&MainRow::Gpus));
    }
    let (_, mut modal) = open(GpuDraft::All, Ok(view(true)));
    assert_eq!(
        modal.main_index(MainRow::Gpus),
        modal.main_index(MainRow::Probe) + 1
    );
    modal.selected = modal.main_index(MainRow::Agents);
    refresh(&mut modal).await;
    assert_eq!(modal.selected, modal.main_index(MainRow::Agents));
    assert!(option(&modal, MainRow::Probe).contains("measured yesterday"));
    assert_eq!(
        option(&modal, MainRow::Gpus),
        "GPUs: 2 of 3 in use (GPU 1, GPU 0)"
    );
    let (_, mut modal) = open(GpuDraft::All, Err("timed out".into()));
    refresh(&mut modal).await;
    assert!(option(&modal, MainRow::Probe).contains("unavailable"));
    assert_eq!(
        option(&modal, MainRow::Gpus),
        "GPUs: unreadable (timed out)"
    );
    select_row(&mut modal, MainRow::Gpus);
    assert!(text(&mut modal).join(" ").contains("Reopen /settings"));
    select(&mut modal, 0);
    assert!(matches!(modal.mode, Mode::Main));
    assert!(modal.draft == modal.original);
}

#[tokio::test]
async fn gpu_toggles_use_the_keymap_refuse_unusable_choices_and_preserve_focus() {
    let (_, mut modal) = open(GpuDraft::All, Ok(view(true)));
    refresh(&mut modal).await;
    select_row(&mut modal, MainRow::Gpus);
    let options = modal.list_page().unwrap().options;
    assert!(options[0].starts_with(CHECKED));
    assert!(options[1].starts_with(CHECKED));
    assert!(options[2].starts_with(UNCHECKED));
    assert!(options[2].contains("needs compute 8.9"));
    let map = Keymap::new(
        Platform::default(),
        vec![
            (TuiSelectConfirm, vec![KeyId::parse("f1").unwrap()]),
            (TuiSelectCancel, vec![KeyId::parse("f2").unwrap()]),
        ],
    );
    modal.key_with(key(KeyCode::Enter), &map);
    assert_eq!(modal.list_page().unwrap().options, options);
    modal.key_with(key(KeyCode::F(1)), &map);
    assert_eq!(modal.selected, 0);
    assert!(
        modal
            .list_page()
            .unwrap()
            .note
            .unwrap()
            .contains("Will save GPU 1 only")
    );
    modal.key(key(KeyCode::Down));
    modal.key(key(KeyCode::Char(' ')));
    assert_eq!(
        modal.error.as_deref(),
        Some("At least one GPU must stay checked.")
    );
    assert_eq!(modal.selected, 1);
    select(&mut modal, 2);
    assert!(modal.error.as_ref().unwrap().contains("needs compute 8.9"));
    select(&mut modal, 0);
    assert!(
        modal
            .list_page()
            .unwrap()
            .note
            .unwrap()
            .contains("all GPUs")
    );
    modal.key(key(KeyCode::Char(' ')));
    modal.key_with(key(KeyCode::F(2)), &map);
    assert!(matches!(modal.mode, Mode::Main));
    assert_eq!(modal.selected, modal.main_index(MainRow::Gpus));
    assert_eq!(modal.draft.gpus, Some(GpuDraft::Listed(vec!["id1".into()])));
    assert!(!modal.pending());
    assert!(option(&modal, MainRow::Gpus).contains("next idle"));
}

#[tokio::test]
async fn unmeasured_gpu_choice_can_be_saved_with_or_without_a_probe_or_cancelled() {
    for choice in 0..=3 {
        let (host, mut modal) = open(GpuDraft::All, Ok(view(false)));
        refresh(&mut modal).await;
        select_row(&mut modal, MainRow::Gpus);
        select(&mut modal, 1);
        if matches!(choice, 0 | 2) {
            select(&mut modal, 3);
        } else {
            modal.key(key(KeyCode::Esc));
        }
        assert!(matches!(modal.mode, Mode::GpuChange));
        assert!(modal.original == modal.draft);
        let page = modal.list_page().unwrap();
        assert_eq!(page.options, change_choices());
        assert!(page.context[0].contains("32,768"));
        if choice == 3 {
            modal.key(key(KeyCode::Esc));
        } else {
            select(&mut modal, choice);
        }
        if choice >= 2 {
            assert!(matches!(modal.mode, Mode::Gpus));
            assert!(modal.list_page().unwrap().options[1].starts_with(CHECKED));
            assert!(modal.draft == host.initial);
            assert!(!modal.pending());
        } else {
            assert!(modal.pending());
            tokio::time::timeout(std::time::Duration::from_secs(1), async {
                while modal.take_outcome().is_none() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            let saved = host.session.saved.lock().unwrap();
            let probed = host.session.probed.lock().unwrap();
            assert_eq!((saved.len(), probed.len()), (choice, 1 - choice));
            let draft = if choice == 0 { &probed[0] } else { &saved[0] };
            assert_eq!(
                draft.as_ref().unwrap().gpus,
                Some(GpuDraft::Listed(vec!["id0".into()]))
            );
        }
    }
}

#[tokio::test]
async fn missing_ids_never_count_as_usable_and_can_be_removed() {
    let mut inventory = view(true);
    inventory.rows.push(device(3, GpuAvailability::Missing));
    let choice = GpuDraft::Listed(vec!["id0".into(), "id3".into()]);
    let (_, mut modal) = open(choice, Ok(inventory));
    refresh(&mut modal).await;
    select_row(&mut modal, MainRow::Gpus);
    select(&mut modal, 0);
    assert_eq!(
        modal.error.as_deref(),
        Some("At least one GPU must stay checked.")
    );
    let rows = modal.list_page().unwrap().options;
    assert!(rows[3].starts_with(CHECKED));
    assert!(rows[3].contains("Space removes it"));
    select(&mut modal, 3);
    select(&mut modal, 4);
    assert_eq!(modal.draft.gpus, Some(GpuDraft::Listed(vec!["id0".into()])));
}

#[tokio::test]
async fn the_saved_choice_and_actual_engine_have_separate_status() {
    let mut inventory = view(true);
    inventory.active = Some(vec!["GPU 0".into()]);
    inventory.pending = Some("Switching to GPU 0 and GPU 1 when the engine is next idle.".into());
    let (_, mut modal) = open(GpuDraft::All, Ok(inventory));
    refresh(&mut modal).await;
    assert_eq!(
        option(&modal, MainRow::Gpus),
        "GPUs: 1 of 3 in use (GPU 0) · applies when the engine is next idle"
    );
    select_row(&mut modal, MainRow::Gpus);
    let page = modal.list_page().unwrap();
    assert!(
        page.context
            .join(" ")
            .contains("Switching to GPU 0 and GPU 1")
    );
    assert!(page.options[1].starts_with(CHECKED));
    let mut inventory = view(true);
    inventory.active = Some(vec![]);
    let (_, mut modal) = open(GpuDraft::All, Ok(inventory));
    refresh(&mut modal).await;
    assert!(option(&modal, MainRow::Gpus).contains("next starts"));
    let mut inventory = view(true);
    inventory.error = Some("GPU 1 failed to start".into());
    let (_, mut modal) = open(GpuDraft::All, Ok(inventory));
    refresh(&mut modal).await;
    assert!(option(&modal, MainRow::Gpus).contains("switch failed"));
}
