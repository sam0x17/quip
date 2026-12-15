use super::*;
use quip_types::models::RemovalPreview;

const MODEL: &str = "qwen4-standard";

async fn removal_reply(
    rx: &mut mpsc::Receiver<Update>,
    request: CommandId,
) -> Result<Box<ModelReply>, String> {
    let update = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap();
    let Some(Update::ModelRemoval {
        request: answered,
        result,
    }) = update
    else {
        panic!("expected a model removal update");
    };
    assert_eq!(answered, request);
    result
}

fn preview(request: CommandId) -> ModelJobs {
    ModelJobs::PreviewRemoval {
        request,
        model: MODEL.into(),
    }
}

fn confirm(request: CommandId) -> ModelJobs {
    ModelJobs::ConfirmRemoval {
        request,
        model: MODEL.into(),
        revision: "reviewed".into(),
    }
}

#[tokio::test]
async fn removal_rechecks_both_directories_on_the_connection_used_for_each_step() {
    let (_directory, paths, listener) = fixture();
    std::fs::create_dir(&paths.config).unwrap();
    let elsewhere = paths.state.join("other");
    std::fs::create_dir(&elsewhere).unwrap();
    let different_state = RuntimePaths::new(&elsewhere, &paths.config).unwrap();
    let different_config = RuntimePaths::new(&paths.state, &elsewhere).unwrap();
    let plan = Box::new(ModelReply::RemovalPreview(Box::new(RemovalPreview {
        model: MODEL.into(),
        location: paths.config.join("models").join(MODEL),
        removable_bytes: 100,
        kept_files: vec![],
        owned: true,
        revision: "reviewed".into(),
    })));
    // The service reports canonical paths even when the terminal reached
    // both directories through aliases.
    let alias = RuntimePaths {
        remote: false,
        launch: Default::default(),
        state: paths.state.join("state alias"),
        config: paths.state.join("config alias"),
    };
    std::os::unix::fs::symlink(&paths.state, &alias.state).unwrap();
    std::os::unix::fs::symlink(&paths.config, &alias.config).unwrap();
    let (mut worker, mut rx) = model_worker(alias);
    // One rejected preview, one successful preview, then a replacement
    // service answers the confirmation on the same socket but another config.
    for (identity, checking, matches) in [
        (&different_state, true, false),
        (&paths, true, true),
        (&different_config, false, false),
    ] {
        let request = CommandId::new();
        worker
            .model_jobs(if checking {
                preview(request)
            } else {
                confirm(request)
            })
            .await;
        let connected = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut stream = BufReader::new(connected.0);
        let inspect = read_request(&mut stream).await;
        assert!(matches!(
            inspect.action,
            ClientAction::Lifecycle(LifecycleCommand::Inspect)
        ));
        reply(&mut stream, &inspect, lifecycle(identity)).await;
        if matches {
            let next = read_request(&mut stream).await;
            assert!(
                matches!(&next.action, ClientAction::Models(cmd) if matches!(**cmd, ModelCommand::PreviewRemoval { .. }))
            );
            reply(&mut stream, &next, ServerResult::Models(plan.clone())).await;
            assert_eq!(removal_reply(&mut rx, request).await, Ok(plan.clone()));
        } else {
            let error = removal_reply(&mut rx, request).await.unwrap_err();
            assert!(error.contains("state and config directories"), "{error}");
            assert_eq!(stream.read_line(&mut String::new()).await.unwrap(), 0);
        }
    }
}

#[tokio::test]
async fn removal_uses_a_preview_and_a_separate_revision_bound_confirmation() {
    let (_directory, paths, listener) = fixture();
    let plan = Box::new(ModelReply::RemovalPreview(Box::new(RemovalPreview {
        model: MODEL.into(),
        location: paths.config.join("models").join(MODEL),
        removable_bytes: 62_060_000_000,
        kept_files: vec!["projector.gguf".into()],
        owned: true,
        revision: "reviewed".into(),
    })));
    let removed = Box::new(ModelReply::Removed {
        model: MODEL.into(),
        removed_bytes: 62_060_000_000,
        kept_files: true,
        message: "Removed qwen4-standard.".into(),
    });
    let answers = [plan.clone(), removed.clone()]
        .into_iter()
        .map(|reply| answer(move |_| Ok(ServerResult::Models(reply))))
        .collect();
    let mut seen = serve_models(listener, answers);
    let (mut worker, mut rx) = model_worker(paths);
    let check = CommandId::new();
    worker.model_jobs(preview(check)).await;
    assert_eq!(removal_reply(&mut rx, check).await, Ok(plan));
    let approve = CommandId::new();
    worker.model_jobs(confirm(approve)).await;
    assert_eq!(removal_reply(&mut rx, approve).await, Ok(removed));
    let requests = drain_requests(&mut seen);
    let [
        (0, ClientAction::Models(check)),
        (1, ClientAction::Models(approve)),
    ] = requests.as_slice()
    else {
        panic!("expected two model requests on separate connections");
    };
    assert_eq!(
        **check,
        ModelCommand::PreviewRemoval {
            model: MODEL.into()
        }
    );
    assert_eq!(
        **approve,
        ModelCommand::ConfirmRemoval {
            model: MODEL.into(),
            revision: "reviewed".into(),
        }
    );
}

#[tokio::test]
async fn old_services_and_busy_models_explain_the_refusal_without_fallback() {
    let (_directory, paths, listener) = fixture();
    let mut seen = serve_models(
        listener,
        vec![
            answer(|_| unread()),
            answer(|_| {
                Err(ProtocolError::new(
                    ErrorCode::Busy,
                    "busy: Choose another default first.",
                ))
            }),
            answer(|_| unread()),
        ],
    );
    let (mut worker, mut rx) = model_worker(paths);
    for (checking, reason) in [
        (true, "quip restart"),
        (true, "Choose another default first."),
        (false, "quip restart"),
    ] {
        let request = CommandId::new();
        worker
            .model_jobs(if checking {
                preview(request)
            } else {
                confirm(request)
            })
            .await;
        let refusal = removal_reply(&mut rx, request).await.unwrap_err();
        assert!(refusal.contains(reason), "{refusal}");
        assert!(!refusal.starts_with("busy: "));
    }
    worker.poll_model_jobs().await;
    assert_eq!(drain_requests(&mut seen).len(), 3);
}

#[tokio::test]
async fn lost_removal_reply_is_reported_and_never_retried() {
    let (_directory, paths, listener) = fixture();
    let mut seen = serve_models(listener, Vec::new());
    let (mut worker, mut rx) = model_worker(paths);
    let request = CommandId::new();
    worker.model_jobs(confirm(request)).await;
    let message = removal_reply(&mut rx, request).await.unwrap_err();
    assert!(message.contains("Check quip model list"), "{message}");
    worker.poll_model_jobs().await;
    let requests = drain_requests(&mut seen);
    assert_eq!(requests.len(), 1);
    assert!(
        matches!(&requests[0].1, ClientAction::Models(command) if matches!(**command, ModelCommand::ConfirmRemoval { .. }))
    );
    assert!(rx.try_recv().is_err());
}
