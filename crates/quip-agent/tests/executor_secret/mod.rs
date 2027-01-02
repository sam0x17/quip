use super::*;
use quip_agent::executor::{
    Ceiling, CoordinatedCall, CoordinatedFuture, CoordinatedTools, FreshCall, SecretGeneration,
    SecretResult, SecretService, SecretSnapshot,
};
use quip_agent::{redact::SecretRedactor, secrets::active::Vault};
use quip_store::{SecretParticipant, SecretScope};
use quip_types::secret_use::{
    ASK, CAPTURE, CLEAR, Call, PROTECTED, REQUEST, RUN, Reference, SHARE, Status, WAIT, WaitStage,
};
use std::{future::Future, pin::Pin};

const PASSED: SecretResult = SecretResult::Claimed(Status::Passed);

#[derive(Clone)]
struct Service {
    native: bool,
    ask_until: usize,
    deny_after: usize,
    snapshots: Arc<AtomicUsize>,
    journal: Arc<MemoryJournal>,
    sent: Arc<Mutex<Vec<String>>>,
    outcome: SecretResult,
    vault: Option<Arc<Vault<Reference>>>,
}

impl CoordinatedTools for Service {
    fn secret_service(&self) -> Option<&dyn SecretService> {
        Some(self)
    }

    fn call<'a>(
        &'a self,
        _: RunLease,
        _: ToolInvocationId,
        _: CoordinatedCall,
        _: &'a Cancellation,
    ) -> CoordinatedFuture<'a> {
        panic!("unexpected generic dispatch")
    }
}

impl SecretService for Service {
    fn native_only(&self) -> bool {
        self.native
    }

    fn snapshot(&self, caller: SecretParticipant, branch: BranchId) -> SecretSnapshot<'_> {
        let index = self.snapshots.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if index >= self.deny_after {
                return None;
            }
            let scope = self
                .journal
                .store
                .lock()
                .unwrap()
                .secret_scope(caller, &ToolSettings::default())
                .ok()?;
            assert_eq!(scope.branch_id(), branch);
            Some(Box::new(Generation(self.clone(), scope)) as Box<dyn SecretGeneration>)
        })
    }
}

struct Generation(Service, SecretScope);

impl SecretGeneration for Generation {
    fn accepts_ask(&self) -> bool {
        self.1.allows(ASK) && self.0.snapshots.load(Ordering::SeqCst) <= self.0.ask_until
    }

    fn dispatch(
        self: Box<Self>,
        proof: FreshCall,
        cancellation: Cancellation,
    ) -> Pin<Box<dyn Future<Output = SecretResult> + Send>> {
        Box::pin(async move {
            let (branch, node) = proof.origin();
            let invocation = proof.invocation(None);
            let call_id = invocation.call_id.to_owned();
            let store = self.0.journal.store.lock().unwrap();
            assert_eq!(store.get_branch(branch).unwrap().head, Some(node));
            match invocation.call {
                Call::Request(_) => assert_eq!(invocation.call.arguments(), arguments()),
                Call::Wait(wait) => {
                    assert_eq!(invocation.call.arguments(), wait_arguments(wait.stage));
                }
                Call::Handoff(handoff) => {
                    assert_ne!(handoff.peer(), invocation.caller.session);
                    assert!(invocation.relative.is_none());
                    assert!(
                        store
                            .secret_process_facts(proof.invocation(None), &ToolSettings::default())
                            .is_err()
                    );
                }
                Call::Share(_) => panic!("unexpected share"),
                Call::Ask | Call::Capture(_) | Call::Run(_) | Call::Clear(_) => {
                    assert!(proof.context().cwd.is_absolute());
                    assert!(invocation.relative.is_none());
                    assert!(
                        store
                            .secret_process_facts(proof.invocation(None), &ToolSettings::default())
                            .is_err()
                    );
                    let disabled = ToolSettings {
                        exclude: vec!["bash".into()],
                        ..Default::default()
                    };
                    assert_eq!(
                        store
                            .secret_facts(proof.invocation(None), &disabled)
                            .is_ok(),
                        matches!(invocation.call, Call::Ask | Call::Clear(_))
                    );
                }
            }
            let facts = store
                .secret_facts(invocation, &ToolSettings::default())
                .unwrap();
            if !facts.matches_scope(&self.1) || cancellation.is_cancelled() {
                return SecretResult::Withdrawn;
            }
            if let Some(vault) = &self.0.vault {
                match (proof.invocation(None).call, self.0.outcome) {
                    (Call::Ask, SecretResult::Entered(id))
                    | (Call::Capture(_), SecretResult::Captured(id)) => {
                        vault
                            .insert_bytes(
                                Reference::new(id, std::num::NonZeroU64::MIN),
                                b"synthetic-private-data",
                            )
                            .unwrap();
                    }
                    (Call::Clear(clear), SecretResult::Cleared) => {
                        assert!(vault.clear(&clear.reference));
                    }
                    _ => {}
                }
            }
            self.0.sent.lock().unwrap().push(call_id);
            self.0.outcome
        })
    }
}

fn arguments() -> Value {
    json!({"action":{"operation":"latest_workflow_run","repository":{"owner":"test","name":"demo"}}})
}

fn ask() -> Reply {
    tool_reply("ask", ASK, json!({}))
}

fn request() -> Reply {
    tool_reply("repeated", REQUEST, arguments())
}

fn wait_arguments(stage: WaitStage) -> Value {
    json!({
        "reference":"{{SECRET_ID=018ef785-bbf1-7a01-8f43-cc4c7c3043a0-1}}",
        "peer":"018ef785-bbf1-7a01-8f43-cc4c7c3043a1",
        "stage":stage
    })
}

fn wait(stage: WaitStage) -> Reply {
    tool_reply("wait", WAIT, wait_arguments(stage))
}

fn handoff_arguments(sending: bool) -> Value {
    let mut args = wait_arguments(WaitStage::Offer);
    if sending {
        args["stage"] = json!("send");
    } else {
        args["stage"] = json!("receive");
        args.as_object_mut().unwrap().remove("reference");
    }
    args
}

fn handoff(sending: bool) -> Reply {
    tool_reply("handoff", WAIT, handoff_arguments(sending))
}

fn interactive(server: &FakeServer, outcome: SecretResult) -> (Fixture, Service) {
    let mut fixture = Fixture::new(server.endpoint.clone());
    let service = Service {
        native: false,
        ask_until: usize::MAX,
        deny_after: usize::MAX,
        snapshots: Arc::default(),
        journal: fixture.journal.clone(),
        sent: Arc::default(),
        vault: None,
        outcome,
    };
    fixture.executor.coordinated = Some(Arc::new(service.clone()));
    fixture.executor.permission_ceiling = Some(Arc::new(|| Ceiling::Ready(AgentPermissions::FULL)));
    fixture.executor.tool_settings = Some(Arc::new(ToolSettings::default));
    (fixture, service)
}

async fn run(fixture: &Fixture) -> TurnOutcome {
    tokio::time::timeout(
        Duration::from_secs(10),
        fixture
            .executor
            .execute(fixture.saved_run().lease(), Cancellation::new()),
    )
    .await
    .unwrap()
    .unwrap()
}

#[tokio::test]
async fn each_fresh_generation_uses_its_own_call_and_started_receipt() {
    let server = FakeServer::start(vec![request(), request(), answer("done")]).await;
    let (fixture, service) = interactive(&server, PASSED);
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    let requests = server.finish_payloads(false).await;
    assert_eq!(requests.len(), 3);
    for name in PROTECTED {
        assert!(
            requests[0]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["function"]["name"] == name)
        );
        assert_eq!(
            quip_agent::executor::tool_effect(name),
            EffectKind::Mutating
        );
    }
    assert!(
        requests[1]["messages"]
            .to_string()
            .contains("Latest GitHub Actions run passed.")
    );
    let ids = service.sent.lock().unwrap();
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);
    assert!(ids.iter().all(|id| id.starts_with("call_")));
    for tool in fixture.tools() {
        assert_eq!(tool.state, ToolState::Settled);
        assert!(ids.contains(&tool.call_id));
    }
}

fn synthetic_label() -> Reference {
    Reference::new(CommandId::new(), std::num::NonZeroU64::MIN)
}

#[tokio::test]
async fn native_secret_calls_return_only_public_labels_or_fixed_status() {
    let id = CommandId::new();
    let reference = Reference::new(id, std::num::NonZeroU64::MIN);
    for (name, args, required, result, expected) in [
        (
            ASK,
            json!({}),
            json!([]),
            SecretResult::Entered(id),
            reference.label(),
        ),
        (
            CAPTURE,
            json!({"command":"generate"}),
            json!(["command"]),
            SecretResult::Captured(id),
            reference.label(),
        ),
        (
            RUN,
            json!({"command":"consume","stdin":reference}),
            json!(["command", "stdin"]),
            SecretResult::Executed,
            "Command succeeded. Output withheld.",
        ),
        (
            CLEAR,
            json!({"reference":reference}),
            json!(["reference"]),
            SecretResult::Cleared,
            "Secret cleared.",
        ),
    ] {
        let server = FakeServer::start(vec![
            tool_reply("native", name, args.clone()),
            answer("done"),
        ])
        .await;
        let (mut fixture, mut service) = interactive(&server, result);
        let vault = Arc::new(Vault::default());
        if matches!(name, RUN | CLEAR) {
            vault
                .insert_bytes(reference.clone(), b"synthetic-private-data")
                .unwrap();
        }
        service.vault = Some(vault.clone());
        fixture.executor.coordinated = Some(Arc::new(service.clone()));
        fixture.executor.secrets = Some(Arc::new(
            SecretRedactor::default().with_active(vault.filter()),
        ));
        assert_eq!(run(&fixture).await, TurnOutcome::Completed);
        assert_eq!(vault.filter().is_empty(), name == CLEAR);
        assert_eq!(service.sent.lock().unwrap().len(), 1);
        let tools = fixture.tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].state, ToolState::Settled);
        assert_eq!(tools[0].arguments, args);
        let saved = tools[0].outcome.as_ref().unwrap();
        assert!(!saved.is_error);
        assert_eq!(saved.content, [ContentBlock::text(expected)]);
        let requests = server.finish_payloads(false).await;
        let params = &requests[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["function"]["name"] == name)
            .unwrap()["function"]["parameters"];
        assert_eq!(params["additionalProperties"], false);
        assert_eq!(params["required"], required);
        assert_eq!(
            params["properties"].as_object().unwrap().len(),
            args.as_object().unwrap().len()
        );
        assert!(requests[1]["messages"].to_string().contains(expected));
        assert!(
            !requests
                .iter()
                .any(|r| r.to_string().contains("synthetic-private-data"))
        );
        let saved = project_native(&fixture.history()).unwrap();
        assert!(saved.system.tools.iter().all(|tool| tool.name != ASK));
    }
}

#[tokio::test]
async fn redacted_ask_is_never_offered_or_started_but_request_still_runs() {
    let mut server = FakeServer::start(vec![
        local_count(2_000, 262_144),
        ask(),
        local_count(2_100, 262_144),
        request(),
        local_count(2_200, 262_144),
        answer("done"),
    ])
    .await;
    server.endpoint = server
        .endpoint
        .clone()
        .with_tokenizer_endpoint(&format!("http://{}/tokenize", server.address))
        .unwrap();
    let (mut fixture, service) = interactive(&server, PASSED);
    let vault = Vault::default();
    vault
        .insert_bytes(synthetic_label(), b"foreground")
        .unwrap();
    fixture.executor.secrets = Some(Arc::new(
        SecretRedactor::default().with_active(vault.filter()),
    ));
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    let tools = fixture.tools();
    assert_eq!(tools.len(), 2);
    let withheld = tools.iter().find(|tool| tool.name == ASK).unwrap();
    assert!(withheld.outcome.as_ref().unwrap().not_started());
    let authorized = tools.iter().find(|tool| tool.name == REQUEST).unwrap();
    assert!(!authorized.outcome.as_ref().unwrap().is_error);
    assert_eq!(
        service.sent.lock().unwrap().as_slice(),
        std::slice::from_ref(&authorized.call_id)
    );
    assert_eq!(fixture.journal.starts.load(Ordering::SeqCst), 1);
    let requests = server.finish_payloads(false).await;
    assert_eq!(requests.len(), 6);
    for (index, request) in requests.iter().enumerate() {
        assert_eq!(
            request.get("add_generation_prompt").is_some(),
            index % 2 == 0
        );
        let tools = request["tools"].as_array().unwrap();
        let shell = tools
            .iter()
            .find(|t| t["function"]["name"] == "bash")
            .unwrap();
        assert!(
            shell["function"]["description"]
                .as_str()
                .unwrap()
                .contains("<redacted>")
        );
        assert!(!request["tools"].to_string().contains("foreground"));
        for name in PROTECTED {
            assert_eq!(
                tools.iter().any(|t| t["function"]["name"] == name),
                name != ASK
            );
        }
    }
}

#[tokio::test]
async fn active_schema_filter_omits_only_changed_tools_and_lost_shell_dependents() {
    for (value, omitted, shell) in [
        (ASK, &[ASK][..], true),
        ("stage", &[WAIT], true),
        ("authorized command handoff", &[WAIT], true),
        ("latest_workflow_run", &[REQUEST, SHARE], true),
        ("16384", &[RUN], true),
        ("separate user approval", &[RUN], true),
        ("1800", &[CAPTURE, RUN], false),
        ("bash", &[CAPTURE, RUN], false),
    ] {
        let server = FakeServer::start(vec![answer("done")]).await;
        let (mut fixture, service) = interactive(&server, PASSED);
        let vault = Vault::default();
        vault
            .insert_bytes(synthetic_label(), value.as_bytes())
            .unwrap();
        fixture.executor.secrets = Some(Arc::new(
            SecretRedactor::default().with_active(vault.filter()),
        ));
        assert_eq!(run(&fixture).await, TurnOutcome::Completed);
        assert_eq!(service.snapshots.load(Ordering::SeqCst), 2);
        let requests = server.finish_payloads(false).await;
        let tools = requests[0]["tools"].as_array().unwrap();
        let offers = |name: &str| tools.iter().any(|t| t["function"]["name"] == name);
        assert!(offers("read"));
        assert_eq!(offers("bash"), shell);
        for name in PROTECTED {
            assert_eq!(offers(name), !omitted.contains(&name), "{value} / {name}");
        }
    }
}

#[tokio::test]
async fn ask_requires_both_foreground_snapshots_and_the_root_tool_selection() {
    for (ask_until, delegated, excluded) in [
        (0, false, false),
        (1, false, false),
        (usize::MAX, true, false),
        (usize::MAX, false, true),
    ] {
        let server = FakeServer::start(vec![ask(), answer("done")]).await;
        let (mut fixture, mut service) =
            interactive(&server, SecretResult::Entered(CommandId::new()));
        service.ask_until = ask_until;
        fixture.executor.coordinated = Some(Arc::new(service.clone()));
        fixture.executor.delegated = delegated;
        if excluded {
            fixture.executor.tool_settings = Some(Arc::new(|| ToolSettings {
                exclude: vec![ASK.into()],
                ..Default::default()
            }));
        }
        assert_eq!(run(&fixture).await, TurnOutcome::Completed);
        assert_eq!(fixture.journal.starts.load(Ordering::SeqCst), 0);
        assert!(fixture.tools()[0].outcome.as_ref().unwrap().not_started());
        assert!(service.sent.lock().unwrap().is_empty());
        for request in server.finish_payloads(false).await {
            let tools = request["tools"].as_array().unwrap();
            assert!(tools.iter().all(|tool| tool["function"]["name"] != ASK));
            if ask_until != 1 {
                assert!(tools.iter().any(|tool| tool["function"]["name"] == REQUEST));
            }
        }
    }
}

#[tokio::test]
async fn disabling_bash_removes_native_commands_and_rejects_invented_calls() {
    rejects_invented_commands(None).await;
}

#[tokio::test]
async fn secret_filter_hiding_bash_rejects_invented_native_commands() {
    // The schema test covers numeric filters. Here a number could also
    // match a generated call ID or reference and block the call early.
    rejects_invented_commands(Some("bash")).await;
}

async fn rejects_invented_commands(hidden_by: Option<&str>) {
    for (name, args) in [
        (CAPTURE, json!({"command":"generate"})),
        (RUN, json!({"command":"consume","stdin":synthetic_label()})),
    ] {
        let server =
            FakeServer::start(vec![tool_reply("invented", name, args), answer("done")]).await;
        let (mut fixture, service) = interactive(&server, SecretResult::Executed);
        let vault = Vault::default();
        if let Some(value) = hidden_by {
            vault
                .insert_bytes(synthetic_label(), value.as_bytes())
                .unwrap();
            fixture.executor.secrets = Some(Arc::new(
                SecretRedactor::default().with_active(vault.filter()),
            ));
        } else {
            fixture.executor.tool_settings = Some(Arc::new(|| ToolSettings {
                exclude: vec!["bash".into()],
                ..Default::default()
            }));
        }
        assert_eq!(run(&fixture).await, TurnOutcome::Completed);
        assert_eq!(fixture.journal.starts.load(Ordering::SeqCst), 0);
        assert!(fixture.tools()[0].outcome.as_ref().unwrap().not_started());
        assert!(service.sent.lock().unwrap().is_empty());
        for request in server.finish_payloads(false).await {
            let tools = request["tools"].as_array().unwrap();
            let offers = |t: &str| tools.iter().any(|tool| tool["function"]["name"] == t);
            assert!(!offers("bash") && !offers(CAPTURE) && !offers(RUN));
            assert!(offers(CLEAR));
        }
    }
}

#[tokio::test]
async fn each_wait_observes_only_its_requested_stage() {
    for (stage, expected) in [
        (
            WaitStage::Selection,
            "Selection ready for secret_share. Approval is still required.",
        ),
        (
            WaitStage::Offer,
            "Offer ready for secret_request. Approval is still required.",
        ),
        (
            WaitStage::Released,
            "Offer closed. This does not confirm the result.",
        ),
    ] {
        let server = FakeServer::start(vec![wait(stage), answer("done")]).await;
        let (fixture, service) = interactive(&server, SecretResult::Ready(stage));
        assert_eq!(run(&fixture).await, TurnOutcome::Completed);
        let tools = fixture.tools();
        assert_eq!(tools.len(), 1);
        let tool = &tools[0];
        assert_eq!(tool.name, WAIT);
        assert_eq!(tool.arguments, wait_arguments(stage));
        assert_eq!(tool.state, ToolState::Settled);
        assert_eq!(
            service.sent.lock().unwrap().as_slice(),
            std::slice::from_ref(&tool.call_id)
        );
        let saved = tool.outcome.as_ref().unwrap();
        assert!(!saved.is_error);
        assert_eq!(saved.content, [ContentBlock::text(expected)]);
        let requests = server.finish_payloads(false).await;
        let params = &requests[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["function"]["name"] == WAIT)
            .unwrap()["function"]["parameters"];
        assert_eq!(params["additionalProperties"], false);
        assert_eq!(params["required"], json!(["peer", "stage"]));
        assert_eq!(params["properties"].as_object().unwrap().len(), 3);
        assert_eq!(
            params["properties"]["stage"]["enum"],
            json!(["selection", "offer", "released", "send", "receive"])
        );
        assert!(requests[1]["messages"].to_string().contains(expected));
    }
}

#[tokio::test]
async fn native_handoff_reports_only_the_requested_public_observation() {
    let id = CommandId::new();
    let generation = std::num::NonZeroU64::MAX;
    let reference = Reference::new(id, generation);
    for (sending, result, expected) in [
        (
            true,
            SecretResult::HandedBack,
            "Handoff closed. This does not confirm command success.",
        ),
        (
            false,
            SecretResult::Received(id, generation),
            reference.label(),
        ),
    ] {
        let server = FakeServer::start(vec![handoff(sending), answer("done")]).await;
        let (fixture, service) = interactive(&server, result);
        assert_eq!(run(&fixture).await, TurnOutcome::Completed);
        assert_eq!(service.sent.lock().unwrap().len(), 1);
        let tools = fixture.tools();
        assert_eq!(tools.len(), 1);
        let tool = &tools[0];
        assert_eq!(tool.name, WAIT);
        assert_eq!(tool.arguments, handoff_arguments(sending));
        assert_eq!(tool.state, ToolState::Settled);
        let saved = tool.outcome.as_ref().unwrap();
        assert!(!saved.is_error);
        assert_eq!(saved.content, [ContentBlock::text(expected)]);
        let requests = server.finish_payloads(false).await;
        assert_eq!(requests.len(), 2);
        assert!(requests[1]["messages"].to_string().contains(expected));
        let params = &requests[0]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["function"]["name"] == WAIT)
            .unwrap()["function"]["parameters"];
        assert_eq!(params["required"], json!(["peer", "stage"]));
        assert_eq!(
            params["oneOf"][0]["properties"]["stage"]["const"],
            "receive"
        );
        assert_eq!(params["oneOf"][0]["not"]["required"], json!(["reference"]));
        assert_eq!(
            params["oneOf"][1]["required"],
            json!(["peer", "stage", "reference"])
        );
    }
}

#[tokio::test]
async fn handoff_never_relays_a_mismatched_label_or_attributes_observation_loss_to_the_user() {
    let id = CommandId::new();
    let generation = std::num::NonZeroU64::MIN;
    let reference = Reference::new(id, generation);
    for (reply, result) in [
        (handoff(true), SecretResult::Received(id, generation)),
        (
            handoff(false),
            SecretResult::Received(CommandId(uuid::Uuid::nil()), generation),
        ),
        (handoff(false), SecretResult::HandedBack),
        (handoff(true), SecretResult::Ready(WaitStage::Released)),
        (handoff(false), SecretResult::Declined),
        (handoff(true), SecretResult::Busy),
        (handoff(false), SecretResult::Unavailable),
        (handoff(false), SecretResult::Withdrawn),
        (
            wait(WaitStage::Offer),
            SecretResult::Received(id, generation),
        ),
    ] {
        let server = FakeServer::start(vec![reply, answer("done")]).await;
        let (fixture, service) = interactive(&server, result);
        assert_eq!(run(&fixture).await, TurnOutcome::Completed);
        assert_eq!(service.sent.lock().unwrap().len(), 1);
        let saved = fixture.tools().pop().unwrap().outcome.unwrap();
        assert!(saved.is_error);
        assert_eq!(
            saved.content,
            [ContentBlock::text(
                "Secret wait ended without confirmation. Do not poll or retry."
            )]
        );
        let requests = server.finish_payloads(false).await;
        assert!(
            !requests[1]["messages"]
                .to_string()
                .contains(reference.label())
        );
    }
}

#[tokio::test]
async fn handoff_requires_the_command_and_sender_tools_to_survive_input_filtering() {
    for (sending, value) in [
        (true, "latest_workflow_run"),
        (true, "16384"),
        (false, "16384"),
        (false, "bash"),
    ] {
        let server = FakeServer::start(vec![handoff(sending), answer("done")]).await;
        let (mut fixture, service) = interactive(&server, SecretResult::HandedBack);
        let vault = Vault::default();
        vault
            .insert_bytes(synthetic_label(), value.as_bytes())
            .unwrap();
        fixture.executor.secrets = Some(Arc::new(
            SecretRedactor::default().with_active(vault.filter()),
        ));
        assert_eq!(run(&fixture).await, TurnOutcome::Completed);
        assert_eq!(fixture.journal.starts.load(Ordering::SeqCst), 0);
        assert!(fixture.tools()[0].outcome.as_ref().unwrap().not_started());
        assert!(service.sent.lock().unwrap().is_empty());
        let requests = server.finish_payloads(false).await;
        let tools = requests[0]["tools"].as_array().unwrap();
        assert!(tools.iter().any(|t| t["function"]["name"] == WAIT));
        let missing = if value == "latest_workflow_run" {
            SHARE
        } else {
            RUN
        };
        assert!(tools.iter().all(|t| t["function"]["name"] != missing));
    }
}

#[tokio::test]
async fn a_missing_or_mismatched_wait_signal_never_implies_a_user_decision() {
    for outcome in [
        SecretResult::Ready(WaitStage::Selection),
        SecretResult::Ready(WaitStage::Released),
        SecretResult::Withdrawn,
        SecretResult::Declined,
        SecretResult::Busy,
        SecretResult::Unavailable,
    ] {
        let server = FakeServer::start(vec![wait(WaitStage::Offer), answer("done")]).await;
        let (fixture, service) = interactive(&server, outcome);
        assert_eq!(run(&fixture).await, TurnOutcome::Completed);
        assert_eq!(service.sent.lock().unwrap().len(), 1);
        let saved = fixture.tools().pop().unwrap().outcome.unwrap();
        assert!(saved.is_error);
        assert_eq!(
            saved.content,
            [ContentBlock::text(
                "Secret wait ended without confirmation. Do not poll or retry."
            )]
        );
        assert_eq!(server.finish().await.len(), 2);
    }
}

#[tokio::test]
async fn waits_and_claimed_results_are_never_interchangeable() {
    for (reply, result) in [
        (request(), SecretResult::Ready(WaitStage::Offer)),
        (request(), SecretResult::Entered(CommandId::new())),
        (ask(), SecretResult::Captured(CommandId::new())),
        (ask(), SecretResult::Entered(CommandId(uuid::Uuid::nil()))),
        (ask(), PASSED),
        (
            tool_reply("bad", CAPTURE, json!({"command":"generate"})),
            SecretResult::Entered(CommandId::new()),
        ),
        (
            tool_reply("bad", CAPTURE, json!({"command":"generate"})),
            SecretResult::Executed,
        ),
        (
            tool_reply(
                "bad",
                RUN,
                json!({"command":"consume","stdin":synthetic_label()}),
            ),
            SecretResult::Cleared,
        ),
        (
            tool_reply("bad", CLEAR, json!({"reference":synthetic_label()})),
            SecretResult::Captured(CommandId::new()),
        ),
        (wait(WaitStage::Offer), SecretResult::Executed),
        (handoff(true), SecretResult::Executed),
        (handoff(false), PASSED),
        (
            ask(),
            SecretResult::Received(CommandId::new(), std::num::NonZeroU64::MIN),
        ),
        (request(), SecretResult::HandedBack),
        (wait(WaitStage::Offer), PASSED),
        (
            wait(WaitStage::Selection),
            SecretResult::Claimed(Status::Offered),
        ),
    ] {
        let server = FakeServer::start(vec![reply]).await;
        let (fixture, service) = interactive(&server, result);
        assert!(matches!(run(&fixture).await, TurnOutcome::Blocked { .. }));
        assert_eq!(service.sent.lock().unwrap().len(), 1);
        assert_eq!(fixture.tools()[0].state, ToolState::OutcomeUnknown);
        assert_eq!(server.finish().await.len(), 1);
    }
}

#[tokio::test]
async fn a_wait_must_have_been_offered_even_when_the_other_tools_were_present() {
    let server = FakeServer::start(vec![wait(WaitStage::Offer), answer("done")]).await;
    let (mut fixture, service) = interactive(&server, SecretResult::Ready(WaitStage::Offer));
    fixture.executor.tool_settings = Some(Arc::new(|| ToolSettings {
        exclude: vec![WAIT.into()],
        ..Default::default()
    }));
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    assert_eq!(fixture.journal.starts.load(Ordering::SeqCst), 0);
    assert!(fixture.tools()[0].outcome.as_ref().unwrap().not_started());
    assert!(service.sent.lock().unwrap().is_empty());
    for request in server.finish_payloads(false).await {
        let tools = request["tools"].as_array().unwrap();
        let offers = |name: &str| tools.iter().any(|tool| tool["function"]["name"] == name);
        assert!(offers(REQUEST) && offers(SHARE));
        assert!(!offers(WAIT));
    }
}

#[tokio::test]
async fn resumed_pending_or_prepared_call_cannot_start_with_a_new_lease() {
    for (before_prepare, reply) in [
        (true, ask()),
        (false, ask()),
        (true, request()),
        (false, request()),
        (true, wait(WaitStage::Offer)),
        (false, wait(WaitStage::Offer)),
        (true, handoff(true)),
        (false, handoff(false)),
    ] {
        let server = FakeServer::start(vec![reply, answer("done")]).await;
        let (fixture, service) = interactive(&server, PASSED);
        let journal = &fixture.journal;
        if before_prepare {
            journal.pause_before_prepare.store(true, Ordering::SeqCst);
        } else {
            journal.pause_before_start.store(true, Ordering::SeqCst);
        }
        assert!(matches!(run(&fixture).await, TurnOutcome::Paused { .. }));
        assert_eq!(fixture.tools().len(), usize::from(!before_prepare));
        let paused = fixture.saved_run();
        journal
            .store
            .lock()
            .unwrap()
            .execute(
                &CommandRequest::new(Command::ResumeRun {
                    run_id: paused.id,
                    expected_epoch: paused.epoch,
                }),
                1_002,
            )
            .unwrap();
        assert_ne!(fixture.saved_run().epoch, paused.epoch);
        assert_eq!(run(&fixture).await, TurnOutcome::Completed);
        assert!(service.sent.lock().unwrap().is_empty());
        assert_eq!(journal.starts.load(Ordering::SeqCst), 0);
        assert!(fixture.tools()[0].outcome.as_ref().unwrap().not_started());
        assert_eq!(server.finish().await.len(), 2);
    }
}

#[tokio::test]
async fn replayed_append_prepare_or_start_never_reaches_the_service() {
    for (stage, reply) in (0..3).flat_map(|stage| {
        [
            (stage, ask()),
            (stage, request()),
            (stage, wait(WaitStage::Selection)),
            (stage, handoff(true)),
            (stage, handoff(false)),
        ]
    }) {
        let mut responses = vec![reply];
        if stage < 2 {
            responses.push(answer("done"));
        }
        let server = FakeServer::start(responses).await;
        let (fixture, service) = interactive(&server, PASSED);
        let journal = &fixture.journal;
        [
            &journal.replay_next_assistant,
            &journal.replay_next_prepare,
            &journal.replay_next_start,
        ][stage]
            .store(true, Ordering::SeqCst);
        let outcome = run(&fixture).await;
        let tool = fixture.tools().pop().unwrap();
        if stage < 2 {
            assert_eq!(outcome, TurnOutcome::Completed);
            assert!(tool.outcome.unwrap().not_started());
            assert_eq!(journal.starts.load(Ordering::SeqCst), 0);
        } else {
            assert!(matches!(outcome, TurnOutcome::Blocked { .. }));
            assert_eq!(tool.state, ToolState::OutcomeUnknown);
        }
        assert!(service.sent.lock().unwrap().is_empty());
        server.finish().await;
    }
}

#[tokio::test]
async fn review_and_operation_failures_have_distinct_public_results() {
    for (outcome, expected) in [
        (SecretResult::Declined, "Secret use declined. Do not retry."),
        (
            SecretResult::Withdrawn,
            "Secret review is no longer valid. Do not retry.",
        ),
        (
            SecretResult::Busy,
            "Another secret review is pending. Do not poll or retry.",
        ),
        (SecretResult::Unavailable, "Secret operation unavailable."),
        (
            SecretResult::Claimed(Status::Unavailable),
            "Secret operation unavailable.",
        ),
        (
            SecretResult::Claimed(Status::Refused),
            "Secret operation refused. Do not retry.",
        ),
    ] {
        let server = FakeServer::start(vec![request(), answer("done")]).await;
        let (fixture, service) = interactive(&server, outcome);
        assert_eq!(run(&fixture).await, TurnOutcome::Completed);
        assert_eq!(service.sent.lock().unwrap().len(), 1);
        let tools = fixture.tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].state, ToolState::Settled);
        let saved = tools[0].outcome.as_ref().unwrap();
        assert!(saved.is_error);
        assert_eq!(saved.content, [ContentBlock::text(expected)]);
        let requests = server.finish_payloads(false).await;
        assert_eq!(requests.len(), 2);
        assert!(requests[1]["messages"].to_string().contains(expected));
    }
}

#[tokio::test]
async fn an_unconfirmed_send_is_fenced_for_reconciliation() {
    let server = FakeServer::start(vec![request()]).await;
    let (fixture, service) = interactive(&server, SecretResult::Claimed(Status::Uncertain));
    assert!(matches!(run(&fixture).await, TurnOutcome::Blocked { .. }));
    assert_eq!(service.sent.lock().unwrap().len(), 1);
    assert_eq!(fixture.tools()[0].state, ToolState::OutcomeUnknown);
    assert_eq!(server.finish().await.len(), 1);
}

#[tokio::test]
async fn unsupported_or_restricted_clients_never_offer_or_start_a_secret_operation() {
    for scenario in 0..6 {
        let server = FakeServer::start(vec![request(), answer("done")]).await;
        let (mut fixture, service) = interactive(&server, PASSED);
        let executor = &mut fixture.executor;
        match scenario {
            0 => executor.coordinated = None,
            1 => executor.permission_ceiling = None,
            2 => {
                executor.permission_ceiling = Some(Arc::new(|| Ceiling::Limited {
                    permissions: AgentPermissions::FULL,
                    unread: "agents".into(),
                }))
            }
            3 => executor.permissions = Some(AgentPermissions::RESEARCH),
            4 => {
                executor.tool_settings = Some(Arc::new(|| ToolSettings {
                    exclude: vec!["secret_*".into()],
                    ..Default::default()
                }))
            }
            _ => executor.private = true,
        }
        assert_eq!(run(&fixture).await, TurnOutcome::Completed);
        assert_eq!(fixture.journal.starts.load(Ordering::SeqCst), 0);
        assert!(fixture.tools()[0].outcome.as_ref().unwrap().not_started());
        assert!(service.sent.lock().unwrap().is_empty());
        for req in server.finish_payloads(false).await {
            assert!(!req["tools"].to_string().contains("secret_"));
        }
    }
}

#[tokio::test]
async fn the_selected_route_limits_secret_tools_before_counting_and_generation() {
    use quip_models::wire::anthropic::{RefusalFallback, RefusalRoute};

    // The endpoint answers normally. At selection time the executor still
    // has to account for the possible switch to a CLI on refusal.
    struct Gateway;
    impl RefusalFallback for Gateway {
        fn served_before(&self) -> bool {
            false
        }
        fn served(&self) {}
        fn refused(&self, _: &str) -> Option<RefusalRoute> {
            panic!("unexpected refusal")
        }
    }

    for fallback in [false, true] {
        let local = FakeServer::start(Vec::new()).await;
        let (mut fixture, service) = interactive(&local, PASSED);
        if !fallback {
            fixture.executor.tool_settings = Some(Arc::new(|| ToolSettings {
                exclude: vec![SHARE.into()],
                ..Default::default()
            }));
        }
        let api = FakeAnthropic::start().await;
        api.push(counted(1_234));
        api.push(anthropic::text_then_tool_use(
            CLAUDE,
            "toolu_probe",
            REQUEST,
            arguments(),
        ));
        api.push(anthropic::text(CLAUDE, "Done."));
        let mut router = claude_router(&api, CountTokensSupport::Supported);
        if fallback {
            let ModelProvider::Anthropic(provider) = router.provider else {
                unreachable!()
            };
            router.provider = provider.with_fallback(Arc::new(Gateway)).into();
        }
        fixture.executor.inference_router = Some(Arc::new(router));
        assert_eq!(run(&fixture).await, TurnOutcome::Completed);
        assert_eq!(paths(&api), [COUNT, MESSAGES, MESSAGES]);
        for request in api.requests() {
            let body = request.json();
            let tools = body["tools"].as_array().unwrap();
            let offers = |name: &str| tools.iter().any(|tool| tool["name"] == name);
            assert!(offers("read"));
            assert_eq!(offers(REQUEST), !fallback);
            assert!(!offers(SHARE));
            assert_eq!(offers(WAIT), !fallback);
            for name in [ASK, CAPTURE, RUN, CLEAR] {
                assert_eq!(offers(name), !fallback);
            }
        }
        // A model may invent a call that was never offered.
        assert_eq!(
            service.snapshots.load(Ordering::SeqCst),
            if fallback { 0 } else { 4 }
        );
        assert_eq!(
            fixture.journal.starts.load(Ordering::SeqCst),
            usize::from(!fallback)
        );
        assert_eq!(service.sent.lock().unwrap().len(), usize::from(!fallback));
        assert!(local.finish().await.is_empty());
    }
}

#[tokio::test]
async fn direct_responses_keep_only_the_selected_secret_tools() {
    let local = FakeServer::start(Vec::new()).await;
    let (mut fixture, service) = interactive(&local, PASSED);
    fixture.executor.tool_settings = Some(Arc::new(|| ToolSettings {
        exclude: vec![REQUEST.into()],
        ..Default::default()
    }));
    let api = FakeResponses::start().await;
    api.push(responses::text(CODEX, "Done."));
    fixture.executor.inference_router = Some(Arc::new(codex_router(&api)));
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    assert_eq!(api.requests().len(), 1);
    let body = api.requests()[0].json();
    let tools = body["tools"].as_array().unwrap();
    assert!(!tools.iter().any(|tool| tool["name"] == REQUEST));
    assert!(tools.iter().any(|tool| tool["name"] == SHARE));
    assert!(tools.iter().any(|tool| tool["name"] == WAIT));
    assert_eq!(service.snapshots.load(Ordering::SeqCst), 2);
    assert!(service.sent.lock().unwrap().is_empty());
    assert!(local.finish().await.is_empty());
}

#[tokio::test]
async fn no_authority_at_snapshot_removes_protected_tools_from_provider_requests() {
    let server = FakeServer::start(vec![request(), answer("done")]).await;
    let (mut fixture, mut service) = interactive(&server, PASSED);
    service.deny_after = 0;
    fixture.executor.coordinated = Some(Arc::new(service.clone()));
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    assert_eq!(fixture.journal.starts.load(Ordering::SeqCst), 0);
    assert!(service.sent.lock().unwrap().is_empty());
    let requests = server.finish_payloads(false).await;
    assert_eq!(requests.len(), 2);
    for request in requests {
        assert!(!request["tools"].to_string().contains("secret_"));
    }
}

#[tokio::test]
async fn fixed_counts_follow_the_review_snapshot_and_cache_only_the_offered_catalog() {
    use quip_agent::{
        compaction::SYSTEM_COUNT_USER_MESSAGE,
        executor::{SystemCount, measure_system_costs},
    };

    // Denied from the start, or revoked during the first fixed count.
    // A changed catalog must miss the previous catalog's cache entry.
    for deny_after in [0, 1] {
        let mut replies = Vec::new();
        if deny_after == 1 {
            replies.push(local_count(8_000, 262_144));
        }
        replies.extend([
            local_count(7_000, 262_144),
            local_count(7_100, 262_144),
            answer("done"),
            local_count(7_000, 262_144),
        ]);
        let mut server = FakeServer::start(replies).await;
        server.endpoint = server
            .endpoint
            .clone()
            .with_tokenizer_endpoint(&format!("http://{}/tokenize", server.address))
            .unwrap();
        let (mut fixture, mut service) = interactive(&server, PASSED);
        service.deny_after = deny_after;
        fixture.executor.coordinated = Some(Arc::new(service.clone()));
        fixture.append(NodePayload::SystemPatch(SystemPatch {
            sections: vec![(
                "project_rules".into(),
                Some("Keep this project rule. ".repeat(8_192).into()),
            )],
            ..SystemPatch::default()
        }));
        assert_eq!(run(&fixture).await, TurnOutcome::Completed);

        // Manual compaction must also omit the saved tools on a cold cache.
        let saved = project_native(&fixture.history()).unwrap();
        assert!(saved.system.tools.iter().any(|tool| tool.name == REQUEST));
        assert!(saved.system.tools.iter().any(|tool| tool.name == WAIT));
        let executor = &fixture.executor;
        let mut costs = ContextCosts::default();
        measure_system_costs(
            &mut costs,
            &saved.system,
            SystemCount {
                cache: &SystemTokenCache::default(),
                provider: &executor.provider,
                model: executor.provider.model(),
                options: &executor.request_options,
                blobs: &executor.blobs,
            },
        )
        .await;
        assert!(costs.system_counted);

        let requests = server.finish_payloads(false).await;
        assert_eq!(requests.len(), deny_after + 4);
        for (index, request) in requests.iter().enumerate() {
            assert_eq!(
                request.get("add_generation_prompt").is_some(),
                index != deny_after + 2
            );
            assert_eq!(
                request["messages"][1]["content"][0]["text"] == SYSTEM_COUNT_USER_MESSAGE,
                index <= deny_after || index == deny_after + 3
            );
            let tools = request["tools"].as_array().unwrap();
            let offers = |name: &str| tools.iter().any(|tool| tool["function"]["name"] == name);
            assert!(offers("read"));
            assert_eq!(offers(REQUEST), index < deny_after);
            assert_eq!(offers(SHARE), index < deny_after);
            assert_eq!(offers(WAIT), index < deny_after);
            for name in [ASK, CAPTURE, RUN, CLEAR] {
                assert_eq!(offers(name), index < deny_after);
            }
        }
        assert!(service.sent.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn a_malformed_request_is_blocked_at_ingress_before_journaling() {
    let mut extra = arguments();
    extra["extra"] = json!("no");
    let server = FakeServer::start(vec![tool_reply("bad", REQUEST, extra)]).await;
    let (fixture, service) = interactive(&server, PASSED);
    assert!(
        matches!(run(&fixture).await, TurnOutcome::Blocked { reason }
        if reason.contains("invalid or ambiguous secret tool arguments"))
    );
    assert!(fixture.tools().is_empty());
    assert_eq!(fixture.journal.starts.load(Ordering::SeqCst), 0);
    assert!(service.sent.lock().unwrap().is_empty());
    assert_eq!(server.finish().await.len(), 1);
}

#[tokio::test]
async fn combined_requests_are_refused_before_start() {
    let calls = [
        (0, WAIT, wait_arguments(WaitStage::Offer)),
        (1, REQUEST, arguments()),
        (2, REQUEST, arguments()),
        (3, ASK, json!({})),
        (4, WAIT, handoff_arguments(true)),
        (5, WAIT, handoff_arguments(false)),
    ]
    .map(|(index, name, args)| {
        json!({
            "index":index,"id":format!("t{index}"),"type":"function",
            "function":{"name":name,"arguments":args.to_string()}
        })
    });
    let combined = Reply {
        bytes: [
            tool_preamble(),
            delta(json!({"tool_calls":calls}), json!("tool_calls")),
            b"data: [DONE]\n\n".to_vec(),
        ]
        .concat(),
        hold_open: false,
        status: 200,
    };
    let server = FakeServer::start(vec![combined, answer("done")]).await;
    let (fixture, service) = interactive(&server, PASSED);
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    assert_eq!(fixture.tools().len(), calls.len());
    assert!(
        fixture
            .tools()
            .iter()
            .all(|t| t.outcome.as_ref().unwrap().not_started())
    );
    assert_eq!(fixture.journal.starts.load(Ordering::SeqCst), 0);
    assert!(service.sent.lock().unwrap().is_empty());
    assert_eq!(server.finish().await.len(), 2);
}

#[tokio::test]
async fn a_restriction_committed_with_start_prevents_the_service_call() {
    for restore in [false, true] {
        let server = FakeServer::start(vec![request(), answer("done")]).await;
        let (fixture, service) = interactive(&server, PASSED);
        let session_id = fixture.run.session_id;
        fixture.journal.after_command.lock().unwrap().push_back((
            |c| matches!(c, Command::StartTool { .. }),
            Box::new(move |store| {
                let denied = ToolFlags {
                    exclude: vec![REQUEST.into()],
                    ..Default::default()
                };
                for flags in std::iter::once(denied).chain(restore.then(ToolFlags::default)) {
                    let expected_revision = store.chat_tool_flags(session_id).unwrap().revision;
                    store
                        .execute(
                            &CommandRequest::new(Command::SetChatTools {
                                session_id,
                                expected_revision,
                                flags,
                            }),
                            1_000,
                        )
                        .unwrap();
                }
            }),
        ));
        assert_eq!(run(&fixture).await, TurnOutcome::Completed);
        assert_eq!(fixture.journal.starts.load(Ordering::SeqCst), 1);
        assert!(fixture.tools()[0].outcome.as_ref().unwrap().is_error);
        assert!(service.sent.lock().unwrap().is_empty());
        assert_eq!(server.finish().await.len(), 2);
    }
}

#[tokio::test]
async fn cancellation_after_start_prevents_the_service_call() {
    let server = FakeServer::start(vec![request()]).await;
    let (fixture, service) = interactive(&server, PASSED);
    let cancel = Cancellation::new();
    *fixture.journal.cancel_after_start.lock().unwrap() = Some(cancel.clone());
    let outcome = fixture
        .executor
        .execute(fixture.run.lease(), cancel)
        .await
        .unwrap();
    assert!(matches!(outcome, TurnOutcome::Paused { .. }));
    assert_eq!(fixture.journal.starts.load(Ordering::SeqCst), 1);
    assert!(fixture.tools()[0].outcome.as_ref().unwrap().is_error);
    assert!(service.sent.lock().unwrap().is_empty());
    assert_eq!(server.finish().await.len(), 1);
}

#[tokio::test]
async fn secret_replacement_at_the_summary_slot_cancels_the_entire_preparation() {
    use quip_agent::{
        bridge::LiveSummarizer,
        compaction::{SummaryFailure, SummaryProvider, SummaryReasoning, SummaryRequest},
    };
    let server = FakeServer::start(vec![]).await;
    let vault = Arc::new(Vault::default());
    let key = synthetic_label();
    vault.insert_bytes(key.clone(), b"initial").unwrap();
    let secrets = SecretRedactor::default().with_active(vault.filter());
    let checked = Arc::new(AtomicUsize::new(0));
    let provider = OpenAiProvider::new(
        server.endpoint.clone(),
        ProviderProfile::qwen_llama_cpp("fixture-qwen"),
        StreamLimits::default(),
    )
    .unwrap()
    .with_llama_slot_dispatch({
        let checked = checked.clone();
        move || {
            let checked = checked.clone();
            let vault = vault.clone();
            let key = key.clone();
            Ok(
                quip_models::LlamaSlot::new(1, 4096, || panic!("stale summary marked sent"))
                    .with_worker_check(async move {
                        checked.fetch_add(1, Ordering::SeqCst);
                        assert!(vault.clear(&key));
                        vault.insert_bytes(key, b"replacement").unwrap();
                        Ok(())
                    }),
            )
        }
    })
    .into();
    let mut summarizer =
        LiveSummarizer::new(&provider, None, &SecurityPreferences::default, &|| false)
            .with_secrets(Some(&secrets));
    let input = SummaryRequest {
        system_prompt: "Summarize.",
        previous_summary: "",
        transcript_segment: "initial and replacement",
        focus: None,
        max_output_tokens: 4096,
        context_window: 65536,
        estimated_input_tokens: TokenEstimate::with_method(42, EstimateMethod::Counter),
        reasoning: SummaryReasoning::Off,
        tools: &[],
    };
    for _ in 0..2 {
        assert!(matches!(
            summarizer.summarize(input).await,
            Err(SummaryFailure::Cancelled)
        ));
    }
    assert_eq!(checked.load(Ordering::SeqCst), 1);
    assert!(server.finish().await.is_empty());
}

#[tokio::test]
async fn native_wait_does_not_grant_share_or_offer_fixture_only_calls() {
    for (reply, hide_share, should_send) in [
        (handoff(true), false, true),
        (handoff(true), true, false),
        (request(), false, false),
        (
            tool_reply("legacy", WAIT, wait_arguments(WaitStage::Offer)),
            false,
            false,
        ),
    ] {
        let server = FakeServer::start(vec![reply, answer("done")]).await;
        let (mut fixture, mut service) = interactive(&server, SecretResult::HandedBack);
        service.native = true;
        fixture.executor.coordinated = Some(Arc::new(service.clone()));
        let vault = Vault::default();
        if hide_share {
            vault
                .insert_bytes(synthetic_label(), b"latest_workflow_run")
                .unwrap();
            fixture.executor.secrets = Some(Arc::new(
                SecretRedactor::default().with_active(vault.filter()),
            ));
        }
        assert_eq!(run(&fixture).await, TurnOutcome::Completed);
        let requests = server.finish_payloads(false).await;
        assert_eq!(service.sent.lock().unwrap().len(), usize::from(should_send));
        assert_eq!(
            fixture.journal.starts.load(Ordering::SeqCst),
            usize::from(should_send)
        );
        for request in requests {
            let tools = request["tools"].as_array().unwrap();
            let get = |name: &str| tools.iter().find(|t| t["function"]["name"] == name);
            assert!(get(REQUEST).is_none() && get(SHARE).is_none());
            let wait = &get(WAIT).unwrap()["function"];
            let expected = if hide_share {
                json!(["receive"])
            } else {
                json!(["send", "receive"])
            };
            assert_eq!(wait["parameters"]["properties"]["stage"]["enum"], expected);
            assert!(!wait.to_string().contains("GitHub"));
        }
    }
}
