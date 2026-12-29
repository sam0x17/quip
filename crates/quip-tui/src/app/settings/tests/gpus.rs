use super::*;
use crate::{
    keymap::{KeyId, Platform},
    settings::{GpuAvailability, GpuCapacity, GpuDraft, GpuInventoryView, GpuRow},
};

fn device(index: usize, availability: GpuAvailability) -> GpuRow {
    GpuRow {
        uuid: format!("id{index}"),
        label: format!("GPU {index}"),
        description: "NVIDIA GeForce RTX 4090".into(),
        memory_total_mib: Some(24_564),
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
            }
        }),
    }
}

fn open(choice: GpuDraft, read: Result<GpuInventoryView, String>) -> (Host, Modal) {
    let (mut host, _) = measured_modal();
    host.initial.gpus = Some(choice);
    host.initial
        .managed_omlx
        .as_mut()
        .unwrap()
        .os_reserve_percent = 0;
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
async fn reserve_caps_the_preview_but_keeps_saved_slider_values() {
    let choice = GpuDraft::Budgets([("id0".into(), 60), ("id1".into(), 100)].into());
    let (host, mut modal) = open(choice.clone(), Ok(view(true)));
    refresh(&mut modal).await;
    *host.session.inventory.lock().unwrap() = Some(Box::pin(async { Ok(view(false)) }));
    select_row(&mut modal, MainRow::OsReserve);
    modal.paste("20");
    modal.key(key(KeyCode::Enter));
    refresh(&mut modal).await;
    select_row(&mut modal, MainRow::Gpus);
    let options = modal.list_page().unwrap().options;
    assert!(
        modal
            .list_page()
            .unwrap()
            .note
            .unwrap()
            .contains("No matching measurement")
    );
    assert!(options[0].contains("60%  14.4 of 24.0 GiB"));
    assert!(options[1].contains("100%  capped at 80% · 19.2 of 24.0 GiB"));
    assert_eq!(modal.draft.gpus, Some(choice));
}

#[tokio::test]
async fn unmeasured_limits_are_staged_without_a_probe_and_can_be_discarded() {
    for save in [true, false] {
        let (host, mut modal) = open(GpuDraft::All, Ok(view(false)));
        refresh(&mut modal).await;
        select_row(&mut modal, MainRow::Gpus);
        modal.key(key(KeyCode::Left));
        modal.key(key(KeyCode::Char('-')));
        let page = modal.list_page().unwrap();
        assert!(page.options[0].contains("94%"));
        assert!(page.options[0].contains("22.5 of 24.0 GiB"));
        assert!(page.options[1].contains("100%"));
        assert!(page.note.unwrap().contains("No matching measurement"));
        assert!(modal.original == modal.draft);
        if save {
            select(&mut modal, 3);
        } else {
            modal.key(key(KeyCode::Esc));
        }
        assert!(matches!(modal.mode, Mode::Main));
        let expected = Some(GpuDraft::Budgets(
            [("id0".into(), 94), ("id1".into(), 100)].into(),
        ));
        assert_eq!(modal.draft.gpus, expected);
        assert!(option(&modal, MainRow::Gpus).contains("next idle"));
        assert!(!modal.pending());
        assert!(host.session.saved.lock().unwrap().is_empty());
        if save {
            select_row(&mut modal, MainRow::Save);
            tokio::time::timeout(std::time::Duration::from_secs(1), async {
                while modal.take_outcome().is_none() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            let saved = host.session.saved.lock().unwrap();
            assert_eq!(saved.len(), 1);
            assert_eq!(saved[0].as_ref().unwrap().gpus, expected);
        } else {
            assert_eq!(modal.key(key(KeyCode::Esc)), Effect::Close);
            assert!(host.session.saved.lock().unwrap().is_empty());
            assert!(modal.original == host.initial);
        }
        assert!(host.session.probed.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn editing_a_slider_preserves_a_temporarily_unavailable_cards_limit() {
    for value in [90, 100] {
        let mut inventory = view(false);
        inventory.rows.remove(1);
        let choice = GpuDraft::Budgets([("id0".into(), 95), ("id2".into(), 60)].into());
        let (_, mut modal) = open(choice, Ok(inventory));
        refresh(&mut modal).await;
        select_row(&mut modal, MainRow::Gpus);
        modal.key(key(if value == 90 {
            KeyCode::Left
        } else {
            KeyCode::Right
        }));
        select(&mut modal, 2);
        assert_eq!(
            modal.draft.gpus,
            Some(GpuDraft::Budgets(
                [("id0".into(), value), ("id2".into(), 60)].into()
            ))
        );
    }
}

#[tokio::test]
async fn a_saved_ineligible_card_can_be_removed_without_losing_other_limits() {
    for (choice, percent, expected) in [
        (
            GpuDraft::Budgets([("id0".into(), 95), ("id2".into(), 60)].into()),
            "60%",
            GpuDraft::Budgets([("id0".into(), 90)].into()),
        ),
        (
            GpuDraft::Listed(vec!["id0".into(), "id2".into()]),
            "100%",
            GpuDraft::Listed(vec!["id0".into()]),
        ),
    ] {
        let mut inventory = view(false);
        inventory.rows.remove(1);
        let (_, mut modal) = open(choice, Ok(inventory));
        refresh(&mut modal).await;
        select_row(&mut modal, MainRow::Gpus);
        select(&mut modal, 0);
        assert_eq!(
            modal.error.as_deref(),
            Some("At least one GPU must stay checked.")
        );
        if matches!(expected, GpuDraft::Budgets(_)) {
            modal.key(key(KeyCode::Left));
        }
        modal.key(key(KeyCode::Down));
        let before = modal.list_page().unwrap().options;
        assert!(before[1].starts_with(CHECKED));
        modal.key(key(KeyCode::Char(' ')));
        let after = modal.list_page().unwrap().options;
        assert!(after[1].starts_with(UNCHECKED));
        assert!(before[1].contains(percent));
        assert!(before[1].contains("Space removes it"));
        assert!(after[1].contains("needs compute 8.9"));
        assert!(!after[1].contains("Space removes it"));
        select(&mut modal, 1);
        assert!(modal.error.as_ref().unwrap().contains("needs compute 8.9"));
        select(&mut modal, 2);
        assert_eq!(modal.draft.gpus, Some(expected));
    }
}

#[tokio::test]
async fn replacing_the_only_saved_gpu_keeps_the_selection_explicit() {
    let mut inventory = view(false);
    inventory.rows.remove(1);
    let (_, mut modal) = open(GpuDraft::Listed(vec!["id2".into()]), Ok(inventory));
    refresh(&mut modal).await;
    select_row(&mut modal, MainRow::Gpus);
    select(&mut modal, 1);
    assert_eq!(
        modal.error.as_deref(),
        Some("At least one GPU must stay checked.")
    );
    select(&mut modal, 0);
    assert!(modal.list_page().unwrap().options[1].starts_with(CHECKED));
    select(&mut modal, 1);
    select(&mut modal, 2);
    assert_eq!(modal.draft.gpus, Some(GpuDraft::Listed(vec!["id0".into()])));
}

#[tokio::test]
async fn keyboard_limits_preserve_other_cards_and_never_disable_the_last_one() {
    let mut inventory = view(false);
    inventory.rows.push(device(3, GpuAvailability::Missing));
    inventory.rows[1].memory_total_mib = None;
    let limits = [("id0".into(), 5), ("id3".into(), 50)].into();
    let (_, mut modal) = open(GpuDraft::Budgets(limits), Ok(inventory));
    refresh(&mut modal).await;
    select_row(&mut modal, MainRow::Gpus);
    modal.key(key(KeyCode::Left));
    assert_eq!(
        modal.error.as_deref(),
        Some("At least one GPU must stay checked.")
    );
    assert!(modal.list_page().unwrap().options[0].contains("  5%"));
    modal.key(key(KeyCode::Down));
    for _ in 0..20 {
        modal.key(key(KeyCode::Right));
    }
    modal.key(KeyEvent::new(KeyCode::Char('+'), KeyModifiers::SHIFT));
    modal.key(key(KeyCode::Up));
    modal.key(key(KeyCode::Left));
    let options = modal.list_page().unwrap().options;
    assert!(options[0].starts_with(UNCHECKED));
    assert!(options[1].contains("100%  VRAM unknown"));
    assert!(options[3].contains("50%"));
    modal.key(key(KeyCode::Esc));
    assert_eq!(
        modal.draft.gpus,
        Some(GpuDraft::Budgets(
            [("id1".into(), 100), ("id3".into(), 50)].into()
        ))
    );
}

#[tokio::test]
async fn slider_hit_targets_follow_rendered_rows_and_drag_stays_on_the_clicked_card() {
    let (_, mut modal) = open(GpuDraft::All, Ok(view(false)));
    refresh(&mut modal).await;
    select_row(&mut modal, MainRow::Gpus);
    modal.body_origin = 4;
    let (rows, _) = modal.rows(90, 40, Style::default(), Style::default());
    let (y, line) = rows
        .iter()
        .enumerate()
        .find(|(_, row)| row.to_string().contains("GPU 1  ━"))
        .unwrap();
    let text = line.to_string();
    let (prefix, _) = text.split_once('━').unwrap();
    let x = prefix.width() as u16;
    let y = y as u16 + 4;
    assert!(!modal.clickable_at(x + 10, 3));
    assert!(modal.clickable_at(x + 10, y));
    assert!(!modal.drag_gpu(0));
    modal.click_at(x + 10, y);
    assert_eq!(modal.selected, 1);
    assert!(modal.list_page().unwrap().options[1].contains("50%  12.0 of 24.0 GiB"));
    assert!(modal.drag_gpu(0));
    assert!(modal.list_page().unwrap().options[1].starts_with(UNCHECKED));
    assert!(modal.drag_gpu(x + 22));
    assert!(modal.list_page().unwrap().options[1].contains("100%"));
    modal.release_gpu();
    assert!(!modal.drag_gpu(0));
    modal.key(key(KeyCode::Esc));
    assert_eq!(modal.draft.gpus, Some(GpuDraft::All));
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

#[tokio::test]
async fn model_allocation_tab_preserves_the_chat_draft_and_saves_only_gpu_limits() {
    use crate::app::tests::{attached, chat_model_update, choose_model, drawn_screen, model_state};
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use tokio::sync::mpsc;

    for (remote, save) in [(false, false), (false, true), (true, false), (true, true)] {
        let (mut host, _) = measured_modal();
        host.overview.backend.mode = BackendMode::ManagedLlamaCpp;
        host.initial.gpus = Some(GpuDraft::All);
        let session = host.session.clone();
        let mut inventory = view(false);
        inventory.capacity = Box::new(|draft, _| GpuCapacity {
            note: match draft {
                GpuDraft::All => "Estimated fit: 2 × 256K + 1 × 128K.",
                _ => "Estimated fit: 1 × 256K + 1 × 128K.",
            }
            .into(),
        });
        *session.inventory.lock().unwrap() = Some(Box::pin(async move { Ok(inventory) }));
        let mut app = attached();
        let mut paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
        paths.remote = remote;
        app.paths = Some(paths.clone());
        if remote {
            app.probe.status = Some(quip_types::CapacityStatus {
                backend: quip_types::EngineBackend::LlamaCpp,
                probe_model: None,
                current: None,
                run: None,
                work: None,
                other_health: Default::default(),
                health: None,
                auto_probe: Default::default(),
            });
            app.remote_gpus = Some(Arc::new(move || {
                let snapshot = host.open(&paths);
                Box::pin(async move { snapshot })
            }));
        } else {
            app.apply_startup_settings(host.open(&paths));
            app.settings_source = Some(Arc::new(host));
        }
        let mut state = model_state(&app);
        state
            .models
            .push(crate::app::tests::codex_row("gpt-5.5", "GPT 5.5", false));
        state.preferences.scoped_models = state.models.iter().map(|m| m.id.clone()).collect();
        chat_model_update(&mut app, &state, None);
        let (actions, mut messages) = mpsc::channel(16);
        app.command("/model", &actions);
        let screen = drawn_screen(&mut app, 48, 20);
        assert!(
            screen.contains("enter next") && screen.contains("GPU Allocation"),
            "{screen}"
        );
        choose_model(&mut app, &actions, "qwen-abliterated");
        app.key(key(KeyCode::Up), &actions);
        let screen = drawn_screen(&mut app, 48, 20);
        assert!(
            screen.contains("  Model  qwen-abliterated") && screen.contains("→ ●low"),
            "{screen}"
        );
        assert!(!screen.contains("gpt-5.5"), "{screen}");
        app.key(key(KeyCode::Esc), &actions);
        app.paste_model_search("standard");
        let draw = |app: &mut crate::app::App| drawn_screen(app, 105, 38);
        let click = |app: &mut crate::app::App, text: &str, offset: u16| {
            let frame = draw(app);
            let (x, y) = frame
                .lines()
                .enumerate()
                .find_map(|(y, row)| {
                    let (prefix, _) = row.split_once(text)?;
                    Some((prefix.width() as u16, y as u16))
                })
                .unwrap_or_else(|| panic!("Missing {text} in {frame}"));
            assert_eq!(app.allocation_tab_at(x + offset, y), offset == 0);
            assert!(app.mouse(
                MouseEvent {
                    kind: MouseEventKind::Down(MouseButton::Left),
                    column: x + offset,
                    row: y,
                    modifiers: KeyModifiers::NONE,
                },
                &actions
            ));
        };
        assert!(draw(&mut app).contains("[Select Model]"));
        click(&mut app, "GPU Allocation", 0);
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while app.loading_remote_gpus() || app.settings.as_ref().unwrap().gpu_panel().reading()
            {
                tokio::task::yield_now().await;
                app.poll_settings(&actions);
            }
        })
        .await
        .unwrap();
        let screen = draw(&mut app);
        assert!(screen.contains("[GPU Allocation]"), "{screen}");
        assert!(
            screen.contains("Capacity preview for qwen4-abliterated"),
            "{screen}"
        );
        assert!(screen.contains("2 × 256K + 1 × 128K"), "{screen}");
        let mut expected = app.settings.as_ref().unwrap().original.clone();
        click(&mut app, "GPU 1  ━", "GPU 1  ".len() as u16 + 10);
        app.key(key(KeyCode::Left), &actions);
        assert!(draw(&mut app).contains("45%"));
        click(&mut app, "Select Model", 0);
        assert!(draw(&mut app).contains("> standard"));
        assert!(session.saved.lock().unwrap().is_empty());

        // The host's draft and the selected model's effort survive both
        // directions of the tab switch. Neither operation applies them.
        let controls = choose_model(&mut app, &actions, "qwen-standard");
        assert!(controls.contains("→ ●high"), "{controls}");
        app.key(key(KeyCode::Down), &actions);
        assert!(draw(&mut app).contains("→ ●xhigh"));
        app.key(key(KeyCode::Tab), &actions);
        let allocation = draw(&mut app);
        assert!(
            allocation.contains("[GPU Allocation]") && allocation.contains("45%"),
            "{allocation}"
        );
        app.key(key(KeyCode::Tab), &actions);
        let controls = draw(&mut app);
        assert!(
            controls.contains("  Model  qwen-standard") && controls.contains("→ ●xhigh"),
            "{controls}"
        );
        assert!(!controls.contains("> standard"), "{controls}");
        assert!(session.saved.lock().unwrap().is_empty());
        app.key(key(KeyCode::Esc), &actions);
        assert!(draw(&mut app).contains("> standard"));
        app.key(key(KeyCode::Tab), &actions);
        let screen = draw(&mut app);
        assert!(screen.contains("45%"), "{screen}");
        assert!(screen.contains("1 × 256K + 1 × 128K"), "{screen}");
        if save {
            app.key(
                KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL),
                &actions,
            );
            tokio::time::timeout(std::time::Duration::from_secs(1), async {
                while app.settings.is_some() {
                    tokio::task::yield_now().await;
                    app.poll_settings(&actions);
                }
            })
            .await
            .unwrap();
            expected.gpus = Some(GpuDraft::Budgets(
                [("id0".into(), 100), ("id1".into(), 45)].into(),
            ));
            assert!(*session.saved.lock().unwrap() == [Some(expected)]);
        } else {
            app.key(key(KeyCode::Esc), &actions);
            assert!(session.saved.lock().unwrap().is_empty());
        }
        assert!(draw(&mut app).contains("> standard"));
        assert!(session.probed.lock().unwrap().is_empty());
        while let Ok(message) = messages.try_recv() {
            assert!(!matches!(message, crate::network::Action::SetChatModels(_)));
        }
    }
}

#[tokio::test]
async fn model_round_trip_keeps_qwen_effort_when_a_gpu_edit_is_cancelled() {
    use crate::app::{
        models::tests::installed_state,
        tests::{attached, chat_model_update, codex_row, drawn_screen, running, sent_change},
    };
    use crate::network::{Action, ModelJobs};
    use quip_types::{ChatModelChange, ReasoningLevel};
    use tokio::sync::mpsc;

    for (width, height) in [(80, 24), (100, 32), (120, 40)] {
        let (mut host, _) = measured_modal();
        host.overview.backend.mode = BackendMode::ManagedLlamaCpp;
        host.initial.gpus = Some(GpuDraft::All);
        let session = host.session.clone();
        *session.inventory.lock().unwrap() = Some(Box::pin(async { Ok(view(true)) }));
        let mut app = attached();
        let paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
        app.apply_startup_settings(host.open(&paths));
        app.paths = Some(paths);
        app.settings_source = Some(Arc::new(host));
        app.run = Some(running(&app));
        let mut state = installed_state(&app);
        state.models.truncate(1);
        state.models[0].provider = "llama.cpp".into();
        state.models.push(codex_row("gpt-5.5", "GPT 5.5", false));
        chat_model_update(&mut app, &state, None);

        let (tx, mut rx) = mpsc::channel(4);
        let draw = |app: &mut crate::app::App| drawn_screen(app, width, height);
        let assert_effort = |screen: &str| {
            for expected in [
                "  Model  Qwen4 35B A3B Uncensored (8-bit)",
                "→ ●xhigh",
                "●256K",
                if width == 80 {
                    "Active: (llama.cpp) qwen4-abliterated • high • 256K"
                } else {
                    "Active: (llama.cpp) Qwen4 35B A3B Uncensored (8-bit) • high • 256K"
                },
            ] {
                assert!(
                    screen.contains(expected),
                    "missing {expected} at {width}x{height}\n{screen}"
                );
            }
            assert!(!screen.contains("gpt-5.5"), "{screen}");
        };
        let press = |app: &mut crate::app::App, code| {
            assert!(!app.key(key(code), &tx));
        };
        app.editor.set_text("/model").unwrap();
        press(&mut app, KeyCode::Enter);
        let list = draw(&mut app);
        assert!(
            list.contains("→ ✓ Qwen4 35B A3B Uncensored (8-bit)") && list.contains("gpt-5.5"),
            "{list}"
        );
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Down);
        assert_effort(&draw(&mut app));

        press(&mut app, KeyCode::Tab);
        assert!(draw(&mut app).contains("[GPU Allocation]"));
        refresh(app.settings.as_mut().unwrap()).await;
        press(&mut app, KeyCode::Left);
        let allocation = draw(&mut app);
        assert!(
            allocation.contains("95%") && allocation.contains("GPU 1"),
            "{allocation}"
        );
        press(&mut app, KeyCode::Esc);
        assert_effort(&draw(&mut app));
        // Opening the picker can refresh install jobs and the local model list.
        while let Ok(action) = rx.try_recv() {
            match action {
                Action::ModelJobs(ModelJobs::Check) => {}
                Action::ReadChatModels(id) => assert_eq!(id, state.session_id),
                _ => panic!("unexpected action before confirmation"),
            }
        }

        press(&mut app, KeyCode::Enter);
        let change = sent_change(&mut rx);
        assert_eq!(change, ChatModelChange::Thinking(ReasoningLevel::Xhigh));
        state.preferences.revision += 1;
        state.preferences.thinking = Some(ReasoningLevel::Xhigh);
        state.display.thinking = "xhigh".into();
        chat_model_update(&mut app, &state, Some(change));
        let screen = draw(&mut app);
        assert!(
            screen.contains(if width == 80 {
                "(llama.cpp) qwen4-abliterated • xhigh • 256K"
            } else {
                "(llama.cpp) Qwen4 35B A3B Uncensored (8-bit) • xhigh • 256K"
            }),
            "{screen}"
        );
        let shortcut = if width == 80 {
            "ctrl+d to detach"
        } else {
            "ctrl+d to close without stopping"
        };
        assert!(screen.contains(shortcut), "{screen}");
        assert!(session.saved.lock().unwrap().is_empty());
        assert!(session.probed.lock().unwrap().is_empty());
        assert!(rx.try_recv().is_err());
    }
}
