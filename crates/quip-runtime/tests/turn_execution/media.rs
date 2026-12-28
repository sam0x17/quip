//! Follow an actual model request through approval, download updates,
//! settings publication and tool discovery. No weights or services.
use super::*;
use quip_runtime::{
    ServeOptions, Settings, SettingsStore,
    settings::{CredentialMode, ExecutionSettings, ExternalQwenSettings},
};
use quip_test_support::mcp::StdioScript;

async fn flow(kind: MediaKind, allow: bool, revoke: bool, fresh: bool) {
    let fixture = Fixture::new();
    let (provider, endpoint) = listener().await;
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    let original = store
        .initialize(Settings {
            execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
                endpoint,
                model: "fixture-qwen".into(),
                context_tokens: 65536,
                output_tokens: 4096,
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
    let exe = fixture.cwd.join("local-helper");
    let server_id = format!("quip_{}", kind.name());
    let generator = format!("generate_{}", kind.name());
    let server = StdioScript::new(&server_id).tool(&generator, json!({"type":"object"}));
    write_executable(
        &exe,
        &format!(
            "#!/bin/sh\n[ \"$1 $2 $5 $6\" = \"mcp media --managed {}\" ] || exit 1\nset --\n{}",
            kind.name(),
            server.script()
        ),
    );
    let execution = original
        .settings
        .execution_config(exe, CredentialMode::Foreground)
        .unwrap();
    let (daemon, mut client) = fixture
        .start_options(ServeOptions {
            execution,
            media_installer: Some(|path, kind, tx| {
                Box::pin(async move {
                    assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o700);
                    let base = path.parent().unwrap();
                    fs::write(base.join("entered"), kind.name()).unwrap();
                    tx.send_replace(MediaProgress {
                        kind,
                        stage: "Fixture download".into(),
                        downloaded: 5,
                        total: Some(10),
                    });
                    while !base.join("complete").exists() {
                        sleep(Duration::from_millis(5)).await;
                    }
                    true
                })
            }),
            ..Default::default()
        })
        .await;
    // Keep the owner connection alive during promotion. As in the TUI,
    // the new session has no mailbox poll before the first model request.
    let mut owner = Client::connect(&fixture.paths).await.unwrap();
    let (chat, first) = if fresh {
        let (chat, first) = first_turn::draft(&fixture, &mut owner).await;
        (chat, Some(first))
    } else {
        (fixture.session(&mut client).await, None)
    };
    let poll = || ClientAction::GetMailboxSummary {
        session_id: chat.id,
        gent_secrets: false,
    };
    let run = if let Some(first) = first {
        let action = ClientAction::StartFirstTurn(Box::new(first));
        receipt_run(&command(ask(&mut client, action).await))
    } else {
        assert!(
            matches!(ask(&mut client,poll()).await,ServerResult::MailboxSummary(m) if m.media_review.is_none())
        );
        mcp::start_turn(&mut client, &chat).await
    };
    let (mut stream, body) = request(&provider).await;
    let has = |body: &Value, name: &str| {
        body["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["function"]["name"] == name)
    };
    assert!(has(&body, "media_setup"));
    let qualified = format!("mcp__{server_id}__{generator}");
    assert!(!has(&body, &qualified));
    reply(
        &mut stream,
        &tool("setup", "media_setup", json!({"kind":kind})),
    )
    .await;
    let offer = bounded(async {
        loop {
            let ServerResult::MailboxSummary(m) = ask(&mut client, poll()).await else {
                panic!("mail")
            };
            if let Some(offer) = m.media_review {
                break offer;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert_eq!(offer.kind, kind);
    let entered = fixture.paths.state.join("entered");
    assert!(!entered.exists());
    let answer = |review| {
        ClientAction::AgentCommand(Box::new(AgentControlRequest {
            id: CommandId::new(),
            session_id: chat.id,
            command: AgentUserCommand::DecideMedia { review, allow },
        }))
    };
    let mut other = Client::connect(&fixture.paths).await.unwrap();
    assert!(other.request(answer(offer.id)).await.is_err());
    assert!(client.request(answer(CommandId::new())).await.is_err());
    if revoke {
        let mut changed = original.settings;
        changed.agents.permissions.shell = false;
        store.update(&original.stamp, changed).unwrap();
    }
    assert!(matches!(
        ask(&mut client, answer(offer.id)).await,
        ServerResult::MediaDecisionRecorded
    ));
    assert!(client.request(answer(offer.id)).await.is_err());
    let installed = allow && !revoke;
    if installed {
        bounded(async {
            loop {
                let ServerResult::MailboxSummary(m) = ask(&mut client, poll()).await else {
                    panic!("mail")
                };
                if let Some(p) = m.media_progress
                    && p.total == Some(10)
                {
                    assert_eq!(p.downloaded, 5);
                    assert!(m.media_review.is_none());
                    break;
                }
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert_eq!(fs::read_to_string(&entered).unwrap(), kind.name());
        assert!(store.load().unwrap().settings.mcp.servers.is_empty());
        fs::write(fixture.paths.state.join("complete"), "").unwrap();
    }
    let (mut stream, body) = request(&provider).await;
    assert_eq!(
        has(&body, &qualified),
        installed,
        "{}",
        body["messages"].as_array().unwrap().last().unwrap()
    );
    assert_eq!(entered.exists(), installed);
    assert_eq!(
        store
            .load()
            .unwrap()
            .settings
            .mcp
            .servers
            .contains_key(&server_id),
        installed
    );
    reply(
        &mut stream,
        &(delta(json!({"content":"Done."}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    assert!(
        matches!(ask(&mut client,poll()).await,ServerResult::MailboxSummary(m) if m.media_review.is_none() && m.media_progress.is_none())
    );
    drop(owner);
    drop(other);
    drop(client);
    daemon.stop().await;
}

#[tokio::test]
async fn local_setup_waits_for_the_terminal_then_advertises_both_generators() {
    for kind in [MediaKind::Image, MediaKind::Music] {
        flow(kind, true, false, false).await;
    }
}
#[tokio::test]
async fn declining_or_revoking_permissions_cannot_install() {
    flow(MediaKind::Image, false, false, false).await;
    flow(MediaKind::Music, true, true, false).await;
}

#[tokio::test]
async fn the_first_prompt_can_offer_setup_before_the_new_chat_has_a_mailbox_poll() {
    flow(MediaKind::Image, true, false, true).await;
    flow(MediaKind::Music, false, false, true).await;
}
