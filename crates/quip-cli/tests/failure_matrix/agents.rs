//! A Git worktree belongs to the user even when the daemon dies mid-merge.
use super::{
    journal::client,
    mail::{active, next, request, send},
    tools::{get_run, reconcile, refused_resume},
    *,
};
use quip_test_support::{
    bounded::{bounded, eventually},
    fault::{Action, FaultPlan, wait_reached},
    process::assert_gone,
    provider::COMPLETIONS_PATH,
    sse,
    store_oracle::consistent,
};
use quip_tools::process::{Liveness, ProcessInspector, SystemInspector};
use quip_types::{AgentState, AgentWorkspace, ClientAction, RunState, ServerResult, ToolState};
use serde_json::json;
use std::{fs, os::unix::fs::PermissionsExt};
use tokio::net::TcpListener;

pub(super) fn git(cwd: &Path, args: &[&str]) -> String {
    let output = success(
        Command::new("git")
            .current_dir(cwd)
            .env_clear()
            .env("HOME", "/nonexistent")
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_DEFAULT_REF_FORMAT", "files")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .args(args),
        &[],
    );
    String::from_utf8(output).unwrap().trim().to_owned()
}

fn assert_no_locks(directory: &Path) {
    for entry in fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            assert_no_locks(&entry.path());
        } else {
            assert!(
                !entry.file_name().as_encoded_bytes().ends_with(b".lock"),
                "{entry:?}"
            );
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Crash {
    AfterBind,
    Prepared,
    BeforeConfirm,
}

async fn interrupted_integration(crash: Crash) {
    let dirs = RuntimeDirs::new("git-crash");
    let parent = &dirs.cwd;
    git(parent, &["init", "-q", "-b", "main"]);
    git(parent, &["config", "user.name", "Fixture User"]);
    git(parent, &["config", "user.email", "fixture@example.invalid"]);
    fs::write(parent.join(".gitignore"), "ignored\n").unwrap();
    fs::write(parent.join("ignored"), b"private\0data").unwrap();
    fs::write(parent.join("tracked"), "original").unwrap();
    git(parent, &["add", "."]);
    git(parent, &["commit", "-qm", "initial"]);
    let target = git(parent, &["rev-parse", "HEAD"]);
    let git_dir = parent.join(".git");
    let lock = git_dir.join("refs/heads/main.lock");
    let armed = git_dir.join("armed");
    let point = match crash {
        Crash::AfterBind => Some("workspace.integrate.after_bind"),
        Crash::Prepared => None,
        Crash::BeforeConfirm => Some("workspace.integrate.before_confirm"),
    };
    let fault = point.map(|name| {
        FaultPlan::new()
            .daemon(name, Action::Pause)
            .markers(dirs.path())
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}{COMPLETIONS_PATH}",
        listener.local_addr().unwrap()
    );
    let spawn = |plan: Option<&FaultPlan>| {
        ProcessDaemon::spawn(
            Path::new(QUIP),
            &dirs,
            &[],
            &["--endpoint", &endpoint],
            plan,
        )
    };
    let mut daemon = spawn(fault.as_ref());
    daemon.ready().await;
    let mut rpc = client(&dirs).await;
    let root = new_chat(&dirs);
    success(
        cli(&dirs).args([
            "agents",
            &root.id.to_string(),
            "spawn",
            "Commit a change.",
            "--workspace",
            "worktree",
        ]),
        &[],
    );

    let (call, _) = next(&listener).await;
    send(
        call,
        sse::tool(
            "change",
            "bash",
            json!({
                "command": "printf changed > tracked && git commit -qm change -- tracked"
            }),
        ),
    )
    .await;
    let (call, _) = next(&listener).await;
    send(call, sse::answer("Committed the change.")).await;

    // Child completion starts a turn for the idle parent.
    let (call, _) = next(&listener).await;
    let ServerResult::Agents(children) = request(
        &mut rpc,
        ClientAction::ListAgents {
            parent_id: root.id,
            after: None,
            limit: 8,
            visible_only: false,
            include_capacity: false,
        },
    )
    .await
    else {
        panic!("expected agents")
    };
    assert_eq!(children.len(), 1);
    let child = &children[0];
    assert_eq!(child.state, AgentState::Complete, "{child:?}");
    let AgentWorkspace::Worktree {
        directory, branch, ..
    } = &child.workspace
    else {
        panic!("expected separate worktree")
    };
    let checkout = Path::new(directory);
    let source = git(checkout, &["rev-parse", "HEAD"]);
    assert_ne!(target, source, "{child:?}");
    assert_eq!(
        child.result.as_ref().unwrap().commit.as_ref(),
        Some(&source)
    );
    let previous = active(&mut rpc, root.id).await;

    if crash == Crash::Prepared {
        // Ignore ORIG_HEAD and other ref transactions. Git holds the
        // branch lock only once the update to the branch itself is ready.
        let hook = git_dir.join("hooks/reference-transaction");
        fs::write(
            &hook,
            r#"#!/bin/sh
[ "$1" = prepared ] || exit 0
while read -r old new ref; do
    if [ "$ref" = refs/heads/main ]; then
        echo $$ > .git/armed
        exec sleep 6
    fi
done
exit 0
"#,
        )
        .unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let integration = json!({
        "agent_id": child.id,
        "source_commit": source,
        "target_branch": "main",
        "target_commit": target,
    });
    send(call, sse::tool("integrate", "git_integrate", integration)).await;
    let held_lock = if let Some(name) = point {
        assert_eq!(wait_reached(dirs.path(), name, DEFAULT).await, daemon.id());
        None
    } else {
        eventually("Git prepared the branch update", DEFAULT, || {
            fs::read_to_string(&armed).is_ok_and(|pid| pid.ends_with('\n'))
        })
        .await;
        Some(fs::read(&lock).unwrap())
    };
    // During reference preparation Git can already have changed the index
    // and worktree. Recovery must preserve exactly the interrupted state.
    let snapshot = || {
        (
            fs::read(git_dir.join("index")).unwrap(),
            fs::read(parent.join("tracked")).unwrap(),
        )
    };
    let interrupted = snapshot();
    daemon.sigkill();
    drop(rpc);
    if crash == Crash::Prepared {
        assert_gone(&armed, DEFAULT);
    }
    let mut daemon = spawn(None);
    daemon.ready().await;
    let mut rpc = client(&dirs).await;
    let blocked = get_run(&mut rpc, previous.id).await;
    assert_eq!(blocked.state, RunState::Blocked, "{blocked:?}");
    assert_eq!(blocked.epoch, previous.epoch + 1);
    assert_eq!(blocked.reason.as_deref(), Some("tool_outcome_unknown"));
    let unknown = bounded(rpc.unknown_tools(root.id)).await.unwrap();
    assert_eq!(unknown.len(), 1);
    let tool = &unknown[0];
    assert_eq!(tool.name, "git_integrate");
    assert_eq!(tool.run_id, previous.id);
    assert_eq!(tool.state, ToolState::OutcomeUnknown);
    let process = tool.process.as_ref().unwrap();
    let inspector = SystemInspector::default();
    eventually("Git process exit", DEFAULT, || {
        inspector.liveness(process) == Liveness::Exited
    })
    .await;
    let message = refused_resume(&dirs, previous.id);
    assert!(
        message.contains(&format!("Recorded process {} (exited)", process.pid)),
        "{message}"
    );
    assert_eq!(bounded(rpc.unknown_tools(root.id)).await.unwrap(), unknown);
    assert_eq!(
        message.contains("refs/heads/main.lock"),
        crash == Crash::Prepared,
        "{message}"
    );
    let head = git(parent, &["rev-parse", "refs/heads/main"]);
    match crash {
        Crash::AfterBind => {
            assert_eq!(head, target);
            assert_eq!(fs::read(parent.join("tracked")).unwrap(), b"original");
            assert_no_locks(&git_dir);
        }
        Crash::Prepared => {
            assert_eq!(head, target);
            assert_eq!(fs::read(&lock).unwrap(), held_lock.unwrap());
            assert_eq!(snapshot(), interrupted);
        }
        Crash::BeforeConfirm => {
            assert_eq!(head, source);
            assert_eq!(fs::read(parent.join("tracked")).unwrap(), b"changed");
            reconcile(&dirs, tool, "succeeded");
            let log = git(parent, &["reflog", "show", "--format=%H", "main"]);
            assert_eq!(
                log.lines().collect::<Vec<_>>(),
                [source.as_str(), target.as_str()]
            );
        }
    }
    assert_eq!(fs::read(parent.join("ignored")).unwrap(), b"private\0data");
    assert_eq!(git(checkout, &["rev-parse", "HEAD"]), source);
    assert_eq!(&git(checkout, &["branch", "--show-current"]), branch);
    assert_eq!(fs::read(checkout.join("tracked")).unwrap(), b"changed");
    git(parent, &["fsck"]);
    daemon.sigkill();
    consistent(&dirs.state.join("journal.sqlite3"));
}

#[tokio::test]
async fn sigkill_during_git_integrate_reports_the_bound_process_and_preserves_both_trees() {
    for crash in [Crash::AfterBind, Crash::BeforeConfirm, Crash::Prepared] {
        interrupted_integration(crash).await;
    }
}
