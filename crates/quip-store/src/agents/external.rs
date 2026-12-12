//! External mail (gent-host): one message from outside Quip, accepted into
//! one chat's mailbox as waking mail from and to the chat itself, in the
//! transaction that publishes it. Its mail ID derives from the chat and the
//! sender's message ID, so the `mail` row's primary key is the durable
//! duplicate check and `agent_mail.delivery` the receipt a resend repeats.

use super::*;

impl Store {
    /// Accept `request` into its chat's mailbox under `policy`, or say why
    /// not. A refusal and a duplicate write nothing.
    pub fn deliver_external(
        &mut self,
        request: &ExternalMailRequest,
        policy: &AgentPolicy,
        now: TimestampMs,
    ) -> Result<ExternalMailOutcome> {
        sql_integer(now)?;
        let limits = self.limits;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let outcome = deliver(&tx, self.path.as_deref(), &limits, policy, request, now)?;
        if matches!(&outcome, ExternalMailOutcome::Accepted(receipt) if !receipt.duplicate) {
            tx.commit()?;
        }
        Ok(outcome)
    }

    /// Where external mail `mail` to `session` stands now, as its inbox
    /// shows it under `view`.
    pub fn external_mail_state(
        &self,
        session: SessionId,
        mail: MailId,
        view: MailView,
        now: TimestampMs,
    ) -> Result<Option<MailState>> {
        let snapshot = self.connection.unchecked_transaction()?;
        if !schema_available(&snapshot)? {
            return Ok(None);
        }
        surfaces::mail_state(&snapshot, session, mail, view, &self.limits, now)
    }

    /// Whether `session`'s newest one-turn answer run read mail from outside
    /// Quip, and if so whether any of it expects a reply: `None` when it
    /// read none. The turn a busy answer run owes words its instruction
    /// from this, since that mail grants no authority and its reply could
    /// not be sent from the answer run. The bound is generous: mail read
    /// in the same millisecond the run began counts as read by it.
    pub fn answer_run_external_mail(&self, session: SessionId) -> Result<Option<bool>> {
        if !schema_available(&self.connection)? {
            return Ok(None);
        }
        let read: Option<bool> = self.connection.query_row(
            "SELECT max(coalesce(json_extract(a.record, '$.external.expects_reply'), 0))
             FROM mail m JOIN agent_mail a ON a.id = m.id
                 JOIN mailbox_cursors b ON b.session_id = m.recipient
             WHERE m.recipient = ?1 AND json_extract(a.record, '$.origin') = 'external'
               AND m.sequence <= b.consumed
               AND m.sequence > coalesce((
                   SELECT json_extract(e.event, '$.data.through') FROM events e
                   WHERE e.session_id = ?1
                     AND json_extract(e.event, '$.type') = 'mail_consumed'
                     AND e.recorded_at < (SELECT t.started_at FROM agent_turns t
                                          WHERE t.session_id = ?1 AND t.kind = 'answer'
                                          ORDER BY t.started_at DESC LIMIT 1)
                   ORDER BY e.sequence DESC LIMIT 1), 0)",
            [session.to_string()],
            |row| row.get(0),
        )?;
        Ok(read)
    }

    /// The run that external mail `mail` started, or the live mail-started
    /// run of `session` that reads it, when there is one.
    pub fn external_mail_run(&self, session: SessionId, mail: MailId) -> Result<Option<RunId>> {
        if !schema_available(&self.connection)? {
            return Ok(None);
        }
        if let Some(run) = started_run(&self.connection, session, mail)? {
            return Ok(Some(run));
        }
        let live: Option<String> = self
            .connection
            .query_row(
                "SELECT t.run_id FROM agent_turns t JOIN runs r ON r.id = t.run_id
                 WHERE t.session_id = ?1 AND t.settled = 0 AND t.mail_started = 1
                   AND r.state IN ('running','waiting')
                   AND EXISTS(SELECT 1 FROM agent_mail a WHERE a.id = ?2
                              AND a.accepted_at <= t.started_at)",
                params![session.to_string(), mail.to_string()],
                |row| row.get(0),
            )
            .optional()?;
        live.map(|raw| turns::parse_run_id(&raw)).transpose()
    }
}

/// The mail ID a message `message_id` to `session` always takes.
pub fn external_mail_id(session: SessionId, message_id: uuid::Uuid) -> MailId {
    let digest = Sha256::new()
        .chain_update(b"quip-external-mail\0")
        .chain_update(session.0.as_bytes())
        .chain_update(message_id.as_bytes())
        .finalize();
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest[..16]);
    MailId(uuid::Builder::from_custom_bytes(bytes).into_uuid())
}

fn refused(refusal: ExternalMailRefusal, message: impl Into<String>) -> ExternalMailOutcome {
    ExternalMailOutcome::Refused {
        refusal,
        message: message.into(),
    }
}

fn deliver(
    c: &rusqlite::Transaction<'_>,
    path: Option<&Path>,
    limits: &MailLimits,
    policy: &AgentPolicy,
    request: &ExternalMailRequest,
    now: TimestampMs,
) -> Result<ExternalMailOutcome> {
    if let Err(problem) = check_external_label(&request.sender)
        .and_then(|()| check_external_body(&request.body))
        .and_then(|()| {
            if request.message_id.is_nil() {
                Err("the message id is the nil UUID".into())
            } else {
                Ok(())
            }
        })
    {
        return Ok(refused(ExternalMailRefusal::Invalid, problem));
    }
    let id = request.session_id;
    let chat = match session(c, id) {
        Ok(chat) => chat,
        Err(StoreError::NotFound { .. }) => {
            return Ok(refused(
                ExternalMailRefusal::NotFound,
                format!("No chat {id} in this state directory."),
            ));
        }
        Err(error) => return Err(error),
    };
    let mail_id = external_mail_id(id, request.message_id);
    let sender = ExternalMail {
        label: request.sender.clone(),
        message_id: request.message_id,
        expects_reply: request.expects_reply,
    };
    // A resend is answered before anything else is checked, so one sent
    // after the chat was deleted still gets its original receipt.
    if let Some(saved) = mail::lookup(c, mail_id)? {
        let same = saved.envelope.item.mail.to == id
            && saved.envelope.item.mail.body == request.body
            && saved.envelope.context.origin == AgentMailOrigin::External
            && saved.envelope.context.external.as_ref() == Some(&sender);
        if !same {
            return Ok(refused(
                ExternalMailRefusal::Conflict,
                format!(
                    "Message {} was already delivered to this chat with another sender, body or reply flag; nothing changed.",
                    request.message_id
                ),
            ));
        }
        let accepted_at = accepted_at(c, mail_id)?;
        let delivery = saved.envelope.delivery.unwrap_or_else(|| MailDelivery {
            decision: DeliveryDecision::Unknown,
            text: String::new(),
        });
        let run_id = started_run(c, id, mail_id)?;
        let mut receipt = receipt(request, mail_id, &delivery, run_id, accepted_at, true);
        receipt.state = surfaces::mail_state(c, id, mail_id, view(policy), limits, now)?;
        return Ok(ExternalMailOutcome::Accepted(receipt));
    }
    if c.query_row(
        "SELECT EXISTS(SELECT 1 FROM mail WHERE id = ?1)",
        [mail_id.to_string()],
        |row| row.get::<_, bool>(0),
    )? {
        return Ok(refused(
            ExternalMailRefusal::Conflict,
            format!(
                "Message {} matches mail this chat holds from another source; nothing changed.",
                request.message_id
            ),
        ));
    }
    if chat.archived {
        return Ok(refused(
            ExternalMailRefusal::Archived,
            format!(
                "{} was deleted at {} and cannot receive mail.",
                session_label(c, id)?,
                crate::transfer::utc(chat.updated_at)
            ),
        ));
    }
    if !schema_available(c)? {
        schema::activate_agents(c, path)?;
    }
    let agent = find_agent(c, id)?;
    if let Some(agent) = agent
        .as_ref()
        .filter(|agent| agent.state == AgentState::Cancelled)
    {
        return Ok(refused(
            ExternalMailRefusal::Cancelled,
            format!(
                "{} was cancelled at {} and cannot receive mail.",
                session_label(c, id)?,
                crate::transfer::utc(agent.updated_at)
            ),
        ));
    }
    // A child chat with no agent never takes a turn of its own.
    if chat.parent_id.is_some() && agent.is_none() {
        return Ok(refused(
            ExternalMailRefusal::NotDeliverable,
            format!(
                "{} is a child chat without an agent and cannot receive mail.",
                session_label(c, id)?
            ),
        ));
    }
    let unread = mail::waking_unread(c, id)?;
    let cap = policy.max_pending_mail.get();
    if unread >= u64::from(cap) {
        return Ok(refused(
            ExternalMailRefusal::MailboxFull,
            format!(
                "{} has {unread} unread messages (limit {cap}). Send again after it reads them.",
                session_label(c, id)?
            ),
        ));
    }
    let mail = AgentMail {
        id: mail_id,
        from: id,
        to: id,
        reply_to: None,
        kind: MailKind::Update,
        body: request.body.clone(),
        attachments: Vec::new(),
    };
    let mut context = AgentMailContext::new(mail_id, mail_id, AgentMailOrigin::External);
    context.external = Some(sender);
    let decided = delivery::decide(c, limits, policy, &mail, &context, now)?;
    let live = commands::live_run(c, id)?;
    // An imported chat starts a run only for a turn the user starts, which
    // appends the user's own message to the imported history, so mail that
    // would wake it waits for that turn instead.
    let imported = crate::legacy_import::is_imported_session(c, id)?;
    let decision = match decided.decision {
        DeliveryDecision::Wake | DeliveryDecision::Deferred { .. } if imported => {
            DeliveryDecision::Queued
        }
        decision => decision,
    };
    let delivery = MailDelivery {
        text: text(&decision, imported),
        decision,
    };
    let first_event = increment(last_sequence(c)?)?;
    mail::insert(c, &mail, context, Some(&delivery), first_event, now)?;
    // The live run reads mail at its next model request; a stopped run
    // holds it.
    let run_id = match delivery.decision {
        DeliveryDecision::Boundary | DeliveryDecision::Held { .. } => live.map(|run| run.id),
        _ => None,
    };
    let mut receipt = receipt(request, mail_id, &delivery, run_id, now, false);
    receipt.state = surfaces::mail_state(c, id, mail_id, view(policy), limits, now)?;
    Ok(ExternalMailOutcome::Accepted(receipt))
}

/// How the inbox reads mail under `policy`.
fn view(policy: &AgentPolicy) -> MailView {
    MailView {
        engine_available: policy.engine_available,
        paused_root: policy.paused_root,
    }
}

fn receipt(
    request: &ExternalMailRequest,
    mail_id: MailId,
    delivery: &MailDelivery,
    run_id: Option<RunId>,
    accepted_at: TimestampMs,
    duplicate: bool,
) -> ExternalMailReceipt {
    let (reason, deferred_until) = match &delivery.decision {
        DeliveryDecision::Held { reason } => (Some(reason.clone()), None),
        DeliveryDecision::Deferred { until } => (None, Some(*until)),
        _ => (None, None),
    };
    ExternalMailReceipt {
        session_id: request.session_id,
        message_id: request.message_id,
        mail_id,
        disposition: ExternalDisposition::of(&delivery.decision),
        reason,
        deferred_until,
        run_id,
        accepted_at,
        duplicate,
        text: delivery.text.clone(),
        state: None,
    }
}

/// What the sender reads about its message: where the chat stands. It
/// never names the chat, so a host that relays it shares no chat title.
fn text(decision: &DeliveryDecision, imported: bool) -> String {
    match decision {
        DeliveryDecision::Wake => "Delivered; the chat starts a turn to read it.".to_owned(),
        DeliveryDecision::Boundary => {
            "Delivered; the chat's running turn reads it before its next model request.".to_owned()
        }
        DeliveryDecision::Deferred { until } => format!(
            "Delivered; a rate limit holds the turn it starts until {}.",
            crate::transfer::utc(*until)
        ),
        DeliveryDecision::Queued if imported => "Delivered; the chat was imported, so mail starts no turn in it: it reads it at the next turn the user starts.".to_owned(),
        DeliveryDecision::Queued | DeliveryDecision::Unknown => {
            "Delivered; the chat reads it at its next turn.".to_owned()
        }
        DeliveryDecision::Held { reason } => {
            let why = match reason {
                HoldReason::EngineStopped => "the engine is stopped".to_owned(),
                HoldReason::UserPaused => "the chat is paused by the user".to_owned(),
                HoldReason::UnknownEffect => {
                    "the chat waits for the user to reconcile a tool call".to_owned()
                }
                HoldReason::Blocked { reason } => format!("the chat is blocked ({reason})"),
                HoldReason::Interrupted => {
                    "the chat was interrupted and waits for the user to resume it".to_owned()
                }
                HoldReason::RecipientBroken { reason } => {
                    format!("the chat could not take a turn ({reason})")
                }
                HoldReason::ChainLimit => "its exchange reached its answer limit".to_owned(),
                HoldReason::Unknown => "of a reason this build does not know".to_owned(),
            };
            format!("Delivered and held because {why}; the chat reads it when that ends.")
        }
    }
}

/// The run whose turn external mail `mail` started.
fn started_run(c: &Connection, session: SessionId, mail: MailId) -> Result<Option<RunId>> {
    let run: Option<String> = c
        .query_row(
            "SELECT run_id FROM agent_turns
             WHERE session_id = ?1 AND json_extract(cause, '$.mail') = ?2
             ORDER BY started_at LIMIT 1",
            params![session.to_string(), mail.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    run.map(|raw| turns::parse_run_id(&raw)).transpose()
}

fn accepted_at(c: &Connection, mail: MailId) -> Result<TimestampMs> {
    let at: Option<i64> = c.query_row(
        "SELECT accepted_at FROM agent_mail WHERE id = ?1",
        [mail.to_string()],
        |row| row.get(0),
    )?;
    Ok(at.map_or(0, |at| at.max(0) as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mail_ids_are_stable_and_distinct_per_chat_and_message() {
        let (a, b) = (SessionId::new(), SessionId::new());
        let message = uuid::Uuid::now_v7();
        assert_eq!(external_mail_id(a, message), external_mail_id(a, message));
        assert_ne!(external_mail_id(a, message), external_mail_id(b, message));
        assert_ne!(
            external_mail_id(a, message),
            external_mail_id(a, uuid::Uuid::now_v7())
        );
        // Another tag than status mail's.
        assert_ne!(
            external_mail_id(a, message),
            notices::derived_id(a, a, &message.to_string())
        );
    }
}
