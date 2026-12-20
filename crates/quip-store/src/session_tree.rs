use crate::*;
use std::collections::{HashMap, HashSet};

const MAX_PREVIEW_CHARS: usize = 384;

struct Label {
    text: Option<String>,
    timestamp: TimestampMs,
}

impl Store {
    pub fn get_session_node(&self, session_id: SessionId, id: NodeId) -> Result<ConversationNode> {
        commands::own_node(&self.connection, session_id, id)
    }

    pub fn read_session_tree(
        &self,
        id: SessionId,
        after: Option<NodeId>,
        limit: u32,
    ) -> Result<SessionTreePage> {
        query_limit(limit)?;
        let c = &self.connection;
        let session = session(c, id)?;
        let branch = branch(c, session.active_branch)?;
        let ordinal = after
            .map(|node_id| {
                c.query_row(
                    "SELECT ordinal FROM nodes WHERE id = ?1 AND session_id = ?2",
                    params![node_id.to_string(), id.to_string()],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
                .ok_or_else(|| {
                    StoreError::Invalid("tree cursor does not belong to this session".into())
                })
            })
            .transpose()?
            .unwrap_or(i64::MAX);
        let mut query = c.prepare(
            "WITH RECURSIVE active(id, parent_id) AS (
               SELECT id, parent_id FROM nodes WHERE id = ?2 AND session_id = ?1
               UNION ALL
               SELECT n.id, n.parent_id FROM nodes AS n
               JOIN active AS a ON n.id = a.parent_id WHERE n.session_id = ?1
             ), page AS (
               SELECT id, ordinal, record FROM nodes WHERE session_id = ?1 AND ordinal < ?3
               ORDER BY ordinal DESC LIMIT ?4
             )
             SELECT record, id IN (SELECT id FROM active) FROM page ORDER BY ordinal DESC",
        )?;
        let mut rows = query.query(params![
            id.to_string(),
            branch.head.map(|head| head.to_string()),
            ordinal,
            limit.saturating_add(1)
        ])?;
        let mut entries: Vec<SessionTreeEntry> = Vec::new();
        let mut next = None;
        while let Some(row) = rows.next()? {
            if entries.len() == limit as usize {
                next = entries.last().map(|entry| entry.id);
                break;
            }
            let record: String = row.get(0)?;
            check_record(&record)?;
            let node: ConversationNode = serde_json::from_str(&record)?;
            let tool = match &node.payload {
                NodePayload::Message(message) if message.role == Role::Tool => {
                    match message.tool_call_id.as_deref() {
                        Some(call) => tool_preview(c, &node, call)?,
                        None => None,
                    }
                }
                _ => None,
            };
            entries.push(preview(node, row.get(1)?, tool));
        }
        let ids = entries.iter().map(|entry| entry.id).collect();
        let mut labels = resolved_labels(c, id, &ids)?;
        for entry in &mut entries {
            if let Some(Label {
                text: Some(text),
                timestamp,
            }) = labels.remove(&entry.id)
            {
                let label = label_preview(&text);
                if !label.is_empty() {
                    entry.label = Some(label);
                    entry.label_timestamp = Some(timestamp);
                }
            }
        }
        Ok(SessionTreePage {
            session,
            branch,
            entries,
            next,
        })
    }
}

pub(super) fn navigate(
    c: &Connection,
    session: &Session,
    active: &Branch,
    id: NodeId,
    fresh_branch: BranchId,
    now: TimestampMs,
) -> Result<CommandResult> {
    let head = navigation_target(commands::own_node(c, session.id, id)?);
    if active.head == head {
        return Ok(CommandResult::Session(session.clone()));
    }
    if goals::has_active_goal(c, session.id)? {
        return Err(StoreError::Conflict(
            "finish or cancel this session's goal before navigating its tree".into(),
        ));
    }
    let run = commands::live_run(c, session.id)?;
    let preferred = run.as_ref().map_or(active.id, |run| run.branch_id);
    let existing: Option<BranchId> = c
        .query_row(
            "SELECT id FROM branches WHERE session_id = ?1 AND head IS ?2
             ORDER BY id = ?3 DESC, id LIMIT 1",
            params![
                session.id.to_string(),
                head.map(|id| id.to_string()),
                preferred.to_string()
            ],
            |row| row.get(0),
        )
        .optional()?
        .map(|id: String| {
            id.parse()
                .map_err(|_| StoreError::Corrupt("invalid tree branch ID".into()))
        })
        .transpose()?;
    if let Some(run) = run
        && (matches!(run.state, RunState::Running | RunState::Waiting)
            || existing != Some(run.branch_id))
    {
        return Err(StoreError::Conflict(
            "finish the unfinished turn before switching branches".into(),
        ));
    }
    let branch_id = match existing {
        Some(id) => id,
        None => {
            commands::apply(
                c,
                &Command::ForkBranch {
                    session_id: session.id,
                    id: fresh_branch,
                    from: head,
                },
                now,
            )?;
            fresh_branch
        }
    };
    commands::apply(
        c,
        &Command::SelectBranch {
            session_id: session.id,
            expected_revision: session.metadata_revision,
            branch_id,
        },
        now,
    )
}

pub(super) fn navigation_target(selected: ConversationNode) -> Option<NodeId> {
    match &selected.payload {
        NodePayload::Message(message) if message.role == Role::User => selected.parent,
        NodePayload::CustomMessage { .. } => selected.parent,
        _ => Some(selected.id),
    }
}

pub(super) fn set_label(
    c: &Connection,
    session: &Session,
    active: &Branch,
    target: NodeId,
    label: Option<&str>,
    now: TimestampMs,
) -> Result<CommandResult> {
    let label = label.map(str::trim);
    if label.is_some_and(|label| {
        label.is_empty()
            || label.len() > MAX_TREE_LABEL_BYTES
            || label.chars().any(char::is_control)
    }) {
        return Err(StoreError::Invalid(format!(
            "tree labels must contain 1 to {MAX_TREE_LABEL_BYTES} bytes of text"
        )));
    }
    commands::own_node(c, session.id, target)?;
    legacy_import::require_executable(c, session, active)?;
    if commands::live_run(c, session.id)?.is_some() {
        return Err(StoreError::Conflict(
            "finish the unfinished turn before editing tree labels".into(),
        ));
    }
    commands::apply(
        c,
        &Command::AppendNode {
            session_id: session.id,
            branch_id: active.id,
            expected_revision: active.context_revision,
            id: NodeId::new(),
            payload: NodePayload::ImportedMetadata(ImportedMetadata::Label {
                target,
                label: label.map(str::to_owned),
            }),
            lease: None,
            consume_mail: None,
        },
        now,
    )
}

pub(super) struct Fork<'a> {
    pub source: &'a Session,
    pub active: &'a Branch,
    pub target: SessionForkTarget,
    pub id: SessionId,
    pub branch_id: BranchId,
    /// Stored directory of the copy; the source's effective one when absent.
    pub cwd: Option<&'a str>,
    /// Snapshot of the copy; the source's when absent.
    pub environment: Option<EnvironmentId>,
}

/// Copy a path into a new chat. A fork writes no binding, so it starts at
/// revision 1 and takes no schema step.
pub(super) fn fork(c: &Connection, fork: Fork<'_>, now: TimestampMs) -> Result<CommandResult> {
    let Fork {
        source,
        active,
        target,
        id,
        branch_id,
        cwd,
        environment,
    } = fork;
    require_idle(c, source.id)?;
    // A snapshot supplied for the copy is the binding the source lacked.
    if environment.is_none()
        && source.environment.is_none()
        && legacy_import::is_imported_session(c, source.id)?
    {
        return Err(StoreError::Conflict(
            "bind this imported session to a working directory and environment before copying it"
                .into(),
        ));
    }
    let (head, name) = match target {
        SessionForkTarget::BeforeUser(selected) => {
            let selected = commands::own_node(c, source.id, selected)?;
            if !matches!(&selected.payload, NodePayload::Message(message) if message.role == Role::User)
            {
                return Err(StoreError::Invalid(
                    "fork target must be a user message".into(),
                ));
            }
            // A fork can pick a message outside the active branch. Consult the
            // immutable provenance of that exact message.
            legacy_import::require_editable(
                c,
                &Branch {
                    id: branch_id,
                    session_id: source.id,
                    head: Some(selected.id),
                    context_revision: 0,
                },
            )?;
            (selected.parent, String::new())
        }
        SessionForkTarget::ActiveLeaf => {
            legacy_import::require_editable(c, active)?;
            // A client forking into a chosen directory with a new snapshot
            // can relocate an empty chat. Copy its settings in this same
            // transaction. A plain clone still needs something to clone.
            if active.head.is_none() && (cwd.is_none() || environment.is_none()) {
                return Err(StoreError::Invalid("nothing to clone yet".into()));
            }
            (active.head, source.name.clone())
        }
    };
    let result = commands::create_session(
        c,
        commands::SessionCreation {
            id,
            branch_id,
            parent_id: None,
            // A chat running under an override is copied where the user has
            // been working, as a fork from the runtime directory would be.
            cwd: cwd.unwrap_or(source.effective_cwd()),
            name: &name,
            environment: environment.or(source.environment),
            copied_from: Some(SessionCopySource {
                session_id: source.id,
                head,
            }),
        },
        now,
    )?;
    copy_path(c, (c, source.id), id, branch_id, head, now, |_| Ok(()))?;
    chat_models::copy(c, source.id, id)?;
    chat_tools::copy(c, source.id, id)?;
    Ok(result)
}

impl Store {
    /// Copy the exact displayed ancestry into a new in-memory journal and
    /// blob store. Only the newly created stores can receive writes. The
    /// caller publishes them together after every attachment verifies.
    pub fn anonymous_copy(
        &self,
        expected: &Branch,
        mut request: CommandRequest,
        blobs: &BlobStore,
        now: TimestampMs,
    ) -> Result<(Self, BlobStore, CommandOutcome)> {
        let Command::CreateSession {
            id,
            branch_id,
            parent_id: None,
            environment: None,
            ref mut tools,
            ..
        } = request.command
        else {
            return Err(StoreError::Invalid(
                "anonymous creation needs a new root chat".into(),
            ));
        };
        let from = self.connection.unchecked_transaction()?;
        let source = commands::writable_session(&from, expected.session_id)?;
        let active = commands::own_branch(&from, source.id, source.active_branch)?;
        if &active != expected {
            return Err(StoreError::Conflict(
                "the conversation changed before it could be copied".into(),
            ));
        }
        if source.id == id || branch_id == active.id || source.parent_id.is_some() {
            return Err(StoreError::Invalid(
                "anonymous copying needs separate root chats".into(),
            ));
        }
        require_idle(&from, source.id)?;
        legacy_import::require_editable(&from, &active)?;

        // Keep the source's model and saved restrictions. A selection
        // supplied for a new chat must never silently widen those tools.
        let flags = self.chat_tool_flags(source.id)?.flags;
        if !flags.is_default() {
            if tools.as_ref().is_some_and(|new| *new != flags) {
                return Err(StoreError::Conflict(
                    "the new tool selection differs from the source chat".into(),
                ));
            }
            *tools = Some(flags);
        }
        let mut preferences = self.chat_model_preferences(source.id)?;
        preferences.revision = 0;
        let mut memory = Store::in_memory()?;
        let outcome = memory.execute(&request, now)?;
        memory.set_chat_model_preferences(id, preferences, now)?;
        let tx = memory.connection.transaction()?;
        if schema::system_blobs_active(&from)? {
            schema::activate_system_blobs(&tx, None)?;
        }
        let mut references = HashMap::<String, BlobRef>::new();
        let mut remember = |blob: &BlobRef| {
            let previous = references
                .entry(blob.sha256.clone())
                .or_insert_with(|| blob.clone());
            if previous.byte_length != blob.byte_length {
                return Err(StoreError::Corrupt("inconsistent attachment length".into()));
            }
            Ok(())
        };
        copy_path(
            &tx,
            (&from, source.id),
            id,
            branch_id,
            active.head,
            now,
            |payload| {
                for blob in commands::section_blobs(payload) {
                    remember(blob)?;
                }
                transfer::payload_blobs(payload, &mut remember)
            },
        )?;
        tx.commit()?;
        from.commit()?;

        let attachments = BlobStore::in_memory();
        for blob in references.into_values() {
            let copied = attachments.put(
                blobs.open_reader(&blob)?,
                &blob.media_type,
                blob.byte_length,
            )?;
            if copied != blob {
                return Err(StoreError::Corrupt(
                    "attachment changed while copying".into(),
                ));
            }
        }
        Ok((memory, attachments, outcome))
    }
}

fn copy_path(
    c: &Connection,
    (from, source): (&Connection, SessionId),
    target: SessionId,
    branch_id: BranchId,
    mut head: Option<NodeId>,
    now: TimestampMs,
    mut visit: impl FnMut(&NodePayload) -> Result<()>,
) -> Result<()> {
    let mut entries = Vec::new();
    let mut mapping = HashMap::new();
    let mut checkpoint_targets = HashMap::new();
    let mut next_copied = None;
    let source_key = source.to_string();
    let target_key = target.to_string();
    let branch_key = branch_id.to_string();
    let mut parent_query = from.prepare(
        "SELECT parent_id, COALESCE(json_extract(record, '$.payload.type') = 'imported_metadata'
                 AND json_extract(record, '$.payload.data.type') = 'label', false)
         FROM nodes WHERE id = ?1 AND session_id = ?2",
    )?;
    while let Some(id) = head {
        let (parent, is_label): (Option<String>, bool) = parent_query
            .query_row(params![id.to_string(), source_key], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        head = parent
            .map(|parent| {
                parent
                    .parse()
                    .map_err(|_| StoreError::Corrupt("invalid node parent".into()))
            })
            .transpose()?;
        if is_label {
            checkpoint_targets.insert(id, next_copied);
        } else {
            let copy = NodeId::new();
            entries.push(id);
            mapping.insert(id, copy);
            next_copied = Some(copy);
        }
    }
    let mut branch = branch(c, branch_id)?;
    if entries.is_empty() {
        return Ok(());
    }
    let mut insert = c.prepare(
        "INSERT INTO nodes(id, session_id, branch_id, parent_id, record) VALUES (?1, ?2, ?3, ?4, ?5)",
    )?;
    let targets = mapping.keys().copied().collect();
    let mut labels = resolved_labels(from, source, &targets)?;
    for &id in entries.iter().rev() {
        let mut copied = node(from, id)?;
        visit(&copied.payload)?;
        copied.id = mapping[&id];
        copied.session_id = target;
        copied.branch_id = branch_id;
        remap_payload(
            &mut copied,
            &mapping,
            &checkpoint_targets,
            branch.context_revision,
        )?;
        append_copy(
            c,
            &mut insert,
            &target_key,
            &branch_key,
            &mut branch,
            copied,
            now,
        )?;
    }
    for id in entries.into_iter().rev() {
        if let Some(Label {
            text: Some(label),
            timestamp,
        }) = labels.remove(&id)
        {
            let node = ConversationNode {
                step_ms: None,
                id: NodeId::new(),
                session_id: target,
                branch_id,
                parent: branch.head,
                payload: NodePayload::ImportedMetadata(ImportedMetadata::Label {
                    target: mapping[&id],
                    label: Some(label),
                }),
                created_at: timestamp,
            };
            append_copy(
                c,
                &mut insert,
                &target_key,
                &branch_key,
                &mut branch,
                node,
                now,
            )?;
        }
    }
    put_branch(c, &branch)
}

fn append_copy(
    c: &Connection,
    insert: &mut rusqlite::Statement<'_>,
    target_key: &str,
    branch_key: &str,
    branch: &mut Branch,
    mut node: ConversationNode,
    now: TimestampMs,
) -> Result<()> {
    node.parent = branch.head;
    insert.execute(params![
        node.id.to_string(),
        target_key,
        branch_key,
        node.parent.map(|id| id.to_string()),
        json(&node)?,
    ])?;
    branch.head = Some(node.id);
    branch.context_revision = increment(branch.context_revision)?;
    emit(
        c,
        branch.session_id,
        Event::NodeAppended {
            node,
            context_revision: branch.context_revision,
        },
        now,
    )?;
    Ok(())
}

fn remap_payload(
    copied: &mut ConversationNode,
    mapping: &HashMap<NodeId, NodeId>,
    checkpoint_targets: &HashMap<NodeId, Option<NodeId>>,
    revision: Revision,
) -> Result<()> {
    let missing = || StoreError::Corrupt("history path omitted a referenced ancestor".into());
    match &mut copied.payload {
        NodePayload::ContextEdit { target, .. } => {
            *target = *mapping.get(target).ok_or_else(missing)?;
        }
        NodePayload::Compaction {
            first_kept,
            source_revision,
            controller_notes,
            ..
        } => {
            if let Some(notes) = controller_notes {
                // A copy has new node IDs and no receipts of its own.
                notes.recent_tools = None;
                if let Some(mail) = &mut notes.excerpted_mail {
                    *mail = *mapping.get(mail).ok_or_else(missing)?;
                }
            }
            if let Some(target) = first_kept {
                if let Some(mapped) = mapping.get(target) {
                    *target = *mapped;
                } else {
                    // A removed label carried no model context. Resume retention
                    // at the first retained entry before the checkpoint, if any.
                    let next = checkpoint_targets.get(target).ok_or_else(missing)?;
                    *first_kept = next.filter(|id| *id != copied.id);
                }
            }
            *source_revision = revision;
        }
        // An off-path summary source remains provenance from the original chat.
        NodePayload::BranchSummary { from, .. } => {
            if let Some(copied) = mapping.get(from) {
                *from = *copied;
            }
        }
        _ => {}
    }
    Ok(())
}

fn require_idle(c: &Connection, id: SessionId) -> Result<()> {
    if commands::live_run(c, id)?
        .is_some_and(|run| matches!(run.state, RunState::Running | RunState::Waiting))
    {
        return Err(StoreError::Conflict(
            "wait for the current response to finish before changing the session tree".into(),
        ));
    }
    Ok(())
}

fn resolved_labels(
    c: &Connection,
    id: SessionId,
    targets: &HashSet<NodeId>,
) -> Result<HashMap<NodeId, Label>> {
    let mut labels = HashMap::new();
    if targets.is_empty() {
        return Ok(labels);
    }
    let mut query = c.prepare(
        "SELECT json_extract(record, '$.payload.data.data.target'),
                json_extract(record, '$.payload.data.data.label'),
                json_extract(record, '$.created_at')
         FROM nodes WHERE session_id = ?1
           AND json_extract(record, '$.payload.type') = 'imported_metadata'
           AND json_extract(record, '$.payload.data.type') = 'label'
         ORDER BY ordinal DESC",
    )?;
    let mut rows = query.query([id.to_string()])?;
    while let Some(row) = rows.next()? {
        let target: NodeId = row
            .get::<_, String>(0)?
            .parse()
            .map_err(|_| StoreError::Corrupt("invalid tree label target".into()))?;
        if targets.contains(&target)
            && let std::collections::hash_map::Entry::Vacant(label) = labels.entry(target)
        {
            label.insert(Label {
                text: row
                    .get::<_, Option<String>>(1)?
                    .filter(|text| !text.is_empty()),
                timestamp: read_u64(row, 2)?,
            });
            if labels.len() == targets.len() {
                break;
            }
        }
    }
    Ok(labels)
}

pub(crate) fn tool_preview(
    c: &Connection,
    node: &ConversationNode,
    call: &str,
) -> Result<Option<String>> {
    const ANCESTOR_LIMIT: u32 = 256;
    let referenced: Option<(String, String)> = c
        .query_row(
            "WITH RECURSIVE parents(id, parent_id, depth) AS (
                SELECT id, parent_id, 0 FROM nodes WHERE id = ?2 AND session_id = ?1
                UNION ALL
                SELECT n.id, n.parent_id, p.depth + 1 FROM nodes AS n
                JOIN parents AS p ON n.id = p.parent_id
                WHERE n.session_id = ?1 AND p.depth + 1 < ?4
             )
             SELECT json_extract(content.value, '$.name'),
                    COALESCE(content.value -> '$.arguments', 'null')
             FROM parents JOIN nodes USING (id),
                  json_each(nodes.record, '$.payload.data.content') AS content
             WHERE json_extract(nodes.record, '$.payload.type') = 'message'
               AND json_extract(nodes.record, '$.payload.data.role') = 'assistant'
               AND json_extract(content.value, '$.type') = 'tool_call'
               AND json_extract(content.value, '$.call_id') = ?3
             ORDER BY parents.depth LIMIT 1",
            params![
                node.session_id.to_string(),
                node.parent.map(|parent| parent.to_string()),
                call,
                ANCESTOR_LIMIT
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((name, arguments)) = referenced else {
        return Ok(None);
    };
    let arguments: serde_json::Value = serde_json::from_str(&arguments)?;
    let field = |name: &str| arguments.get(name).and_then(serde_json::Value::as_str);
    let path = field("path").or_else(|| field("file_path"));
    let detail = match name.as_str() {
        "read" | "write" | "edit" => path.unwrap_or("").to_owned(),
        "ls" => path.unwrap_or(".").to_owned(),
        "grep" => format!(
            "/{}/ in {}",
            field("pattern").unwrap_or(""),
            path.unwrap_or(".")
        ),
        "find" => format!(
            "{} in {}",
            field("pattern").unwrap_or(""),
            path.unwrap_or(".")
        ),
        "bash" => truncate_tool_details(
            &field("command").unwrap_or("").replace(['\n', '\t'], " "),
            50,
        ),
        _ => truncate_tool_details(&arguments.to_string(), 40),
    };
    let name: String = name.chars().take(80).collect();
    let detail = truncate_tool_details(&detail, MAX_PREVIEW_CHARS - 84);
    let text = if detail.is_empty() {
        format!("[{name}]")
    } else {
        format!("[{name}: {detail}]")
    };
    Ok(Some(text))
}

fn truncate_tool_details(value: &str, limit: usize) -> String {
    let mut chars = value.trim().chars();
    let mut preview: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        preview.push_str("...");
    }
    preview
}

pub(crate) fn preview(
    node: ConversationNode,
    on_active_path: bool,
    tool: Option<String>,
) -> SessionTreeEntry {
    let (kind, text) = match node.payload {
        NodePayload::Message(message) => {
            let kind = match message.role {
                Role::User => TreeEntryKind::User,
                Role::Tool => TreeEntryKind::Tool,
                Role::System => TreeEntryKind::Metadata,
                Role::Assistant => {
                    if message
                        .content
                        .iter()
                        .any(|block| matches!(block, ContentBlock::ToolCall { .. }))
                        && !message.content.iter().any(|block| {
                            matches!(block,
                                ContentBlock::Text { text, .. } if !text.trim().is_empty()
                            ) || matches!(
                                block,
                                ContentBlock::TextBlob {
                                    kind: TextBlobKind::Text,
                                    ..
                                }
                            )
                        })
                    {
                        TreeEntryKind::AssistantToolCall
                    } else {
                        TreeEntryKind::Assistant
                    }
                }
            };
            let text = if kind == TreeEntryKind::Tool {
                tool.unwrap_or_else(|| "[tool]".into())
            } else {
                content_preview(&message.content)
            };
            (kind, text)
        }
        NodePayload::UserShell(result) => {
            let prefix = if result.exclude_from_context {
                "!!"
            } else {
                "!"
            };
            (
                TreeEntryKind::CustomMessage,
                shorten(&format!("{prefix}{}", result.command)),
            )
        }
        NodePayload::InterruptedAssistant {
            content, reason, ..
        } => {
            let text = content_preview(&content);
            (
                TreeEntryKind::Assistant,
                if text.is_empty() {
                    shorten(&reason)
                } else {
                    text
                },
            )
        }
        NodePayload::CustomMessage { content, .. } => {
            (TreeEntryKind::CustomMessage, content_preview(&content))
        }
        NodePayload::Compaction { summary, .. } => (TreeEntryKind::Compaction, shorten(&summary)),
        NodePayload::BranchSummary { summary, .. } => {
            (TreeEntryKind::BranchSummary, shorten(&summary))
        }
        NodePayload::AgentMail { items, .. } => {
            let count = items.len();
            let preview = if count == 1 {
                "1 agent message".to_owned()
            } else {
                format!("{count} agent messages")
            };
            (TreeEntryKind::CustomMessage, preview)
        }
        NodePayload::ImportedMetadata(ImportedMetadata::Usage(_)) => {
            (TreeEntryKind::Usage, String::new())
        }
        NodePayload::ImportedMetadata(metadata) => {
            let description = match metadata {
                ImportedMetadata::Label { label, .. } | ImportedMetadata::Name { name: label } => {
                    label
                }
                ImportedMetadata::Custom { kind } => Some(kind),
                ImportedMetadata::Model { model, .. } => Some(model),
                ImportedMetadata::Reasoning { level } => Some(level),
                _ => None,
            };
            (
                TreeEntryKind::Metadata,
                description.map_or_else(String::new, |text| shorten(&text)),
            )
        }
        NodePayload::SystemPatch(_) => (TreeEntryKind::Metadata, "System prompt".into()),
        NodePayload::ContextEdit { .. } => (TreeEntryKind::Metadata, "Context edit".into()),
        NodePayload::ImportedOpaque { .. } => (
            TreeEntryKind::Metadata,
            "Unrecognized imported record".into(),
        ),
    };
    SessionTreeEntry {
        id: node.id,
        parent: node.parent,
        kind,
        preview: text,
        on_active_path,
        label: None,
        label_timestamp: None,
    }
}

fn content_preview(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. }
            | ContentBlock::TextBlob {
                preview: text,
                kind: TextBlobKind::Text,
                ..
            } => Some(text.as_str()),
            ContentBlock::ToolCall { name, .. } => Some(name.as_str()),
            ContentBlock::Image { .. } => Some("[image]"),
            _ => None,
        })
        .flat_map(|text| text.chars().chain(std::iter::once(' ')))
        .take(MAX_PREVIEW_CHARS)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn shorten(text: &str) -> String {
    text.chars().take(MAX_PREVIEW_CHARS).collect()
}

pub(crate) fn label_preview(text: &str) -> String {
    let mut preview = String::new();
    for ch in text.chars().filter(|ch| !ch.is_control()) {
        if preview.len() + ch.len_utf8() > MAX_TREE_LABEL_BYTES {
            break;
        }
        preview.push(ch);
    }
    preview
}
