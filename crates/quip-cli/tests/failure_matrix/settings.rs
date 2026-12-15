use super::*;
use quip_runtime::SettingsStore;
use quip_test_support::{
    fault::{Action, FaultPlan, wait_reached_blocking},
    oracle::{assert_bytes_one_of, assert_no_visible_temporary},
};
use std::{fs, os::unix::fs::MetadataExt, time::Duration};

#[tokio::test]
async fn settings_update_killed_at_each_write_step_keeps_one_complete_document() {
    const PROMPT: &[u8] = b"Replacement prompt\nwith two lines.";
    for (side, landed) in [("before", false), ("after", true)] {
        let dirs = RuntimeDirs::new("cfg");
        let store = SettingsStore::open(&dirs.config).unwrap();
        success(cli(&dirs).args(["settings", "init"]), &[]);
        let old = store.load().unwrap();
        let path = dirs.config.join("settings.toml");
        let revision = old.stamp.revision.to_string();
        let update = |home: &RuntimeDirs| {
            let mut cmd = cli(home);
            cmd.args([
                "settings",
                "update",
                "--system-prompt-stdin",
                "--expected-revision",
                &revision,
                "--expected-digest",
                &old.stamp.digest,
            ]);
            cmd
        };

        // Compare with an uninterrupted update from the exact same bytes.
        let clean = RuntimeDirs::new("clean");
        fs::copy(&path, clean.config.join("settings.toml")).unwrap();
        success(&mut update(&clean), PROMPT);
        let new = fs::read(clean.config.join("settings.toml")).unwrap();

        let point = format!("settings.write.{side}_rename");
        let plan = FaultPlan::new()
            .cli(&format!("{point}/settings.toml"), Action::Pause)
            .markers(dirs.path());
        let mut child =
            ChildGuard::spawn(update(&dirs).envs(plan.to_env()).stdin(Stdio::piped())).unwrap();
        child.stdin().unwrap().write_all(PROMPT).unwrap();
        assert_eq!(
            wait_reached_blocking(dirs.path(), &point, DEFAULT),
            child.id()
        );
        child.kill();

        assert_eq!(
            assert_bytes_one_of(&path, &[old.toml.as_bytes(), &new]),
            usize::from(landed)
        );
        assert_no_visible_temporary(&dirs.config, "settings.toml");
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert_eq!(fs::metadata(&dirs.config).unwrap().mode() & 0o777, 0o700);
        let lock = fs::OpenOptions::new()
            .write(true)
            .open(dirs.config.join("settings.lock"))
            .unwrap();
        quip_test_support::bounded::eventually(
            "released settings lock",
            Duration::from_secs(1),
            || lock.try_lock().is_ok(),
        )
        .await;
        drop(lock);
        let shown: serde_json::Value = serde_json::from_slice(&success(
            cli(&dirs).args(["settings", "show", "--json"]),
            &[],
        ))
        .unwrap();
        let found = store.load().unwrap();
        assert_eq!(found.stamp.revision, old.stamp.revision + u64::from(landed));
        assert_eq!(shown["desired_stamp"], serde_json::json!(found.stamp));

        let retry = run(&mut update(&dirs), PROMPT);
        assert_eq!(retry.status.success(), !landed, "{retry:?}");
        if landed {
            assert!(String::from_utf8_lossy(&retry.stderr).contains("settings changed"));
        }
        assert_eq!(fs::read(&path).unwrap(), new);
        assert_eq!(store.load().unwrap().stamp.revision, old.stamp.revision + 1);
    }
}

#[tokio::test]
async fn saved_settings_survive_a_daemon_crash_and_apply_by_their_class() {
    use super::journal::{client, receipt};
    use quip_runtime::settings::{
        ExecutionSettings, ExternalQwenSettings, RetrySettings, Settings,
    };
    use quip_test_support::{
        bounded::bounded, provider::FakeProvider, sse, store_oracle::consistent,
    };
    use quip_types::{
        ClientAction, Command, CommandRequest, Message, NodeId, Role, RunId, RunState, ServerResult,
    };
    for structural in [false, true] {
        let dirs = RuntimeDirs::new("saved");
        let provider = FakeProvider::start(vec![sse::answer("acknowledged")]).await;
        let store = SettingsStore::open(&dirs.config).unwrap();
        let initial = store
            .initialize(Settings {
                system_prompt: "original-prompt-918".into(),
                retry: RetrySettings {
                    enabled: false,
                    ..Default::default()
                },
                execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
                    endpoint: provider.endpoint(),
                    output_tokens: 2048,
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();
        let mut first = ProcessDaemon::spawn(Path::new(QUIP), &dirs, &[], &[], None);
        first.ready().await;
        let chat = new_chat(&dirs);
        let show = || -> serde_json::Value {
            serde_json::from_slice(&success(
                cli(&dirs).args(["settings", "show", "--json"]),
                &[],
            ))
            .unwrap()
        };
        let first_record = show()["applied_record"].clone();
        assert_eq!(first_record["captured"], serde_json::json!(initial.stamp));
        let mut desired = initial.settings;
        if structural {
            let ExecutionSettings::ExternalQwen(ref mut settings) = desired.execution else {
                unreachable!()
            };
            settings.output_tokens = 1024;
        } else {
            desired.system_prompt = "replacement-prompt-765".into();
        }
        let saved = store.update(&initial.stamp, desired).unwrap();
        let applied = run(cli(&dirs).args(["settings", "apply"]), &[]);
        let state = if structural {
            "restart_required"
        } else {
            "applied_live"
        };
        let report: serde_json::Value = serde_json::from_slice(&applied.stdout).unwrap();
        assert_eq!(report["applied"]["state"], state);
        let shown = show();
        assert_eq!(shown["live"]["applied"]["state"], state);
        assert_eq!(
            shown["applied_record"]["captured"],
            first_record["captured"]
        );
        first.sigkill();

        let mut second = ProcessDaemon::spawn(Path::new(QUIP), &dirs, &[], &[], None);
        second.ready().await;
        let restarted = show();
        assert_eq!(
            restarted["applied_record"]["captured"],
            serde_json::json!(saved.stamp)
        );
        assert_ne!(
            restarted["applied_record"]["daemon"]["instance_id"],
            first_record["daemon"]["instance_id"]
        );
        let run_id = RunId::new();
        let mut rpc = client(&dirs).await;
        receipt(
            &mut rpc,
            ClientAction::StartTurn(Box::new(CommandRequest::new(Command::BeginTurn {
                id: run_id,
                session_id: chat.id,
                branch_id: chat.active_branch,
                expected_revision: 0,
                user_node_id: NodeId::new(),
                message: Message::text(Role::User, "Confirm."),
                from_queue: None,
                supersede: None,
            }))),
        )
        .await;
        let request = provider.wait_for_request(1).await;
        assert_eq!(request["max_tokens"], if structural { 1024 } else { 2048 });
        let text = request["messages"].to_string();
        assert_eq!(
            text.matches("replacement-prompt-765").count(),
            usize::from(!structural)
        );
        assert_eq!(
            text.matches("original-prompt-918").count(),
            usize::from(structural)
        );
        bounded(async {
            loop {
                let ServerResult::Run(current) =
                    rpc.request(ClientAction::GetRun { run_id }).await.unwrap()
                else {
                    panic!("expected run")
                };
                if current.state != RunState::Running {
                    assert_eq!(current.state, RunState::Completed);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        second.sigkill();
        assert_eq!(provider.finish().await.len(), 1);
        consistent(&dirs.state.join("journal.sqlite3"));
    }
}
