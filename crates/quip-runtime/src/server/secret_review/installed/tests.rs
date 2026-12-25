use super::*;

fn daemon() -> DaemonIdentity {
    DaemonIdentity {
        instance_id: CommandId::new(),
        pid: std::process::id(),
        state_dir: "/synthetic/state".into(),
        config_dir: "/synthetic/config".into(),
        executable: "/synthetic/bin/quip".into(),
        service_id: None,
    }
}

#[cfg(target_os = "linux")]
#[test]
fn only_a_live_foreground_group_on_a_controlling_tty_qualifies() {
    assert!(linux_foreground(b"11 (a )b\xff) S 2 8 9 34816 8 1"));
    for invalid in [
        "11 (worker) S 2 8 9 0 8", // no controlling tty
        "11 (worker) S 2 8 9 34816 7",
        "11 (worker) S 2 8 9 34816 -1",
        "11 (worker) S 2 0 9 34816 0",
        "11 (worker) T 2 8 9 34816 8",
        "11 (worker) S 2 8 9 34816",
        "11 (worker",
    ] {
        assert!(!linux_foreground(invalid.as_bytes()));
    }
}

#[test]
fn native_exchanges_exclude_plain_protection_fixture_polling_and_unstaged_submission() {
    let attachment = CommandId::new();
    let reference = secret_use::Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
    assert!(native_request(&Exchange::InspectAsk { attachment }));
    assert!(native_request(&Exchange::InspectUse { attachment }));
    assert!(native_request(&Exchange::Detach { attachment }));
    for action in [
        Exchange::Protect {
            attachment,
            reference: reference.clone(),
            length: 1,
        },
        Exchange::Poll {
            attachment,
            references: Vec::new(),
        },
        Exchange::Claim {
            attachment,
            snapshot: CommandId::new(),
            correlation: CommandId::new(),
        },
        Exchange::SubmitNative {
            attachment,
            batch: CommandId::new(),
            text: String::new(),
        },
    ] {
        assert!(!native_request(&action));
    }
    assert!(native_reply(&Reply::Recorded));
    assert!(!native_reply(&Reply::Receive {
        attachment,
        reference,
        length: 1
    }));
    assert!(!native_reply(&Reply::Pending {
        review: None,
        retained: Vec::new()
    }));
}

#[test]
fn the_primary_is_one_use_and_cannot_be_replaced_or_kept_alive() {
    let pairs = Pairings::default();
    let original = Arc::new(Witness {
        daemon: daemon(),
        generation: 0,
        installed: None,
    });
    let mut current = Witness {
        daemon: original.daemon.clone(),
        generation: 1,
        installed: None,
    };
    let id = CommandId::new();
    pairs.register(id, &original).unwrap();
    assert!(pairs.register(id, &original).is_none());
    assert!(pairs.redeem(id, &current).is_none());
    current.generation = 0;
    assert!(pairs.redeem(id, &current).is_none());
    let id = CommandId::new();
    pairs.register(id, &original).unwrap();
    let link = pairs.redeem(id, &current).unwrap();
    assert!(pairs.redeem(id, &current).is_none());
    assert!(link.upgrade().is_some());
    drop(original);
    assert!(link.upgrade().is_none());
}

#[cfg(target_os = "linux")]
async fn answer(rx: &mut mpsc::Receiver<LifecycleControl>, status: LifecycleStatus) {
    let control = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(control.command, LifecycleCommand::Inspect));
    assert!(
        control
            .reply
            .send(Ok(ServerResult::Lifecycle(status)))
            .is_ok()
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_socket_is_pinned_before_exchange_and_cannot_switch_roles() {
    let (_client, socket) = UnixStream::pair().unwrap();
    let peer = Peer::capture(&socket, socket.peer_cred().unwrap().pid(), false, None);
    let status = Lifecycle::new(daemon()).status();
    let paths = RuntimePaths::new(&status.identity.state_dir, &status.identity.config_dir).unwrap();
    let admission = Admission::new();
    let (tx, mut rx) = mpsc::channel(1);
    let mut check = Check::new(
        &peer,
        &admission,
        &tx,
        &paths,
        Some(status.identity.instance_id),
        None,
    );
    let attach = Exchange::Attach {
        registration: CommandId::new(),
        root: SessionId::new(),
        branch: BranchId::new(),
    };
    let poll = Exchange::Poll {
        attachment: CommandId::new(),
        references: vec![],
    };
    assert!(check.prepare(&socket, &poll).await.is_none());
    assert!(rx.try_recv().is_err());
    let (result, ()) = tokio::join!(biased; check.prepare(&socket, &attach), async {
        answer(&mut rx, status.clone()).await;
        answer(&mut rx, status.clone()).await;
    });
    result.unwrap();
    assert!(check.dedicated());
    check.prepare(&socket, &poll).await.unwrap();
    assert!(check.accepts_status(&socket, &Ok(ServerResult::Lifecycle(status.clone()))));
    assert!(!check.accepts_status(&socket, &Err(denied())));
    assert!(rx.try_recv().is_err());
    assert!(
        check
            .prepare(
                &socket,
                &Exchange::Register {
                    root: SessionId::new(),
                    branch: BranchId::new(),
                    revision: 1,
                }
            )
            .await
            .is_none()
    );
    admission.set_open(false);
    assert!(check.transfer(&socket).await.is_none());
    admission.set_open(true);
    let mut changed = status.clone();
    changed.generation += 1;
    assert!(!check.accepts_status(&socket, &Ok(ServerResult::Lifecycle(changed.clone()))));
    let (refused, ()) = tokio::join!(check.transfer(&socket), answer(&mut rx, changed));
    assert!(refused.is_none());
    check.reset();
    assert!(check.dedicated());
    assert!(check.prepare(&socket, &attach).await.is_none());
    assert!(check.transfer(&socket).await.is_none());
    assert!(rx.try_recv().is_err());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn lost_admission_wrong_daemon_or_unverifiable_service_cannot_select_a_fixture() {
    let (_client, socket) = UnixStream::pair().unwrap();
    let peer = Peer::capture(&socket, socket.peer_cred().unwrap().pid(), false, None);
    let status = Lifecycle::new(daemon()).status();
    let paths = RuntimePaths::new(&status.identity.state_dir, &status.identity.config_dir).unwrap();
    for change in ["closed", "daemon", "generation", "service", "lost"] {
        let admission = Admission::new();
        let (tx, mut rx) = mpsc::channel(1);
        let mut check = Check::new(
            &peer,
            &admission,
            &tx,
            &paths,
            Some(status.identity.instance_id),
            None,
        );
        let register = Exchange::Register {
            root: SessionId::new(),
            branch: BranchId::new(),
            revision: 1,
        };
        let (result, ()) = tokio::join!(biased; check.prepare(&socket, &register), async {
            let mut response = status.clone();
            match change {
                "closed" => admission.set_open(false),
                "daemon" => response.identity.instance_id = CommandId::new(),
                "generation" => {
                    answer(&mut rx, status.clone()).await;
                    response.generation += 1;
                }
                // The self PID is never eligible for an installed service.
                "service" => response.identity.service_id = Some("synthetic".into()),
                "lost" => {
                    drop(rx);
                    return;
                }
                _ => unreachable!(),
            }
            answer(&mut rx, response).await;
        });
        assert!(result.is_none(), "{change}");
        assert!(matches!(check.state, State::Spent { .. }));
    }
}

#[tokio::test]
async fn a_disconnect_cancels_an_in_flight_check() {
    let (client, socket) = UnixStream::pair().unwrap();
    drop(client);
    let accepted = tokio::time::timeout(
        Duration::from_secs(1),
        allowed(&socket, std::future::pending()),
    )
    .await
    .unwrap();
    assert!(!accepted);
}
