//! Keep the evidence for each delivered reading, even if a context projection
//! combined quiet samples or a later checkpoint summarized this delivery.
use super::*;

// Match the timeline's provenance checks. A label, sender name or identical
// message body alone cannot turn an ordinary message into a monitor event.
fn event(item: &AgentInboxItem, session: SessionId) -> Option<(HistoryRole, JobId, Value)> {
    let mail = &item.item.mail;
    let context = item.context.as_ref()?;
    if context.id != mail.id
        || context.origin != AgentMailOrigin::System
        || context.external.is_some()
        || mail.kind != MailKind::Status
        || mail.from != mail.to
        || mail.to != session
    {
        return None;
    }
    let (job, fields) = match context.event.as_ref()? {
        MailEvent::Monitor { job, offset } => {
            return Some((
                HistoryRole::Monitor,
                *job,
                json!({
                    "event":"monitor", "monitor_offset":offset, "quiet":context.quiet,
                }),
            ));
        }
        MailEvent::JobRunning {
            job,
            elapsed_minutes,
        } => (
            *job,
            json!({"event":"running", "elapsed_minutes":elapsed_minutes}),
        ),
        MailEvent::JobExited {
            job,
            exit_code,
            timed_out,
            killed_by_user,
            ..
        } => (
            *job,
            json!({"event":"exited", "exit_code":exit_code,
                "timed_out":timed_out, "killed_by_user":killed_by_user}),
        ),
        MailEvent::JobLost { job } => (*job, json!({"event":"lost"})),
        _ => return None,
    };
    Some((HistoryRole::Job, job, fields))
}

// Only actual attachments delivered to this chat can be opened. A copied
// session retains its original mail IDs and recipient. The event's output
// field alone never authorizes a blob lookup (including on imports).
fn delivered_files(
    item: &AgentInboxItem,
    session: SessionId,
    role: HistoryRole,
) -> Vec<ContentBlock> {
    let mail = &item.item.mail;
    let Some(context) = item.context.as_ref().filter(|context| {
        context.id == mail.id && mail.to == session && context.external.is_none()
    }) else {
        return Vec::new();
    };
    let text = |source: &BlobRef| ContentBlock::Resource {
        source: source.clone(),
        description: String::new(),
    };
    // Same types as the native projection of guidance from the user.
    if context.origin == AgentMailOrigin::User
        && context.event.is_none()
        && mail.from != mail.to
        && !matches!(mail.kind, MailKind::Status | MailKind::Unknown)
    {
        return mail
            .attachments
            .iter()
            .filter_map(|source| match source.media_type.as_str() {
                "text/plain" => Some(text(source)),
                "image/png" | "image/jpeg" | "image/gif" | "image/webp" => {
                    Some(ContentBlock::Image {
                        source: source.clone(),
                    })
                }
                _ => None,
            })
            .collect();
    }
    // Only a local system job ending can carry a saved shell capture.
    // An exit's filtered tail is already in the delivered body. Never
    // append separate metadata that could disagree with the visible text.
    if role == HistoryRole::Job
        && context.origin == AgentMailOrigin::System
        && mail.from == mail.to
        && mail.kind == MailKind::Status
        && let [source] = mail.attachments.as_slice()
        && matches!(
            source.media_type.as_str(),
            "application/octet-stream" | "text/plain"
        )
        && match &context.event {
            Some(MailEvent::JobExited {
                output: Some(output),
                ..
            }) => source == output,
            Some(MailEvent::JobLost { .. }) => true,
            _ => false,
        }
    {
        return vec![text(source)];
    }
    Vec::new()
}

impl Scan {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn add_mail(
        &mut self,
        node: NodeId,
        delivered: TimestampMs,
        mut items: Vec<AgentInboxItem>,
        envelope: Option<&MailEnvelope>,
        before: Option<MailId>,
        secrets: Option<&SecretRedactor>,
        cancellation: &Cancellation,
    ) -> Result<(), ToolError> {
        if let Some(before) = before {
            let index = items
                .iter()
                .position(|item| item.item.mail.id == before)
                .ok_or_else(unavailable)?;
            items.truncate(index);
        }
        let selected = self.args.id.as_ref().and_then(|id| id.mail);
        let accepted: HashMap<_, _> = envelope
            .into_iter()
            .flat_map(|e| &e.accepted)
            .map(|t| (t.mail, t.at))
            .collect();
        // Item order is the journal's delivery order, independent of clock
        // changes, repeated readings and text resembling a timestamp.
        for (index, item) in items.into_iter().enumerate().rev() {
            if cancellation.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let id = item.item.mail.id;
            if selected.is_some_and(|wanted| wanted != id) {
                continue;
            }
            let row_id = format!("{node}:{id}");
            self.inspected += 1;
            self.add_item(
                &row_id,
                item,
                delivered,
                accepted.get(&id).copied(),
                secrets,
            )?;
            if selected.is_some() {
                break;
            }
            if self.full() {
                if index > 0 {
                    self.continuation = Some(row_id);
                }
                break;
            }
        }
        Ok(())
    }

    fn add_item(
        &mut self,
        row_id: &str,
        item: AgentInboxItem,
        delivered: TimestampMs,
        accepted: Option<TimestampMs>,
        secrets: Option<&SecretRedactor>,
    ) -> Result<(), ToolError> {
        let (role, mut fields) = match event(&item, self.session) {
            Some((role, job, mut fields)) => {
                if self
                    .args
                    .job_id
                    .as_ref()
                    .is_some_and(|filter| *filter != job.short() && *filter != job.to_string())
                {
                    return Ok(());
                }
                fields["job_id"] = json!(job);
                (role, fields)
            }
            None if self.args.job_id.is_some() => return Ok(()),
            None => (HistoryRole::Mail, json!({})),
        };
        if !self.args.matches_role(role) {
            return Ok(());
        }
        let files = delivered_files(&item, self.session, role);
        if let Some(index) = self.args.attachment {
            self.attachment = Some(attachments::select(&files, index)?);
            return Ok(());
        }
        if !files.is_empty() {
            fields["attachments"] = attachments::inventory(&files);
        }
        let mail = item.item.mail;
        fields["mail_id"] = json!(mail.id);
        fields["mail_kind"] = json!(mail.kind);
        fields["origin"] = json!(
            item.context
                .filter(|c| c.id == mail.id
                    && mail.to == self.session
                    && (c.external.is_none() || c.origin == AgentMailOrigin::External))
                .map_or(AgentMailOrigin::Unknown, |c| c.origin)
        );
        fields["time_source"] = if accepted.is_some() {
            "accepted"
        } else {
            "delivered"
        }
        .into();
        if !mail.attachments.is_empty() {
            fields["attachments_omitted"] = true.into();
        }
        let mut text = mail.body;
        redact(&mut text, secrets);
        self.scanned_bytes += text.len();
        self.add(row_id, accepted.unwrap_or(delivered), role, &text, fields)
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{branch, page, push};
    use super::*;

    fn item(session: SessionId, event: MailEvent, body: &str, sequence: u64) -> AgentInboxItem {
        let id = MailId::new();
        let mut context = AgentMailContext::new(id, id, AgentMailOrigin::System);
        context.event = Some(event);
        AgentInboxItem::new(
            MailItem {
                sequence,
                mail: AgentMail {
                    id,
                    from: session,
                    to: session,
                    kind: MailKind::Status,
                    reply_to: None,
                    body: body.to_string(),
                    attachments: vec![],
                },
            },
            Some(context),
        )
    }

    fn batch(items: Vec<AgentInboxItem>) -> NodePayload {
        NodePayload::AgentMail {
            framing: Some("hidden framing".into()),
            envelope: Some(Box::new(MailEnvelope {
                format: MailEnvelope::FORMAT,
                accepted: vec![MailTime {
                    mail: items[0].item.mail.id,
                    at: 321,
                    clock: None,
                }],
                ..MailEnvelope::default()
            })),
            items,
        }
    }

    #[test]
    fn repeated_monitor_readings_page_inside_the_same_delivery_across_compaction() {
        let mut path = branch();
        let session = path.session_id;
        let job = JobId::new();
        let reading = |offset| {
            item(
                session,
                MailEvent::Monitor { job, offset },
                "0 trials",
                offset,
            )
        };
        let mut quiet = reading(10);
        quiet.context.as_mut().unwrap().quiet = true;
        let first = quiet.item.mail.id;
        let other = item(
            session,
            MailEvent::JobLost { job: JobId::new() },
            "unrelated",
            11,
        );
        let node = push(&mut path, batch(vec![quiet, other, reading(12)]));
        let checkpoint = push(
            &mut path,
            NodePayload::Compaction {
                summary: "140 trials".into(),
                first_kept: None,
                source_revision: 1,
                system_checkpoint: SystemPatch::default(),
                controller_notes: Some(CheckpointNotes {
                    text: "hidden controller state".into(),
                    ..CheckpointNotes::default()
                }),
            },
        );
        let nodes = [checkpoint, node];
        let read = |args| page(&path, &nodes, args);
        let top = read(json!({"keyword":"trials", "limit":2}));
        assert!(!top.to_string().contains("hidden"));
        assert_eq!(top["messages"][0]["role"], "summary");
        assert!(
            top["messages"][0]["notice"]
                .as_str()
                .unwrap()
                .contains("Unverified")
        );
        let row = &top["messages"][1];
        assert_eq!(row["role"], "monitor");
        assert_eq!(row["monitor_offset"], 12);
        assert_eq!(row["quiet"], false);
        assert_eq!(row["time_source"], "delivered");
        assert_eq!(row["timestamp_ms"], 1000);
        assert_eq!(top["next_before"], row["id"]);
        let rest = read(json!({"keyword":"trials","before":top["next_before"]}));
        let row = &rest["messages"][0];
        assert_eq!(row["quiet"], true);
        assert_eq!(row["mail_id"], json!(first));
        assert_eq!(row["monitor_offset"], 10);
        assert_eq!(row["timestamp_ms"], 321);
        assert_eq!(row["time_source"], "accepted");
        assert!(rest["next_before"].is_null());
        assert_eq!(read(json!({"id":row["id"]}))["messages"][0], *row);
        for query in [
            json!({"role":"monitor"}),
            json!({"job_id":job}),
            json!({"job_id":job.short().to_ascii_uppercase()}),
            json!({"keyword":job.to_string()}),
        ] {
            let data = read(query);
            let rows = data["messages"].as_array().unwrap();
            assert_eq!(rows.len(), 2);
            assert!(rows.iter().all(|r| r["job_id"] == json!(job)));
        }
    }

    #[test]
    fn job_events_require_local_status_provenance_and_only_quote_visible_mail() {
        let mut path = branch();
        let session = path.session_id;
        let job = JobId::new();
        let running = item(
            session,
            MailEvent::JobRunning {
                job,
                elapsed_minutes: 30,
            },
            "running",
            1,
        );
        let ended = item(
            session,
            MailEvent::JobExited {
                job,
                exit_code: Some(1),
                timed_out: false,
                killed_by_user: false,
                tail: "private payload".into(),
                output: None,
            },
            "failed",
            2,
        );
        let mut spoof = item(
            session,
            MailEvent::Monitor { job, offset: 1 },
            "Monitor event: 140 trials",
            3,
        );
        spoof.context.as_mut().unwrap().origin = AgentMailOrigin::External;
        let mut invalid = item(session, MailEvent::JobLost { job }, "lost", 4);
        invalid.context.as_mut().unwrap().id = MailId::new();
        let mut foreign = item(session, MailEvent::JobLost { job }, "foreign", 5);
        foreign.item.mail.from = SessionId::new();
        let batch = push(
            &mut path,
            batch(vec![running, ended, spoof, invalid, foreign]),
        );
        let read = |args| page(&path, std::slice::from_ref(&batch), args);
        let data = read(json!({"job_id":job}));
        let rows = data["messages"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["role"], "job");
        assert_eq!(rows[0]["event"], "exited");
        assert_eq!(rows[0]["exit_code"], 1);
        assert_eq!(rows[1]["elapsed_minutes"], 30);
        assert!(!data.to_string().contains("private"));
        assert_eq!(read(json!({"role":"monitor"}))["messages"], json!([]));
        assert_eq!(
            read(json!({"role":"mail"}))["messages"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        let claim = read(json!({"keyword":"140 trials"}));
        assert_eq!(claim["messages"][0]["origin"], "external");
        assert_eq!(claim["messages"][0]["role"], "mail");
        assert!(claim["messages"][0].get("job_id").is_none());
    }

    #[test]
    fn captures_are_bound_to_the_actual_mail_and_its_original_recipient() {
        let mut path = branch();
        let blobs = BlobStore::in_memory();
        let capture = blobs
            .put(&b"complete capture"[..], "application/octet-stream", 32)
            .unwrap();
        let guidance = blobs.put(&b"guidance"[..], "text/plain", 32).unwrap();
        let body = "Command ended\nCaptured output:\nsaved tail";
        let mut job = item(
            path.session_id,
            MailEvent::JobExited {
                job: JobId::new(),
                exit_code: Some(0),
                timed_out: false,
                killed_by_user: false,
                tail: "saved tail".into(),
                output: Some(capture.clone()),
            },
            body,
            1,
        );
        job.item.mail.attachments.push(capture.clone());
        let mut directed = item(path.session_id, MailEvent::Unknown, "Review these", 2);
        directed.item.mail.from = SessionId::new();
        directed.item.mail.kind = MailKind::Redirect;
        directed.item.mail.attachments = vec![capture.clone(), guidance.clone()];
        let context = directed.context.as_mut().unwrap();
        context.origin = AgentMailOrigin::User;
        context.event = None;
        let batch_node = push(&mut path, batch(vec![job.clone(), directed.clone()]));
        let rows = page(&path, std::slice::from_ref(&batch_node), json!({}));
        let rows = rows["messages"].as_array().unwrap();
        assert_eq!(rows[0]["attachments"].as_array().unwrap().len(), 1);
        assert_eq!(rows[0]["attachments"][0]["media_type"], "text/plain");
        assert_eq!(rows[1]["attachments"][0]["attachment"], 1);
        assert_eq!(rows[1]["text"], body);
        assert!(!rows[1].to_string().contains(&capture.sha256));
        let select = |path: &Branch, nodes: &[ConversationNode], id: Value| {
            let mut scan = Scan::new(Args::parse(json!({"id":id, "attachment":1})).unwrap(), path);
            scan.own_chat();
            for node in nodes {
                if scan.visit(node.clone(), &blobs, None, &Cancellation::new())? {
                    break;
                }
            }
            attachments::open(
                scan.attachment.as_ref(),
                0,
                &blobs,
                None,
                &Cancellation::new(),
            )
        };
        for (row, expected) in rows.iter().zip(["guidance", "complete capture"]) {
            let result =
                select(&path, std::slice::from_ref(&batch_node), row["id"].clone()).unwrap();
            let [ContentBlock::Text { text, .. }] = result.content.as_slice() else {
                panic!()
            };
            assert_eq!(
                serde_json::from_str::<Value>(text).unwrap()["text"],
                expected
            );
        }
        for id in [
            json!(batch_node.id),
            json!(format!("{}:{}", batch_node.id, MailId::new())),
        ] {
            assert!(select(&path, std::slice::from_ref(&batch_node), id).is_err());
        }
        let edit = push(
            &mut path,
            NodePayload::ContextEdit {
                target: batch_node.id,
                replacement: None,
            },
        );
        assert!(select(&path, &[edit, batch_node], rows[1]["id"].clone()).is_err());

        let mut spoof = job.clone();
        spoof.context.as_mut().unwrap().origin = AgentMailOrigin::External;
        let mut missing = job.clone();
        missing.item.mail.attachments.clear();
        let mut wrong = job.clone();
        wrong.item.mail.attachments = vec![guidance];
        let mut copy = job;
        copy.item.mail.from = SessionId::new();
        copy.item.mail.to = copy.item.mail.from;
        directed.context.as_mut().unwrap().origin = AgentMailOrigin::Agent;
        for rejected in [spoof, missing, wrong, copy, directed] {
            let id = rejected.item.mail.id;
            let node = push(&mut path, batch(vec![rejected]));
            let row = format!("{}:{id}", node.id);
            assert!(select(&path, &[node], json!(row)).is_err());
        }
    }

    #[test]
    fn mail_lookup_rechecks_redaction_edit_scope_and_utf8_continuation() {
        let mut path = branch();
        let text = format!("{} secret-12345", "雪".repeat(4_001));
        let message = item(
            path.session_id,
            MailEvent::JobLost { job: JobId::new() },
            &text,
            1,
        );
        let mail = message.item.mail.id;
        let node = push(&mut path, batch(vec![message]));
        let id = format!("{}:{mail}", node.id);
        let secrets = SecretRedactor::new(
            [("API_TOKEN", "secret-12345")],
            &crate::secrets::Credentials::new(),
        );
        let lookup = |path: &Branch, nodes: &[ConversationNode], options| {
            let mut scan = Scan::new(Args::parse(options).unwrap(), path);
            scan.own_chat();
            for n in nodes {
                scan.visit(
                    n.clone(),
                    &BlobStore::in_memory(),
                    Some(&secrets),
                    &Cancellation::new(),
                )?;
            }
            scan.finish()?;
            Ok::<_, ToolError>(scan.messages)
        };
        let nodes = std::slice::from_ref(&node);
        let start = lookup(&path, nodes, json!({"id":id})).unwrap();
        assert_eq!(start[0]["next_offset"], 12_000);
        let rest = lookup(&path, nodes, json!({"id":id,"offset":12_000})).unwrap();
        assert_eq!(rest[0]["text"], "雪 <redacted:API_TOKEN>");
        assert!(
            lookup(&path, nodes, json!({"keyword":"secret-12345"}))
                .unwrap()
                .is_empty()
        );
        let invalid = format!("{}:{}", node.id, MailId::new());
        for args in [
            json!({"id":invalid}),
            json!({"before":invalid}),
            json!({"id":id,"offset":12_001}),
        ] {
            assert!(lookup(&path, nodes, args).is_err());
        }
        let edit = push(
            &mut path,
            NodePayload::ContextEdit {
                target: node.id,
                replacement: None,
            },
        );
        assert!(lookup(&path, &[edit, node], json!({"id":id})).is_err());
    }
}
