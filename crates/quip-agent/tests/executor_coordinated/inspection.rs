use super::*;
use quip_agent::redact::SecretRedactor;

/// Even a coordinator willing to resolve any ID must only see permitted lookups.
#[derive(Default)]
struct Lookup {
    secrets: Arc<SecretRedactor>,
    calls: Mutex<Vec<AgentId>>,
}

impl CoordinatedTools for Lookup {
    fn child_history(
        &self,
        id: AgentId,
        secrets: Option<Arc<SecretRedactor>>,
    ) -> JournalFuture<'_, Option<(Branch, Value)>> {
        assert!(Arc::ptr_eq(&self.secrets, &secrets.unwrap()));
        self.calls.lock().unwrap().push(id);
        Box::pin(async move {
            let branch = Branch {
                id: BranchId::new(),
                session_id: id,
                head: None,
                context_revision: 0,
            };
            Ok(Some((branch, json!({"agent_id":id, "state":"pending"}))))
        })
    }

    fn call<'a>(
        &'a self,
        _: RunLease,
        _: ToolInvocationId,
        _: CoordinatedCall,
        _: &'a Cancellation,
    ) -> CoordinatedFuture<'a> {
        panic!("unexpected coordination call")
    }
}

fn offers_target(request: &Value) -> bool {
    let history = request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["function"]["name"] == "read_history")
        .expect("own history is still available");
    history["function"]["parameters"]["properties"]
        .get("agent_id")
        .is_some()
}

#[tokio::test]
async fn child_history_rechecks_the_channel_selection_without_blocking_own_history() {
    for (private, exclude) in [
        (false, None),
        (true, None),
        (false, Some("agent_list")),
        (false, Some("agent_result")),
    ] {
        let id = AgentId::new();
        let server = FakeServer::start(vec![
            tool_reply("child", "read_history", json!({"agent_id":id})),
            tool_reply("own", "read_history", json!({"role":"user"})),
            answer("Done."),
        ])
        .await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        let lookup = Arc::new(Lookup::default());
        fixture.executor.coordinated = Some(lookup.clone());
        fixture.executor.secrets = Some(lookup.secrets.clone());
        fixture.executor.private = private;
        if let Some(channel) = exclude {
            // Withdraw the selected channel after the model has seen the schema.
            // A chat that can spawn always retains both channels.
            // Exercise both the pre-start check and the worker's final check.
            let boundary: fn(&Command) -> bool = if channel == "agent_list" {
                |command| matches!(command, Command::PrepareTool { .. })
            } else {
                |command| matches!(command, Command::StartTool { .. })
            };
            let withdrawn = Arc::new(AtomicBool::new(false));
            let flag = withdrawn.clone();
            fixture.journal.after_command.lock().unwrap().push_back((
                boundary,
                Box::new(move |_| flag.store(true, Ordering::SeqCst)),
            ));
            fixture.executor.tool_settings = Some(Arc::new(move || {
                let mut settings = ToolSettings::default();
                if withdrawn.load(Ordering::SeqCst) {
                    settings.exclude = vec!["agent_spawn".into(), channel.into()];
                }
                settings
            }));
        }
        assert_eq!(
            fixture
                .executor
                .execute(fixture.run.lease(), Cancellation::new())
                .await
                .unwrap(),
            TurnOutcome::Completed
        );
        let requests = server.finish().await;
        let allowed = !private && exclude.is_none();
        assert_eq!(offers_target(&requests[0]), !private);
        assert_eq!(offers_target(&requests[1]), allowed);
        let tools = fixture.tools();
        let outcome = |key: &str| {
            tools
                .iter()
                .find(|tool| tool.arguments.get(key).is_some())
                .unwrap()
                .outcome
                .as_ref()
                .unwrap()
        };
        let targeted = outcome("agent_id");
        if allowed {
            assert_eq!(*lookup.calls.lock().unwrap(), [id]);
            assert!(!targeted.is_error);
            assert!(tool_contents(&requests[1])[0].contains(&id.to_string()));
        } else {
            assert!(lookup.calls.lock().unwrap().is_empty());
            assert!(targeted.is_error && targeted.not_started(), "{targeted:?}");
            if let Some(channel) = exclude {
                assert_eq!(
                    targeted.structured_content["tool_selection_denied"]["tool"],
                    channel
                );
            }
        }
        assert!(!outcome("role").is_error);
        assert!(tool_contents(&requests[2])[1].contains("Write a file, read it, and report."));
    }
}
