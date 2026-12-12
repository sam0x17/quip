//! A custom prompt longer than a journal record holds inline is stored as a
//! blob, sent whole and kept by reference through checkpoints and exports.
//! A run that holds the text writes a lost blob again, and a blob it cannot
//! use blocks the run by section and digest.
use super::*;
use quip_agent::context::CUSTOM_PROMPT_SECTION;
use quip_store::{SessionImportRequest, inspect_session_export};

/// A custom prompt of exactly 1 MiB whose lines all differ, with quotes and
/// multi-byte text.
fn long_prompt() -> String {
    let mut text = String::new();
    let mut line = 0;
    while text.len() < 1024 * 1024 - 64 {
        text.push_str(&format!("Rule {line}: keep the café's \"tests\" green.\n"));
        line += 1;
    }
    text.push_str(&"x".repeat(1024 * 1024 - text.len()));
    text
}

fn custom_sections(history: &[ConversationNode]) -> Vec<Option<&SectionText>> {
    history
        .iter()
        .filter_map(|node| match &node.payload {
            NodePayload::SystemPatch(patch) => Some(&patch.sections),
            _ => None,
        })
        .flatten()
        .filter(|(name, _)| name == CUSTOM_PROMPT_SECTION)
        .map(|(_, text)| text.as_ref())
        .collect()
}

fn system_message(request: &Value) -> &str {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "system")
        .unwrap()["content"]
        .as_str()
        .unwrap()
}

fn files(directory: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .map(|entries| {
            entries
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn backups(fixture: &Fixture) -> Vec<String> {
    files(fixture.root.path())
        .into_iter()
        .filter(|name| name.contains(".pre-v"))
        .collect()
}

async fn execute(fixture: &Fixture) -> TurnOutcome {
    // The daemon gives each run its own section texts.
    let mut executor = fixture.executor.clone();
    executor.section_texts = Default::default();
    tokio::time::timeout(
        Duration::from_secs(10),
        executor.execute(fixture.run.lease(), Cancellation::new()),
    )
    .await
    .unwrap()
    .unwrap()
}

/// Starts a turn in a new chat of the fixture's journal, in its directory.
fn begin_new_chat(fixture: &mut Fixture) {
    let cwd = fixture
        .executor
        .tool_context
        .cwd
        .to_str()
        .unwrap()
        .to_owned();
    let (session_id, branch_id) = (SessionId::new(), BranchId::new());
    let mut store = fixture.journal.store.lock().unwrap();
    store
        .execute(
            &CommandRequest::new(Command::CreateSession {
                id: session_id,
                branch_id,
                parent_id: None,
                cwd,
                name: "Second chat".into(),
                environment: None,
                tools: None,
            }),
            1_010,
        )
        .unwrap();
    let CommandResult::Run(run) = store
        .execute(
            &CommandRequest::new(Command::BeginTurn {
                id: RunId::new(),
                session_id,
                branch_id,
                expected_revision: 0,
                user_node_id: NodeId::new(),
                message: Message::text(Role::User, "Start here."),
                supersede: None,
            }),
            1_011,
        )
        .unwrap()
        .result
    else {
        panic!("expected the new chat's run");
    };
    fixture.run = run;
}

fn resume(fixture: &mut Fixture) {
    let mut store = fixture.journal.store.lock().unwrap();
    let current = store.get_run(fixture.run.id).unwrap();
    let CommandResult::Run(run) = store
        .execute(
            &CommandRequest::new(Command::ResumeRun {
                run_id: current.id,
                expected_epoch: current.epoch,
            }),
            1_002,
        )
        .unwrap()
        .result
    else {
        panic!("resume must return a fresh lease");
    };
    fixture.run = run;
}

#[tokio::test]
async fn a_long_custom_prompt_is_stored_once_as_a_blob_and_sent_whole() {
    let server = FakeServer::start(vec![answer("Ready."), answer("Still ready.")]).await;
    let mut fixture = Fixture::with_storage(server.endpoint.clone(), true, true);
    let prompt = long_prompt();
    fixture.executor.custom_system_prompt = prompt.clone();
    assert!(backups(&fixture).is_empty());
    assert_eq!(execute(&fixture).await, TurnOutcome::Completed);

    // The record holds the reference, and the first such record took the
    // journal's system-blobs step after a backup.
    let history = fixture.history();
    let sections = custom_sections(&history);
    let [Some(SectionText::Blob { blob })] = sections.as_slice() else {
        panic!("expected one blob custom prompt, got {sections:?}");
    };
    let blob = blob.clone();
    assert_eq!(blob.byte_length, prompt.len() as u64);
    assert_eq!(blob.media_type, SECTION_MEDIA_TYPE);
    let patch = history
        .iter()
        .find(|node| matches!(&node.payload, NodePayload::SystemPatch(patch) if !patch.sections.is_empty()))
        .unwrap();
    assert!(serde_json::to_vec(&patch.payload).unwrap().len() < MAX_INLINE_SECTION_BYTES);
    assert_eq!(backups(&fixture).len(), 1);
    let blob_files = files(&fixture.root.path().join("blobs"));

    // An unchanged prompt writes no patch and no blob.
    skill_execution::begin_followup(&mut fixture, "Continue.");
    assert_eq!(execute(&fixture).await, TurnOutcome::Completed);
    let history = fixture.history();
    assert_eq!(custom_sections(&history).len(), 1);
    assert_eq!(files(&fixture.root.path().join("blobs")), blob_files);
    assert_eq!(backups(&fixture).len(), 1);

    let requests = server.finish().await;
    assert_eq!(requests.len(), 2);
    let sent = system_message(&requests[0]);
    assert!(sent.ends_with(&format!("\n\n{prompt}")), "{}", &sent[..200]);
    assert_eq!(sent.matches("Rule 0:").count(), 1);
    assert_eq!(system_message(&requests[1]), sent);

    // A compaction checkpoint keeps the reference, and the journal replays
    // to the same bytes after a restart.
    let projection = project_native(&history).unwrap();
    let checkpoint = projection.system.checkpoint();
    assert_eq!(
        checkpoint
            .sections
            .iter()
            .find(|(name, _)| name == CUSTOM_PROMPT_SECTION)
            .and_then(|(_, text)| text.as_ref()?.blob()),
        Some(&blob)
    );
    {
        let mut store = fixture.journal.store.lock().unwrap();
        let branch = store.get_branch(fixture.run.branch_id).unwrap();
        store
            .execute(
                &CommandRequest::new(Command::AppendNode {
                    session_id: fixture.run.session_id,
                    branch_id: branch.id,
                    expected_revision: branch.context_revision,
                    id: NodeId::new(),
                    payload: NodePayload::Compaction {
                        summary: "The user asked twice; Quip was ready.".into(),
                        first_kept: None,
                        source_revision: branch.context_revision,
                        system_checkpoint: checkpoint,
                        controller_notes: None,
                    },
                    lease: None,
                    consume_mail: None,
                }),
                1_003,
            )
            .unwrap();
    }
    let reopened = Store::open(fixture.root.path().join("sessions.sqlite3")).unwrap();
    let mut nodes = reopened
        .read_branch(fixture.run.branch_id, None, 100)
        .unwrap();
    nodes.reverse();
    let replayed = project_native(&nodes).unwrap();
    assert!(matches!(
        nodes.last().map(|node| &node.payload),
        Some(NodePayload::Compaction { .. })
    ));
    assert_eq!(replayed.system, projection.system);
    let blobs = BlobStore::open(fixture.root.path().join("blobs")).unwrap();
    assert_eq!(replayed.system.render_prompt(&blobs).unwrap(), sent);

    // The HTML export shows the prompt's text, which no record holds.
    let mut page = Vec::new();
    reopened
        .export_session_html(fixture.run.session_id, &blobs, &mut page, 1_004)
        .unwrap();
    let page = String::from_utf8(page).unwrap();
    assert!(page.contains("Rule 0: keep the café"));
    assert!(page.contains("Rule 20000: keep the café"));
}

#[tokio::test]
async fn an_exported_chat_with_a_long_prompt_imports_and_takes_the_local_prompt() {
    let server = FakeServer::start(vec![answer("Ready."), answer("Imported and ready.")]).await;
    let mut fixture = Fixture::with_storage(server.endpoint.clone(), true, true);
    let exported_prompt = long_prompt();
    fixture.executor.custom_system_prompt = exported_prompt.clone();
    assert_eq!(execute(&fixture).await, TurnOutcome::Completed);

    let blobs = fixture.executor.blobs.clone();
    // The imported chat runs in the fixture's directory.
    let cwd = fixture
        .executor
        .tool_context
        .cwd
        .to_str()
        .unwrap()
        .to_owned();
    let imported = {
        let mut store = fixture.journal.store.lock().unwrap();
        let mut bytes = Vec::new();
        store
            .export_session_jsonl(fixture.run.session_id, &blobs, &mut bytes, 1_001)
            .unwrap();
        // The export keeps the reference as provenance.
        assert!(String::from_utf8_lossy(&bytes).contains("\"blob\""));
        let inspected = inspect_session_export(bytes.as_slice()).unwrap();
        let (session, _) = store
            .import_session_export(
                bytes.as_slice(),
                &blobs,
                SessionImportRequest {
                    export: &inspected,
                    cwd: &cwd,
                    environment: EnvironmentId::new(),
                },
                1_002,
            )
            .unwrap();
        session
    };
    // Each import replaces the system records, so the imported chat holds
    // no prompt until its first turn applies this daemon's.
    let local_prompt = long_prompt().replace("green", "clean");
    fixture.executor.custom_system_prompt = local_prompt.clone();
    {
        let mut store = fixture.journal.store.lock().unwrap();
        let branch = store.get_branch(imported.active_branch).unwrap();
        let mut nodes = store.read_branch(branch.id, None, 100).unwrap();
        nodes.reverse();
        assert!(custom_sections(&nodes).is_empty());
        let CommandResult::Run(run) = store
            .execute(
                &CommandRequest::new(Command::BeginTurn {
                    id: RunId::new(),
                    session_id: imported.id,
                    branch_id: branch.id,
                    expected_revision: branch.context_revision,
                    user_node_id: NodeId::new(),
                    message: Message::text(Role::User, "Continue here."),
                    supersede: None,
                }),
                1_003,
            )
            .unwrap()
            .result
        else {
            panic!("expected the imported chat's run");
        };
        fixture.run = run;
    }
    assert_eq!(execute(&fixture).await, TurnOutcome::Completed);
    let history = fixture.history();
    let sections = custom_sections(&history);
    let [Some(SectionText::Blob { blob })] = sections.as_slice() else {
        panic!("expected the local prompt as a blob, got {sections:?}");
    };
    assert_eq!(blob.byte_length, local_prompt.len() as u64);
    let requests = server.finish().await;
    assert!(system_message(&requests[1]).ends_with(&format!("\n\n{local_prompt}")));
    assert!(!system_message(&requests[1]).contains("green"));
}

#[tokio::test]
async fn a_lost_prompt_blob_is_written_again_by_a_run_with_the_same_prompt() {
    let server = FakeServer::start(vec![
        answer("Ready."),
        answer("Ready again."),
        answer("Changed."),
    ])
    .await;
    let mut fixture = Fixture::with_storage(server.endpoint.clone(), true, true);
    let prompt = long_prompt();
    fixture.executor.custom_system_prompt = prompt.clone();
    assert_eq!(execute(&fixture).await, TurnOutcome::Completed);
    let blob = custom_sections(&fixture.history())[0]
        .and_then(SectionText::blob)
        .unwrap()
        .clone();
    let file = fixture.root.path().join("blobs").join(&blob.sha256);
    std::fs::remove_file(&file).unwrap();

    // The section's text cannot be read, so it matches no prompt, and the
    // run that holds the prompt stores it again under the same reference.
    skill_execution::begin_followup(&mut fixture, "Continue.");
    assert_eq!(execute(&fixture).await, TurnOutcome::Completed);
    assert_eq!(std::fs::read(&file).unwrap(), prompt.as_bytes());
    let stored = SectionText::Blob { blob: blob.clone() };
    assert_eq!(
        custom_sections(&fixture.history()),
        [Some(&stored), Some(&stored)]
    );

    // A new prompt replaces a lost section without reading or writing it.
    std::fs::remove_file(&file).unwrap();
    fixture.executor.custom_system_prompt = "Keep edits small.".into();
    skill_execution::begin_followup(&mut fixture, "Once more.");
    assert_eq!(execute(&fixture).await, TurnOutcome::Completed);
    assert!(!file.exists());
    let requests = server.finish().await;
    assert_eq!(requests.len(), 3);
    assert_eq!(system_message(&requests[1]), system_message(&requests[0]));
    assert!(system_message(&requests[1]).ends_with(&format!("\n\n{prompt}")));
    assert!(system_message(&requests[2]).ends_with("\n\nKeep edits small."));
}

#[tokio::test]
async fn a_corrupt_prompt_blob_blocks_each_chat_that_sends_it_until_it_is_removed() {
    let server = FakeServer::start(vec![
        answer("Ready."),
        answer("The new chat is ready."),
        answer("The first chat is ready."),
    ])
    .await;
    let mut fixture = Fixture::with_storage(server.endpoint.clone(), true, true);
    let prompt = long_prompt();
    fixture.executor.custom_system_prompt = prompt.clone();
    assert_eq!(execute(&fixture).await, TurnOutcome::Completed);
    let sha256 = custom_sections(&fixture.history())[0]
        .and_then(SectionText::blob)
        .unwrap()
        .sha256
        .clone();
    let file = fixture.root.path().join("blobs").join(&sha256);
    // One byte changed in place keeps the file's length and mode.
    let mut damaged = std::fs::read(&file).unwrap();
    damaged[1_000] ^= 1;
    std::fs::write(&file, &damaged).unwrap();
    let blocked = TurnOutcome::Blocked {
        reason: format!("system section custom_prompt is unavailable (blob {sha256} corrupt)"),
    };

    skill_execution::begin_followup(&mut fixture, "Continue.");
    assert_eq!(execute(&fixture).await, blocked);
    let first = fixture.run.clone();
    // A new chat with the same prompt stores the same blob, which the
    // store verifies and never overwrites: it blocks by name too, rather
    // than end the run with the store's error.
    begin_new_chat(&mut fixture);
    assert_eq!(execute(&fixture).await, blocked);
    assert!(custom_sections(&fixture.history()).is_empty());
    assert_eq!(std::fs::read(&file).unwrap(), damaged);

    // Once the damaged file is removed, the next run writes it again, and
    // the first chat reads it with no new record.
    std::fs::remove_file(&file).unwrap();
    resume(&mut fixture);
    assert_eq!(execute(&fixture).await, TurnOutcome::Completed);
    assert_eq!(std::fs::read(&file).unwrap(), prompt.as_bytes());
    fixture.run = first;
    resume(&mut fixture);
    assert_eq!(execute(&fixture).await, TurnOutcome::Completed);
    assert_eq!(custom_sections(&fixture.history()).len(), 1);
    let requests = server.finish().await;
    assert_eq!(requests.len(), 3);
    for request in &requests {
        assert!(system_message(request).ends_with(&format!("\n\n{prompt}")));
    }
}

#[tokio::test]
async fn a_restored_prompt_blob_that_is_not_private_blocks_with_the_reason() {
    let server = FakeServer::start(vec![answer("Ready."), answer("Ready again.")]).await;
    let mut fixture = Fixture::with_storage(server.endpoint.clone(), true, true);
    fixture.executor.custom_system_prompt = long_prompt();
    assert_eq!(execute(&fixture).await, TurnOutcome::Completed);
    let sha256 = custom_sections(&fixture.history())[0]
        .and_then(SectionText::blob)
        .unwrap()
        .sha256
        .clone();
    let file = fixture.root.path().join("blobs").join(&sha256);
    // As a copy restored with `cp` from a backup would be.
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();

    skill_execution::begin_followup(&mut fixture, "Continue.");
    assert_eq!(
        execute(&fixture).await,
        TurnOutcome::Blocked {
            reason: format!(
                "system section custom_prompt is unavailable (blob {sha256} unusable: blob storage requires private files and directories owned by the current user)"
            ),
        }
    );
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    resume(&mut fixture);
    assert_eq!(execute(&fixture).await, TurnOutcome::Completed);
    assert_eq!(server.finish().await.len(), 2);
}

#[tokio::test]
async fn an_ephemeral_chat_keeps_a_long_prompt_in_memory() {
    let server = FakeServer::start(vec![answer("Ready.")]).await;
    // A temporary chat's journal and blobs are both in memory.
    let mut fixture = Fixture::with_storage(server.endpoint.clone(), true, false);
    let blobs = Arc::new(BlobStore::in_memory());
    fixture.executor.blobs = blobs.clone();
    fixture.executor.custom_system_prompt = long_prompt();
    assert_eq!(execute(&fixture).await, TurnOutcome::Completed);
    let history = fixture.history();
    let blob = custom_sections(&history)[0]
        .and_then(SectionText::blob)
        .unwrap()
        .clone();
    assert!(blobs.open_reader(&blob).is_ok());
    assert!(files(&fixture.root.path().join("blobs")).is_empty());
    assert!(
        files(fixture.root.path())
            .iter()
            .all(|name| !name.contains("sqlite3")),
        "{:?}",
        files(fixture.root.path())
    );
    let requests = server.finish().await;
    assert!(system_message(&requests[0]).ends_with(&long_prompt()));
}
