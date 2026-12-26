//! Scrub before handing a request to the supervisor or the journal. A
//! queued draft stores both the editable text and its frozen expansion.
//! SteerTurn carries a pointer to the draft and no message text.
use super::*;
use crate::execution::MailViews;
use quip_agent::redact::SecretRedactor;

type Filter = quip_secrets::active::Filter<quip_types::secret_use::Reference>;
type Checked<T> = std::result::Result<T, ProtocolError>;

fn refused() -> ProtocolError {
    protocol(
        ErrorCode::InvalidRequest,
        "This input contains protected text. Remove it and try again.",
    )
}

/// Do not rewrite a content-addressed upload behind its sender's back.
/// Check the assembled bytes, including matches crossing part boundaries.
pub(super) fn checked_text(filter: &Filter, bytes: Vec<u8>) -> Checked<Vec<u8>> {
    let mut text = String::from_utf8(bytes)
        .map_err(|_| protocol(ErrorCode::InvalidRequest, "text upload must be UTF-8"))?;
    if filter.scrub(&mut text) {
        return Err(refused());
    }
    Ok(text.into_bytes())
}

pub(super) async fn scrub(views: &MailViews, action: &mut ClientAction) -> Checked<()> {
    if let ClientAction::Execute(request) = action
        && let Command::SendMail { mail, .. } = &mut request.command
    {
        for id in [mail.from, mail.to] {
            let filter = views.input_filter(Some(id)).await?;
            if !filter.is_empty() {
                protect_mail(&filter, &mut mail.body, &mail.attachments)?;
            }
        }
        return Ok(());
    }
    // New drafts cannot own a vault. A persistent session's ingress ID
    // comes from the write itself, never from a previous read on the socket.
    let session = match action {
        ClientAction::StartTurn(_)
        | ClientAction::StartHeldTurn { .. }
        | ClientAction::Execute(_)
        | ClientAction::AgentCommand(_)
        | ClientAction::GoalCommand(_)
        | ClientAction::DeliverExternalMail(_)
        | ClientAction::BranchSummary(_)
        | ClientAction::Compact(_)
        | ClientAction::UserShell(_) => mutation_session(action),
        _ => None,
    };
    if let Some(id) = session {
        let filter = views.input_filter(Some(id)).await?;
        if !filter.is_empty() {
            scrub_action(action, &filter)?;
        }
    }
    Ok(())
}

// Routing, identities and content-addressed bytes cannot be replaced by
// text placeholders. Refuse the write without changing those fields.
fn identity(filter: &Filter, text: &str) -> Checked<()> {
    if matches!(filter.redact(text), std::borrow::Cow::Owned(_)) {
        return Err(refused());
    }
    Ok(())
}

fn blob(filter: &Filter, source: &BlobRef) -> Checked<()> {
    identity(filter, &source.sha256)?;
    identity(filter, &source.media_type)
}

fn protect_mail(filter: &Filter, body: &mut String, attachments: &[BlobRef]) -> Checked<()> {
    for source in attachments {
        blob(filter, source)?;
    }
    filter.scrub(body);
    Ok(())
}

fn checked_json(redactor: &SecretRedactor, value: &serde_json::Value) -> Checked<()> {
    if redactor.matches_active_json(value) {
        return Err(refused());
    }
    Ok(())
}

fn blocks(filter: &Filter, content: &mut [ContentBlock]) -> Checked<()> {
    let redactor = SecretRedactor::default().with_active(filter.clone());
    for block in content.iter() {
        match block {
            ContentBlock::ToolCall {
                call_id,
                name,
                arguments,
                ..
            } => {
                identity(filter, call_id)?;
                identity(filter, name)?;
                checked_json(&redactor, arguments)?;
            }
            ContentBlock::Skill {
                source,
                name,
                source_path,
            } => {
                blob(filter, source)?;
                identity(filter, name)?;
                identity(filter, source_path)?;
            }
            ContentBlock::Image { source }
            | ContentBlock::Resource { source, .. }
            | ContentBlock::TextBlob { source, .. } => blob(filter, source)?,
            ContentBlock::Text { .. } | ContentBlock::Thinking { .. } => {}
        }
    }
    if !redactor.redact_incoming_content(content) {
        return Err(refused());
    }
    Ok(())
}

fn message(filter: &Filter, message: &mut Message) -> Checked<()> {
    for text in message.tool_call_id.iter().chain(&message.model) {
        identity(filter, text)?;
    }
    blocks(filter, &mut message.content)
}

// The structure, instruction text and tool definitions must agree on replay.
fn patch(filter: &Filter, patch: &SystemPatch) -> Checked<()> {
    for (name, body) in &patch.sections {
        identity(filter, name)?;
        match body {
            Some(SectionText::Inline(text)) => identity(filter, text)?,
            Some(SectionText::Blob { blob: source }) => blob(filter, source)?,
            None => {}
        }
    }
    for text in patch.text.iter().chain(&patch.tools_removed) {
        identity(filter, text)?;
    }
    let redactor = SecretRedactor::default().with_active(filter.clone());
    for tool in &patch.tools_added {
        identity(filter, &tool.name)?;
        identity(filter, &tool.description)?;
        checked_json(&redactor, &tool.parameters)?;
    }
    Ok(())
}

// Manually appended nodes bypass the normal model and tool output paths.
fn node(filter: &Filter, payload: &mut NodePayload) -> Checked<()> {
    match payload {
        NodePayload::Message(m) => message(filter, m)?,
        NodePayload::CustomMessage { kind, content, .. } => {
            identity(filter, kind)?;
            blocks(filter, content)?;
        }
        NodePayload::ContextEdit {
            replacement: Some(content),
            ..
        } => blocks(filter, content)?,
        NodePayload::ContextEdit {
            replacement: None, ..
        } => {}
        NodePayload::UserShell(shell) => {
            identity(filter, &shell.command)?;
            filter.scrub(&mut shell.output);
        }
        NodePayload::InterruptedAssistant {
            content,
            model,
            reason,
            partial_response,
            failure,
            ..
        } => {
            if let Some(model) = model {
                identity(filter, model)?;
            }
            checked_json(
                &SecretRedactor::default().with_active(filter.clone()),
                partial_response,
            )?;
            blocks(filter, content)?;
            filter.scrub(reason);
            if let Some(failure) = failure {
                filter.scrub(&mut failure.message);
                if let Some(code) = &failure.provider_code {
                    identity(filter, code)?;
                }
            }
        }
        NodePayload::SystemPatch(system) => patch(filter, system)?,
        NodePayload::Compaction {
            summary,
            system_checkpoint,
            controller_notes,
            ..
        } => {
            patch(filter, system_checkpoint)?;
            filter.scrub(summary);
            if let Some(notes) = controller_notes {
                filter.scrub(&mut notes.text);
                filter.scrub(&mut notes.pending_replies);
                for user in &mut notes.user_turns {
                    filter.scrub(user);
                }
                if let Some(tools) = &mut notes.recent_tools {
                    filter.scrub(&mut tools.text);
                    for call in &tools.calls {
                        identity(filter, &call.call_id)?;
                        identity(filter, &call.name)?;
                    }
                }
            }
        }
        NodePayload::BranchSummary { summary, .. } => {
            filter.scrub(summary);
        }
        NodePayload::ImportedOpaque {
            source_format,
            original,
        } => {
            identity(filter, source_format)?;
            checked_json(
                &SecretRedactor::default().with_active(filter.clone()),
                original,
            )?;
        }
        NodePayload::ImportedMetadata(_) | NodePayload::AgentMail { .. } => {
            // These carry provenance or copies of existing records. Rewriting
            // only one copy would change its meaning or break correlation.
            let mut fields = serde_json::to_value(payload).map_err(|_| refused())?;
            let redactor = SecretRedactor::default().with_active(filter.clone());
            if redactor.matches_active_json(&fields) {
                redactor.redact_json(&mut fields);
                return Err(refused());
            }
        }
    }
    Ok(())
}

fn scrub_action(action: &mut ClientAction, filter: &Filter) -> Checked<()> {
    if filter.is_empty() {
        return Ok(());
    }
    match action {
        ClientAction::Execute(request)
        | ClientAction::StartTurn(request)
        | ClientAction::StartHeldTurn { request, .. } => match &mut request.command {
            Command::BeginTurn { message: m, .. } => message(filter, m)?,
            Command::AppendNode { payload, .. } => node(filter, payload)?,
            Command::QueueInput { input, .. }
            | Command::QueueWorkspaceInput { input, .. }
            | Command::QueueGoalInput { input, .. } => {
                for body in std::iter::once(&mut input.text).chain(&mut input.expanded) {
                    match body {
                        QueuedBody::Inline(text) | QueuedBody::Restored { text_base64: text } => {
                            filter.scrub(text);
                        }
                        QueuedBody::Stored { source, preview } => {
                            blob(filter, source)?;
                            identity(filter, preview)?;
                        }
                    }
                }
                for file in &mut input.attachments {
                    blob(filter, &file.source)?;
                    identity(filter, &file.label)?;
                }
            }
            Command::RenameSession { name, .. }
            | Command::SetTreeLabel {
                label: Some(name), ..
            } => {
                filter.scrub(name);
            }
            _ => {}
        },
        ClientAction::GoalCommand(request) => match &mut request.command {
            GoalUserCommand::Create { spec }
            | GoalUserCommand::CreateAfterChat { spec, .. }
            | GoalUserCommand::Queue { spec }
            | GoalUserCommand::Replace { spec, .. }
            | GoalUserCommand::Edit { spec, .. } => {
                filter.scrub(&mut spec.objective);
                for criterion in &mut spec.criteria {
                    filter.scrub(criterion);
                }
            }
            _ => {}
        },
        ClientAction::AgentCommand(request) => match &mut request.command {
            AgentUserCommand::Send(mail) => {
                protect_mail(filter, &mut mail.body, &mail.attachments)?
            }
            AgentUserCommand::Spawn(spawn) => {
                filter.scrub(&mut spawn.objective);
                if let Some(reason) = &mut spawn.reason {
                    filter.scrub(reason);
                }
                for name in spawn.name.iter().chain(&spawn.model).chain(&spawn.effort) {
                    identity(filter, name)?;
                }
            }
            _ => {}
        },
        ClientAction::DeliverExternalMail(mail) => {
            filter.scrub(&mut mail.body);
            identity(filter, &mail.sender)?;
        }
        ClientAction::BranchSummary(action) => {
            let (BranchSummaryAction::Inspect(r)
            | BranchSummaryAction::Start(r)
            | BranchSummaryAction::Cancel(r)) = action.as_mut();
            if let Some(text) = &mut r.instructions {
                filter.scrub(text);
            }
        }
        ClientAction::Compact(action) => {
            let (CompactionAction::Inspect(r)
            | CompactionAction::Start(r)
            | CompactionAction::Cancel(r)) = action.as_mut();
            if let Some(text) = &mut r.instructions {
                filter.scrub(text);
            }
        }
        ClientAction::UserShell(action) => {
            // Rewriting a command changes its meaning. Never run the replacement.
            if let UserShellAction::Start(shell) = action.as_ref() {
                identity(filter, &shell.command)?;
            }
        }
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_secrets::active::Vault;
    use quip_types::secret_use::Reference;

    fn fixture() -> (Vault<Reference>, Reference) {
        let vault = Vault::default();
        let reference = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
        vault
            .insert_bytes(reference.clone(), b"synthetic\nvalue")
            .unwrap();
        (vault, reference)
    }

    #[test]
    fn new_turn_steering_and_follow_ups_reach_the_journal_scrubbed() {
        let (vault, reference) = fixture();
        let mut store = Store::in_memory().unwrap();
        let session_id = SessionId::new();
        let branch_id = BranchId::new();
        store
            .execute(
                &CommandRequest::new(Command::CreateSession {
                    id: session_id,
                    branch_id,
                    parent_id: None,
                    cwd: "/synthetic".into(),
                    name: "fixture".into(),
                    environment: None,
                    tools: None,
                }),
                1,
            )
            .unwrap();
        let mut turn = ClientAction::StartTurn(Box::new(CommandRequest::new(Command::BeginTurn {
            id: RunId::new(),
            session_id,
            branch_id,
            expected_revision: 0,
            user_node_id: NodeId::new(),
            message: Message::text(
                Role::User,
                format!("check synthetic\nvalue {}", reference.as_ref()),
            ),
            from_queue: None,
            supersede: None,
        })));
        scrub_action(&mut turn, &vault.filter()).unwrap();
        let ClientAction::StartTurn(request) = turn else {
            panic!()
        };
        let CommandResult::Run(run) = store.execute(&request, 2).unwrap().result else {
            panic!()
        };
        assert_eq!(
            store.read_session_nodes(session_id, None, 1).unwrap()[0].payload,
            NodePayload::Message(Message::text(
                Role::User,
                format!("check <redacted> {}", reference.as_ref())
            ))
        );
        for kind in [QueuedInputKind::Steering, QueuedInputKind::FollowUp] {
            let mut action =
                ClientAction::Execute(Box::new(CommandRequest::new(Command::QueueInput {
                    session_id,
                    branch_id,
                    lease: run.lease(),
                    input: QueuedInput {
                        id: NodeId::new(),
                        kind,
                        text: "edit synthetic\nvalue".into(),
                        expanded: Some("frozen synthetic\nvalue".into()),
                        attachments: vec![],
                    },
                })));
            scrub_action(&mut action, &vault.filter()).unwrap();
            let ClientAction::Execute(queued) = action else {
                panic!()
            };
            store.execute(&queued, 3).unwrap();
            assert!(store.replay_command(&queued).unwrap().is_some());
        }
        assert!(vault.clear(&reference));
        let CommandResult::TakenInputs(saved) = store
            .execute(
                &CommandRequest::new(Command::TakeQueuedInputs {
                    session_id,
                    branch_id,
                    max_bytes: 4096,
                }),
                4,
            )
            .unwrap()
            .result
        else {
            panic!()
        };
        assert_eq!(saved.len(), 2);
        for input in saved {
            assert_eq!(input.text.complete(), Some("edit <redacted>"));
            assert_eq!(
                input.expanded.unwrap().complete(),
                Some("frozen <redacted>")
            );
        }
    }

    #[test]
    fn scrub_agent_messages_and_goals_without_changing_routing() {
        let (vault, _) = fixture();
        let session_id = SessionId::new();
        let recipient = SessionId::new();
        let mut action = ClientAction::AgentCommand(Box::new(AgentControlRequest {
            session_id,
            id: CommandId::new(),
            command: AgentUserCommand::Send(Box::new(AgentSendArgs {
                recipient: Some(recipient),
                kind: MailKind::Update,
                body: "synthetic\nvalue".into(),
                reply_to: None,
                attachments: vec![],
            })),
        }));
        scrub_action(&mut action, &vault.filter()).unwrap();
        let ClientAction::AgentCommand(request) = action else {
            panic!()
        };
        let AgentUserCommand::Send(send) = request.command else {
            panic!()
        };
        assert_eq!(send.recipient, Some(recipient));
        assert_eq!(send.body, "<redacted>");
        let mut action = ClientAction::GoalCommand(Box::new(GoalRequest {
            session_id,
            id: CommandId::new(),
            command: GoalUserCommand::Queue {
                spec: GoalSpec {
                    objective: "keep synthetic\nvalue".into(),
                    criteria: vec!["omit synthetic\nvalue".into()],
                },
            },
        }));
        scrub_action(&mut action, &vault.filter()).unwrap();
        let ClientAction::GoalCommand(request) = action else {
            panic!()
        };
        let GoalUserCommand::Queue { spec } = request.command else {
            panic!()
        };
        assert_eq!(spec.objective, "keep <redacted>");
        assert_eq!(spec.criteria, ["omit <redacted>"]);
    }

    #[test]
    fn never_rewrite_commands_or_content_addressed_uploads() {
        let (vault, reference) = fixture();
        let filter = vault.filter();
        let mut action =
            ClientAction::UserShell(Box::new(UserShellAction::Start(UserShellRequest {
                id: CommandId::new(),
                session_id: SessionId::new(),
                branch_id: BranchId::new(),
                command: "echo 'synthetic\nvalue'".into(),
                exclude_from_context: true,
            })));
        assert!(scrub_action(&mut action, &filter).is_err());
        let upload = || b"long paste synthetic\nvalue here".to_vec();
        assert!(checked_text(&filter, upload()).is_err());
        assert!(checked_text(&filter, vec![0xff]).is_err());
        assert_eq!(
            checked_text(&filter, b"plain text".to_vec()).unwrap(),
            b"plain text"
        );
        assert!(vault.clear(&reference));
        assert_eq!(checked_text(&filter, upload()).unwrap(), upload());
    }
    fn append(payload: NodePayload) -> ClientAction {
        ClientAction::Execute(Box::new(CommandRequest::new(Command::AppendNode {
            session_id: SessionId::new(),
            branch_id: BranchId::new(),
            expected_revision: 0,
            id: NodeId::new(),
            payload,
            lease: None,
            consume_mail: None,
        })))
    }

    #[test]
    fn manual_appends_scrub_visible_text_and_checkpoint_notes() {
        let (vault, _) = fixture();
        let secret = "synthetic\nvalue";
        let mut inputs = [
            append(NodePayload::ContextEdit {
                target: NodeId::new(),
                replacement: Some(vec![
                    ContentBlock::text("synthetic"),
                    ContentBlock::text("\nvalue"),
                ]),
            }),
            append(NodePayload::CustomMessage {
                kind: "note".into(),
                content: vec![ContentBlock::text(secret)],
                display: true,
            }),
            append(NodePayload::BranchSummary {
                from: NodeId::new(),
                summary: secret.into(),
            }),
            append(NodePayload::Compaction {
                summary: secret.into(),
                source_revision: 1,
                first_kept: None,
                system_checkpoint: SystemPatch::default(),
                controller_notes: Some(CheckpointNotes {
                    text: secret.into(),
                    pending_replies: secret.into(),
                    user_turns: vec![secret.into()],
                    recent_tools: Some(CheckpointTools {
                        calls: vec![],
                        text: secret.into(),
                    }),
                    ..CheckpointNotes::default()
                }),
            }),
            append(NodePayload::InterruptedAssistant {
                run_id: RunId::new(),
                content: vec![ContentBlock::thinking(secret)],
                model: None,
                usage: None,
                reason: secret.into(),
                partial_response: serde_json::Value::Null,
                failure: None,
            }),
            append(NodePayload::UserShell(UserShellResult {
                command: "synthetic command".into(),
                output: secret.into(),
                exit_code: Some(0),
                cancelled: false,
                exclude_from_context: false,
                truncated: false,
            })),
        ];
        for input in &mut inputs {
            scrub_action(input, &vault.filter()).unwrap();
            let saved = serde_json::to_string(input).unwrap();
            assert!(saved.contains("<redacted>"));
            assert!(!saved.contains("value"));
        }
    }

    #[test]
    fn matching_opaque_data_identities_and_executable_arguments_are_refused() {
        let (vault, reference) = fixture();
        let secret = "synthetic\nvalue";
        let mut inputs = [
            append(NodePayload::ImportedOpaque {
                source_format: "other".into(),
                original: serde_json::json!({(secret):"sample"}),
            }),
            append(NodePayload::SystemPatch(SystemPatch {
                text: Some(secret.into()),
                ..SystemPatch::default()
            })),
            append(NodePayload::CustomMessage {
                kind: secret.into(),
                content: vec![],
                display: true,
            }),
            append(NodePayload::Message(Message {
                content: vec![ContentBlock::tool_call(
                    "id",
                    "sample",
                    serde_json::json!({"nested":[secret]}),
                )],
                ..Message::text(Role::Assistant, "")
            })),
            append(NodePayload::Message(Message {
                content: vec![ContentBlock::tool_call(
                    secret,
                    "sample",
                    serde_json::Value::Null,
                )],
                ..Message::text(Role::Assistant, "")
            })),
        ];
        for input in &mut inputs {
            let original = serde_json::to_value(&*input).unwrap();
            let error = scrub_action(input, &vault.filter()).unwrap_err();
            assert!(!error.message.contains(secret));
            assert_eq!(serde_json::to_value(input).unwrap(), original);
        }
        assert!(vault.clear(&reference));
        for input in &mut inputs {
            let original = serde_json::to_value(&*input).unwrap();
            scrub_action(input, &vault.filter()).unwrap();
            assert_eq!(serde_json::to_value(input).unwrap(), original);
        }
    }

    #[test]
    fn reject_tainted_text_previews_without_rewriting_an_image_reference() {
        let (vault, _) = fixture();
        let blobs = BlobStore::in_memory();
        let image = ContentBlock::Image {
            source: blobs.put(b"fake".as_slice(), "image/png", 10).unwrap(),
        };
        let source = blobs
            .put(b"synthetic\nvalue".as_slice(), "text/plain", 100)
            .unwrap();
        let mut tainted = [
            image.clone(),
            ContentBlock::TextBlob {
                source,
                preview: "synthetic\nvalue".into(),
                kind: TextBlobKind::Text,
                item: None,
                seal: None,
            },
        ];
        assert!(blocks(&vault.filter(), &mut tainted).is_err());
        assert_eq!(tainted[0], image);
        let mut clean = [image.clone(), ContentBlock::text("synthetic\nvalue")];
        blocks(&vault.filter(), &mut clean).unwrap();
        assert_eq!(clean[0], image);
        assert_eq!(clean[1], ContentBlock::text("<redacted>"));
    }
}
