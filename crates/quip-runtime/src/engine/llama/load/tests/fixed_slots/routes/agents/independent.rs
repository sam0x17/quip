use super::*;

#[tokio::test]
async fn two_workers_serve_a_family_and_another_chat_after_a_queued_child_is_cancelled() {
    timeout(Duration::from_secs(30), exercise_pair())
        .await
        .unwrap();
}

async fn exercise_pair() {
    let (group, held) = super::super::independent::pair().await;
    let group = Arc::new(group);
    let (hold, mut requests) = mpsc::unbounded_channel();
    for server in &held {
        server.0.with(|s| s.hold_chats = Some(hold.clone()));
    }
    let mut config = execution(&held[0].3, &held[0].0);
    config.exec_helper = std::env::current_exe().unwrap();
    let routes = Arc::new(EngineRoutes::launched(
        ManagedInference::independent(group.clone()),
        Arc::new(GenerationCapacity::new(&config)),
    ));
    assert_eq!(routes.agent_sequences(), 2);
    config.engine_routes = Some(routes.clone());
    let dir = private_temp();
    let paths = RuntimePaths::new(dir.path().join("state"), dir.path().join("config")).unwrap();
    let (ready, started) = oneshot::channel();
    let (shutdown, stopped) = oneshot::channel::<()>();
    let options = ServeOptions {
        execution: Some(config),
        on_ready: Some(Box::new(move |_| {
            ready.send(()).unwrap();
            Ok(())
        })),
        ..Default::default()
    };
    let daemon = tokio::spawn(serve_with_options(paths.clone(), options, async {
        let _ = stopped.await;
    }));
    started.await.unwrap();
    let mut client = Client::connect(&paths).await.unwrap();
    let parent = root(&mut client, &paths).await;
    let other = root(&mut client, &paths).await;
    let parent_run = start(&mut client, &parent, A).await;
    let (parent_call, active) = occupy(&mut requests, true).await;
    let agents = children(&mut client, parent.id).await;
    assert_eq!(agents.len(), 1);
    let first = agents[0].id;
    let first_run = active_run(&mut client, first).await;
    let (counts, assignments) = routes.requested_activity();
    assert_eq!(counts, (2, 0));
    let assigned = |run| {
        assignments
            .iter()
            .find(|r| r.run == run)
            .unwrap()
            .slot
            .unwrap()
    };
    assert_ne!(assigned(parent_run), assigned(first_run));
    let waiter = spawn_sibling(&mut client, parent.id).await;
    eventually("wait for sibling", || group.queued() == 1).await;
    let second_run = active_run(&mut client, waiter.id).await;
    let other_run = start(&mut client, &other, C).await;
    eventually("wait for second root", || group.queued() == 2).await;
    assert_eq!(routes.requested_activity().0, (2, 2));
    let cancelled = cancel(&mut client, parent.id, other.id, waiter.id).await;
    eventually("cancel unsent child", || group.queued() == 1).await;
    assert!(requests.is_empty());
    active.respond.send(None).unwrap();
    let winner = requests.recv().await.unwrap();
    assert_eq!(winner.request["id_slot"], 0);
    assert!(!child(&winner) && winner.request["messages"].to_string().contains(C));
    assert_eq!(
        assigned(first_run),
        routes
            .requested_activity()
            .1
            .iter()
            .find(|r| r.run == other_run)
            .unwrap()
            .slot
            .unwrap()
    );
    winner.respond.send(None).unwrap();
    parent_call.respond.send(None).unwrap();
    let replies = tokio::spawn(reply(requests));
    settled(&mut client, other_run, RunState::Completed).await;
    settled(&mut client, parent_run, RunState::Completed).await;
    check_children(
        &mut client,
        parent.id,
        [(first, first_run), (waiter.id, second_run)],
        Some((waiter.id, cancelled)),
    )
    .await;
    shutdown.send(()).unwrap();
    daemon.await.unwrap().unwrap();
    for server in &held {
        server.0.with(|s| {
            s.hold_chats = None;
            assert!(!s.chats.is_empty());
            assert!(s.chat_slots.iter().all(|slot| *slot == Some(0)));
        });
    }
    drop(hold);
    assert_eq!(replies.await.unwrap(), (0, 0));
    assert_eq!(group.queued(), 0);
    assert_eq!(routes.requested_activity().0, (0, 0));
}
