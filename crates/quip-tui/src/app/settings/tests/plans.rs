use super::*;
use crate::settings::MeasuredPlans;

type Rows = Option<(u8, u64)>;
const FIXED: Rows = Some((2, 65_536));

fn with_plans(saved: bool, fixed: Rows, sent: Arc<Mutex<Vec<Rows>>>) -> Host {
    let (mut host, _) = if saved {
        fixed_modal(true, Some(3))
    } else {
        measured_modal()
    };
    host.overview.backend.mode = BackendMode::ManagedOmlx;
    let saved = host
        .initial
        .fixed_rows
        .map(|row| (row.requests, row.window_tokens));
    Arc::get_mut(&mut host.session).unwrap().plans = Some(Arc::new(move || {
        let sent = Arc::clone(&sent);
        Box::pin(async move {
            Ok(MeasuredPlans {
                model: "qwen4-abliterated".into(),
                automatic: 524_288,
                saved,
                fixed,
                switch: Box::new(move |rows, control| {
                    Box::pin(async move {
                        control.begin_apply()?;
                        sent.lock().unwrap().push(rows);
                        Ok(Applied {
                            message: "Changed capacity plan.".into(),
                            profile: None,
                            retry: None,
                        })
                    })
                }),
            })
        })
    }));
    host
}

fn open(host: &Host, remote: bool) -> Modal {
    let mut paths = RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap();
    paths.remote = remote;
    let mut modal = Modal::open(host, &paths, None).unwrap();
    select_row(&mut modal, MainRow::Instances);
    modal
}

fn review(modal: &mut Modal) {
    let options = modal.instance_options();
    assert!(options.last().unwrap().starts_with("Review measured"));
    select(modal, options.len() - 1);
}

async fn loaded(modal: &mut Modal) {
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while modal.polling(false) {
            tokio::task::yield_now().await;
            modal.progress_changed();
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_plan_change_is_confirmed_separately_from_copies_and_ordinary_saves() {
    for (saved, expected) in [(false, FIXED), (true, None)] {
        let sent = Arc::default();
        let host = with_plans(saved, FIXED, Arc::clone(&sent));
        let mut modal = open(&host, false);
        review(&mut modal);
        assert!(modal.polling(false));
        loaded(&mut modal).await;
        let view = text(&mut modal).join("\n");
        assert!(view.contains("2 concurrent requests at 65,536 tokens each"));
        assert!(view.contains("Automatic (524,288 tokens)"));
        assert_eq!(view.contains("no matching measurement"), saved);
        select(&mut modal, 1);
        assert_eq!(modal.selected, 0);
        assert!(text(&mut modal).join("\n").contains("all chats"));
        assert_eq!(modal.key(key(KeyCode::Enter)), Effect::Stay);
        assert_eq!(modal.selected, 0);
        select(&mut modal, 1);
        assert_eq!(modal.key(key(KeyCode::Esc)), Effect::Stay);
        assert!(sent.lock().unwrap().is_empty());
        select(&mut modal, 1);
        select(&mut modal, 1);
        assert!(modal.pending());
        modal.key(key(KeyCode::Enter));
        let outcome = plan_save(&mut modal).await;
        assert!(outcome.close && !outcome.reload);
        assert_eq!(*sent.lock().unwrap(), [expected]);
        assert!(modal.draft == host.initial);
        assert!(host.session.saved.lock().unwrap().is_empty());
        assert!(host.session.probed.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn plan_review_preserves_drafts_waits_for_preferences_and_hides_unverified_choices() {
    let sent = Arc::default();
    let host = with_plans(false, None, Arc::clone(&sent));
    let remote = open(&host, true);
    assert!(remote.read_plans.is_none());
    let mut modal = open(&host, false);
    modal.draft.auto_update = !modal.draft.auto_update;
    review(&mut modal);
    assert!(matches!(modal.mode, Mode::Instances));
    assert!(modal.error.as_deref().unwrap().contains("Save or discard"));
    assert!(modal.draft != modal.original);
    modal.draft = modal.original.clone();
    let (writes, waiting) = watch::channel(true);
    modal.wait_for_writes(waiting);
    review(&mut modal);
    tokio::task::yield_now().await;
    assert!(modal.polling(false));
    writes.send(false).unwrap();
    loaded(&mut modal).await;
    assert_eq!(modal.list_page().unwrap().options, ["Back"]);
    select(&mut modal, 0);
    assert!(matches!(modal.mode, Mode::Instances));
    assert!(sent.lock().unwrap().is_empty());
}
