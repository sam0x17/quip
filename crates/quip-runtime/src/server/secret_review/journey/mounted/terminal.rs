//! A single-use installed client in the fixture's isolated child process.
//! Only public labels cross the framed protocol or reach the journal.
use crate::{Client, RuntimePaths, service::InstalledDaemon};
use quip_secrets::active::ProtectedBytes;
use quip_types::{
    Branch, BranchId, ClientAction, CommandId, CommandResult, LifecycleCommand, LifecycleStatus,
    NodeId, RunId, RunState, ServerResult, Session, SessionId,
    secret_use::{Exchange, NativeBatch, NativeEntry, Reference, Reply},
};
use rustix::{
    fs::{Mode, OFlags, open},
    io::{FdFlags, fcntl_setfd, write},
    process::{Pid, getpgrp, getpid, setsid},
    pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt},
    termios::{LocalModes, OptionalActions, tcgetattr, tcgetpgrp, tcsetattr, tcsetpgrp},
};
use std::{
    fs::File,
    io::Read,
    mem::ManuallyDrop,
    num::NonZeroU64,
    os::fd::{AsFd, OwnedFd},
    process::Stdio,
    time::Duration,
};
use tokio::{io::AsyncReadExt, net::unix::pipe::Receiver, time::timeout};

fn foreground(tty: &File) -> bool {
    getpgrp() == getpid()
        && tcgetpgrp(tty) == Ok(getpgrp())
        && tcgetattr(tty).is_ok_and(|mode| {
            !mode
                .local_modes
                .intersects(LocalModes::ECHO | LocalModes::ECHONL | LocalModes::ICANON)
        })
}

fn terminal() -> (ManuallyDrop<OwnedFd>, File) {
    setsid().unwrap();
    // Keep the master until process exit. The last close would send
    // SIGHUP to the session leader while the harness is still running.
    let master = ManuallyDrop::new(openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY).unwrap());
    fcntl_setfd(&*master, FdFlags::CLOEXEC).unwrap();
    grantpt(&*master).unwrap();
    unlockpt(&*master).unwrap();
    let name = ptsname(&*master, Vec::new()).unwrap();
    let flags = OFlags::RDWR | OFlags::CLOEXEC;
    let tty = File::from(open(name.as_c_str(), flags, Mode::empty()).unwrap());
    let mut mode = tcgetattr(&tty).unwrap();
    mode.make_raw();
    tcsetattr(&tty, OptionalActions::Now, &mode).unwrap();
    assert!(foreground(&tty));
    (master, tty)
}

fn type_value(master: &OwnedFd, tty: &mut File, replacement: bool) -> ProtectedBytes {
    assert!(foreground(tty));
    let typed: &[u8] = if replacement {
        b"replacement-value"
    } else {
        b"synthetic-value"
    };
    assert_eq!(write(master, typed).unwrap(), typed.len());
    let mut value = ProtectedBytes::new(vec![0; typed.len()]);
    tty.read_exact(&mut value).unwrap();
    assert!(value.as_slice() == typed && foreground(tty));
    value
}

async fn verify(
    client: &mut Client,
    paths: &RuntimePaths,
    expected: &LifecycleStatus,
) -> (InstalledDaemon, LifecycleStatus) {
    let pid = client.local_review_peer().expect("missing local service");
    let ServerResult::Lifecycle(current) = client
        .request(ClientAction::Lifecycle(LifecycleCommand::Inspect))
        .await
        .unwrap()
    else {
        panic!("missing lifecycle inspection")
    };
    assert!(
        current.admission_open
            && current.generation == expected.generation
            && current.identity == expected.identity
            && current.identity.pid == pid
            && client.local_review_peer() == Some(pid)
    );
    // Repeat the installed verifier using only the fixture service manager.
    let proof = InstalledDaemon::verify_mounted(paths, pid, &current).await;
    assert_eq!(client.local_review_peer(), Some(pid));
    (proof, current)
}

async fn bind(client: &mut Client, root: SessionId, branch: BranchId) -> (Session, Branch) {
    let ServerResult::BoundSession {
        session,
        ephemeral: false,
    } = client
        .request(ClientAction::BindSession { session_id: root })
        .await
        .unwrap()
    else {
        panic!("missing mounted session")
    };
    assert!(
        session.id == root
            && session.root_id == root
            && session.parent_id.is_none()
            && session.active_branch == branch
            && !session.archived
    );
    let ServerResult::Branch(current) = client
        .request(ClientAction::GetBranch { branch_id: branch })
        .await
        .unwrap()
    else {
        panic!("missing mounted branch")
    };
    assert!(current.id == branch && current.session_id == root);
    (session, current)
}

async fn exchange(client: &mut Client, request: Exchange) -> Reply {
    let ServerResult::SecretReview(reply) = client
        .request(ClientAction::SecretReview(Box::new(request)))
        .await
        .unwrap()
    else {
        panic!("missing mounted review reply")
    };
    *reply
}

// A second job takes the terminal without closing it or changing the
// reviewed client's PID, executable, sockets or process group.
async fn lose_foreground(tty: &File, primary: &mut Client, private: &mut Client) {
    assert!(foreground(tty));
    let mut job = tokio::process::Command::new("/bin/cat")
        .env_clear()
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let group = Pid::from_raw(job.id().unwrap().try_into().unwrap()).unwrap();
    assert_ne!(group, getpgrp());
    tcsetpgrp(tty, group).unwrap();
    assert_eq!(tcgetpgrp(tty), Ok(group));
    // Repeat the successful inspection on each bound socket. The daemon
    // must close both even though this scripted client still sends frames.
    for client in [private, primary] {
        let refused = client
            .request(ClientAction::Lifecycle(LifecycleCommand::Inspect))
            .await;
        assert!(matches!(refused, Err(crate::RuntimeError::Io(error))
            if error.kind() == std::io::ErrorKind::UnexpectedEof));
        assert!(client.local_review_peer().is_none());
    }
    assert_eq!(tcgetpgrp(tty), Ok(group));
    drop(job.stdin.take());
    assert!(job.wait().await.unwrap().success());
}

pub(super) async fn exercise(
    status: LifecycleStatus,
    root: SessionId,
    branch: BranchId,
    run: Option<RunId>,
    stale: Option<(CommandId, CommandId)>,
) {
    let mut done =
        Receiver::from_owned_fd(std::io::stdin().as_fd().try_clone_to_owned().unwrap()).unwrap();
    let (master, mut tty) = terminal();
    let id = &status.identity;
    assert_eq!(id.executable, std::env::current_exe().unwrap());
    assert!(status.admission_open && !id.instance_id.0.is_nil() && id.service_id.is_some());
    let paths = RuntimePaths::new(&id.state_dir, &id.config_dir).unwrap();
    assert!(!paths.is_remote() && paths.state == id.state_dir && paths.config == id.config_dir);

    if let Some((registration, attachment)) = stale {
        // Probe via two new, authenticated connections. Rejection must not
        // come from a different executable, session, branch or service.
        for request in [
            Exchange::Attach {
                root,
                branch,
                registration,
            },
            Exchange::InspectAsk { attachment },
        ] {
            let mut probe = Client::connect(&paths).await.unwrap();
            verify(&mut probe, &paths, &status).await;
            bind(&mut probe, root, branch).await;
            let refused = probe
                .request(ClientAction::SecretReview(Box::new(request)))
                .await;
            // Failure to redeem an installed witness closes the socket
            // before the ordinary protocol can send an error frame.
            assert!(matches!(refused, Err(crate::RuntimeError::Io(error))
                if error.kind() == std::io::ErrorKind::UnexpectedEof));
            assert!(probe.local_review_peer().is_none());
        }
    }
    let mut primary = Client::connect(&paths).await.unwrap();
    let (proof, _) = verify(&mut primary, &paths, &status).await;
    let original = bind(&mut primary, root, branch).await;
    let revision = original.1.context_revision;
    assert!(foreground(&tty) && primary.local_review_peer() == Some(id.pid));
    let register = Exchange::Register {
        root,
        branch,
        revision,
    };
    let Reply::Registered {
        daemon,
        registration,
    } = exchange(&mut primary, register).await
    else {
        panic!("missing registration")
    };
    assert!(daemon == id.instance_id && !registration.0.is_nil());
    assert!(verify(&mut primary, &paths, &status).await.0 == proof);

    let mut private = Client::connect(&paths).await.unwrap();
    assert!(verify(&mut private, &paths, &status).await.0 == proof);
    assert!(bind(&mut private, root, branch).await == original);
    assert!(foreground(&tty) && private.local_review_peer() == Some(id.pid));
    let attach = Exchange::Attach {
        root,
        branch,
        registration,
    };
    let Reply::Attached { daemon, attachment } = exchange(&mut private, attach).await else {
        panic!("missing attachment")
    };
    assert!(daemon == id.instance_id && !attachment.0.is_nil());
    let (attached, inspected) = verify(&mut private, &paths, &status).await;
    assert!(attached == proof && primary.local_review_peer() == Some(id.pid));

    if let Some((old_registration, old_attachment)) = stale {
        assert_ne!(old_registration, registration);
        assert_ne!(old_attachment, attachment);
    }
    let Some(run) = run else {
        lose_foreground(&tty, &mut primary, &mut private).await;
        return;
    };
    let value = type_value(&master, &mut tty, stale.is_some());
    let reference = Reference::new(CommandId::new(), NonZeroU64::MIN);
    let prefix = "Check this value ";
    let text = format!("{prefix}{}", reference.label());
    let batch = NativeBatch {
        root,
        branch,
        run,
        revision,
        attachment,
        command: CommandId::new(),
        batch: CommandId::new(),
        prompt: NodeId::new(),
        entries: vec![NativeEntry {
            reference,
            offset: prefix.len() as u32,
            length: value.len() as u32,
        }],
    };
    assert!(batch.request(text.clone()).is_some());
    // The private socket cannot carry another frame between receiving
    // the stage acknowledgment, transferring the body and submitting.
    private
        .stage_native(&batch, &[value.as_slice()], || async {
            InstalledDaemon::verify_mounted(&paths, id.pid, &inspected).await == proof
                && primary.local_review_peer() == Some(id.pid)
                && foreground(&tty)
        })
        .await
        .unwrap();
    drop(value);
    assert!(verify(&mut primary, &paths, &status).await.0 == proof);
    assert!(foreground(&tty) && private.local_review_peer() == Some(id.pid));
    let ServerResult::Command(receipt) = private.submit_native(&batch, text).await.unwrap() else {
        panic!("missing mounted turn receipt")
    };
    assert_eq!(receipt.command_id, batch.command);
    let CommandResult::Run(active) = receipt.result else {
        panic!("missing started turn");
    };
    assert!(
        active.id == run
            && active.session_id == root
            && active.branch_id == branch
            && active.epoch == 1
            && active.state == RunState::Running
            && !active.pause_requested
    );
    assert!(verify(&mut private, &paths, &status).await.0 == proof);
    assert_eq!(
        timeout(Duration::from_secs(30), done.read_u8())
            .await
            .unwrap()
            .unwrap(),
        b'.'
    );
    if stale.is_some() {
        let ServerResult::Branch(current) = primary
            .request(ClientAction::GetBranch { branch_id: branch })
            .await
            .unwrap()
        else {
            panic!("missing current branch")
        };
        let next = NativeBatch {
            revision: current.context_revision,
            command: CommandId::new(),
            run: RunId::new(),
            batch: CommandId::new(),
            prompt: NodeId::new(),
            entries: vec![],
            ..batch
        };
        assert!(next.request("Next private turn".into()).is_some());
        assert!(verify(&mut private, &paths, &status).await.0 == proof);
        let queue = crate::update_queue::UpdateQueue::open(&paths)
            .unwrap()
            .unwrap();
        let digest = id
            .executable
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap();
        assert!(!queue.has_pending().unwrap());
        queue
            .stage_for_install(None, digest, None, |_| Ok(id.executable.clone()))
            .unwrap();
        assert!(queue.has_pending().unwrap());
        // Even an empty stage on a previously valid pair must not be
        // acknowledged when the installation is changing underneath it.
        let refused = private
            .request(ClientAction::SecretReview(Box::new(
                Exchange::StageNative {
                    batch: Box::new(next),
                },
            )))
            .await;
        assert!(matches!(refused, Err(crate::RuntimeError::Io(error))
            if error.kind() == std::io::ErrorKind::UnexpectedEof));
        assert!(private.local_review_peer().is_none());
    }
    drop((private, primary, tty));
}
