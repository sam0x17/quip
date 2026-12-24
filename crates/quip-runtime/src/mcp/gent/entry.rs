//! Only a direct, authenticated Gent response on the current native slot
//! may offer private entry. No terminal command is taken from MCP output.
use super::{
    Registration,
    reviews::{Answer, Pending},
    secrets::{self, AdmissionError, Identity, Offer, Receipt, Request},
};
use crate::mcp::{
    Cancellation, Chat, McpEndpoint, McpServerSettings, McpSession, Outcome, Slot, ToolContext,
    ToolError, ToolResult, TurnTools, refusal, registration::eligible_for,
};
use quip_types::{CommandId, GentSecretDecision as Decision, GentSecretLaunch, GentSecretReview};
use serde_json::{Value, json};
use std::time::Duration;

const IDENTITY: &str = "mcp__gent__gent_identity";
pub(in crate::mcp) const UNAVAILABLE: &str = "Gent private entry needs an enabled native Gent binding in this saved chat. Do not ask for the value in chat.";
const UNKNOWN: &str = "Gent could not verify the result. Check status with the original arguments on the same registration. Never create a replacement request automatically.";
const REFUSED: &str = "The Gent operation did not run. Check tool availability and the original public arguments. Never include the value or automatically create a replacement request.";
const CONSENT: &str = "This call could not verify approval. Sending to another chat requires direct approval on the submitting terminal. Never collect the value locally.";
const DECLINED: &str = "The user declined this transfer. Stop. Do not ask again, create another request or collect the value locally.";
const FULL: &str =
    "Too many recent private requests. Wait for them to expire. Do not create another request.";

pub(in crate::mcp) fn secret_tool(name: &str) -> Option<&str> {
    let (_, raw) = name.strip_prefix("mcp__")?.split_once("__")?;
    reserved(raw).then_some(raw)
}

pub(in crate::mcp) fn reserved(raw: &str) -> bool {
    matches!(
        raw,
        "gent_secret_request" | "gent_secret_prepare" | "gent_secret_accept"
    )
}

fn now() -> u64 {
    crate::now_ms() / 1000
}

enum Review {
    Manual,
    Check,
    Skipped,
    Lost,
}

enum DispatchError {
    Refused,
    Uncertain,
}

#[derive(PartialEq, Eq)]
pub(in crate::mcp) struct Transfer {
    identity: Identity,
    request: Request,
    target: Registration,
}

impl Offer {
    fn review(&self, authorize: bool) -> GentSecretReview {
        GentSecretReview {
            id: CommandId::new(),
            request_id: self.request_id.clone(),
            purpose: self.purpose.clone(),
            chat_id: self.chat_id.clone(),
            node_id: self.node_id.clone(),
            node_name: self.node_name.clone(),
            registration_generation: self.registration_generation,
            expires_at: self.expires_at,
            recipient: self.recipient.clone(),
            authorize,
        }
    }

    fn launch(&self, target: &Registration) -> GentSecretLaunch {
        let (executable, home) = target.paths();
        GentSecretLaunch {
            binary: target.binary(),
            executable: executable.into(),
            home: home.into(),
            request_id: self.request_id.clone(),
            chat_id: self.chat_id.clone(),
            node_id: self.node_id.clone(),
            registration_generation: self.registration_generation,
            expires_at: self.expires_at,
        }
    }
}

/// All calls, including status reads, stay under the original slot lock.
/// Only public identifiers may cross the terminal review channel.
struct Call<'a> {
    turn: &'a TurnTools,
    slot: &'a Slot,
    chat: &'a Chat,
    name: &'a str,
    arguments: &'a Value,
    context: &'a ToolContext,
    cancel: &'a Cancellation,
    target: Registration,
    config: &'a McpServerSettings,
    endpoint: &'a McpEndpoint,
    request: Request,
}

impl TurnTools {
    pub(in crate::mcp) async fn call_gent(
        &self,
        name: &str,
        raw: &str,
        arguments: &Value,
        context: &ToolContext,
        cancel: &Cancellation,
    ) -> Result<ToolResult, ToolError> {
        let Some(request) = secrets::parse(raw, arguments).filter(|r| r.valid_time(now())) else {
            return refusal(
                "Use a Gent UUIDv7 request ID and only the documented public fields. Never include the value.",
            );
        };
        let Some(chat) = self.chat.get() else {
            return refusal(UNAVAILABLE);
        };
        let Some(slot) = chat.existing_slot("gent") else {
            return refusal(UNAVAILABLE);
        };
        let mut open = tokio::select! {
            biased;
            _ = cancel.cancelled() => return refusal(UNAVAILABLE),
            open = slot.open.lock() => open,
        };
        let Some(entry) = open.as_mut() else {
            return refusal(UNAVAILABLE);
        };
        let Some(target) = self.gent.candidate(&self.settings) else {
            return refusal(UNAVAILABLE);
        };
        if !entry
            .gent
            .as_ref()
            .is_some_and(|start| start.same_target(&target))
            || !target.matches(&entry.config)
            || !entry
                .session
                .offered_tools()
                .any(|pair| pair == (name, raw))
            || !entry
                .session
                .offered_tools()
                .any(|pair| pair == (IDENTITY, "gent_identity"))
        {
            return refusal(UNAVAILABLE);
        }
        let call = Call {
            turn: self,
            slot: &slot,
            chat,
            name,
            arguments,
            context,
            cancel,
            target,
            config: &entry.config,
            endpoint: &entry.endpoint,
            request,
        };
        let result = call.run(&mut entry.session).await;
        entry.last_used = self.clock.now();
        let failed = result.as_ref().map_or(true, |r| r.is_error);
        self.record(
            &chat.health,
            "gent",
            &entry.config,
            entry.session.is_connected(),
            Outcome::Called(
                failed.then(|| "Gent private request could not be confirmed".to_owned()),
            ),
        );
        result
    }
}

impl Call<'_> {
    fn current(&self) -> bool {
        let turn = self.turn;
        !self.cancel.is_cancelled()
            && !self.slot.retired()
            && self.slot.offers(turn.lease, self.name)
            && self.slot.offers(turn.lease, IDENTITY)
            && !turn.project_defines("gent")
            && turn.permission_matches("gent", self.config, self.endpoint)
            && turn.gent.candidate(&turn.settings).as_ref() == Some(&self.target)
    }

    async fn permitted(&self) -> bool {
        let Some((journal, paths)) = &self.turn.native else {
            return false;
        };
        let McpEndpoint::Stdio { environment, .. } = self.endpoint else {
            return false;
        };
        let has = |key: &str, value: &std::ffi::OsStr| {
            environment.iter().any(|(k, v)| k == key && v == value)
        };
        has("QUIP_SESSION_ID", self.turn.session.to_string().as_ref())
            && has("QUIP_CONFIG_HOME", paths.config.as_os_str())
            && has("QUIP_HOME", paths.state.as_os_str())
            && has("QUIP_MCP_SCOPE", "chat".as_ref())
            && eligible_for(
                journal,
                &self.turn.settings,
                self.turn.session,
                &paths.config,
                Some((self.turn.lease, self.name)),
            )
            .await
            && self.current()
    }

    async fn identity(&self, session: &mut McpSession) -> Option<Identity> {
        if !self.permitted().await {
            return None;
        }
        let text = session
            .call_advertised_text_if(IDENTITY, &json!({}), self.context, self.cancel, || {
                self.current()
            })
            .await
            .ok()?;
        secrets::identity(&text)
    }

    async fn checked(&self, session: &mut McpSession, id: &Identity) -> bool {
        self.identity(session).await.as_ref() == Some(id) && self.permitted().await
    }

    async fn answer(
        &self,
        session: &McpSession,
        pending: &mut Pending,
        offer: &Offer,
    ) -> Option<Answer> {
        let remaining = offer.expires_at.checked_sub(now())?.min(360);
        let deadline = tokio::time::sleep(Duration::from_secs(remaining));
        tokio::pin!(deadline);
        // Withdraw the review if configuration, permissions or the native
        // process change during entry. This sends no extra MCP requests.
        loop {
            tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return None,
                _ = self.slot.retired.cancelled() => return None,
                _ = &mut deadline => return None,
                answer = pending.next() => return answer.filter(|_| self.current() && now() < offer.expires_at),
                _ = tokio::time::sleep(Duration::from_secs(1)) => {
                    if session.needs_discovery() || !self.permitted().await { return None; }
                }
            }
        }
    }

    async fn authorize(
        &self,
        session: &mut McpSession,
        id: &Identity,
    ) -> Result<Option<Transfer>, &'static str> {
        match self.request.admit(self.chat, now()) {
            Ok(()) => {}
            Err(AdmissionError::Declined) => return Err(DECLINED),
            Err(AdmissionError::Full) => return Err(FULL),
        }
        let Some(offer) = self.request.authorization(id) else {
            return Ok(None);
        };
        let transfer = Transfer {
            identity: id.clone(),
            request: self.request.clone(),
            target: self.target.clone(),
        };
        if self.chat.transfer.lock().expect("Gent transfer").as_ref() == Some(&transfer) {
            return Ok(None);
        }
        if offer.recipient.as_ref() == Some(&offer.chat_id) {
            return Err(CONSENT);
        }
        let Some(mut pending) =
            self.turn
                .reviews
                .ask(self.turn.session, self.turn.lease, offer.review(true))
        else {
            return Err(CONSENT);
        };
        let Some(answer) = self.answer(session, &mut pending, &offer).await else {
            return Err(CONSENT);
        };
        if answer.decision == Decision::Skip {
            self.request.decline(self.chat);
            let _ = answer.reply.send(None);
            return Err(DECLINED);
        }
        if answer.decision != Decision::Allow
            || !self.checked(session, id).await
            || now() >= offer.expires_at
            || !pending.active()
            || answer.reply.send(None).is_err()
        {
            return Err(CONSENT);
        }
        Ok(Some(transfer))
    }

    async fn dispatch(
        &self,
        session: &mut McpSession,
        id: &Identity,
    ) -> Result<Receipt, DispatchError> {
        let text = session
            .call_advertised_text_if(self.name, self.arguments, self.context, self.cancel, || {
                self.current()
            })
            .await
            .map_err(|error| {
                if error.effect_uncertain() {
                    DispatchError::Uncertain
                } else {
                    DispatchError::Refused
                }
            })?;
        // Once Gent may have acted, even an unusable receipt or a changed
        // registration requires reconciliation. Never echo the raw error.
        let receipt = self
            .request
            .receipt(id, self.target.paths().1, &text, now())
            .ok_or(DispatchError::Uncertain)?;
        if !self.checked(session, id).await {
            return Err(DispatchError::Uncertain);
        }
        Ok(receipt)
    }

    async fn review(&self, session: &mut McpSession, id: &Identity, offer: &Offer) -> Review {
        let Some(mut pending) =
            self.turn
                .reviews
                .ask(self.turn.session, self.turn.lease, offer.review(false))
        else {
            return Review::Manual;
        };
        let Some(mut answer) = self.answer(session, &mut pending, offer).await else {
            return Review::Lost;
        };
        if answer.decision == Decision::Open {
            // The helper checks and claims the pending request atomically.
            if !self.checked(session, id).await
                || now() >= offer.expires_at
                || !pending.active()
                || answer
                    .reply
                    .send(Some(Box::new(offer.launch(&self.target))))
                    .is_err()
            {
                return Review::Lost;
            }
            let Some(done) = self.answer(session, &mut pending, offer).await else {
                return Review::Lost;
            };
            answer = done;
        }
        let _ = answer.reply.send(None);
        match answer.decision {
            Decision::Done => Review::Check,
            Decision::Skip => Review::Skipped,
            _ => Review::Lost,
        }
    }

    async fn run(&self, session: &mut McpSession) -> Result<ToolResult, ToolError> {
        let Some(id) = self.identity(session).await else {
            return refusal(UNAVAILABLE);
        };
        let approved = match self.authorize(session, &id).await {
            Ok(approved) => approved,
            Err(reason) => return refusal(reason),
        };
        if !self.permitted().await {
            return refusal(UNAVAILABLE);
        }
        // Consume the local opportunity even on an uncertain dispatch. Gent's
        // durable created flag also covers eviction, reconnect and restart.
        let fresh = self.request.first_attempt(self.chat, now());
        let mut receipt = match self.dispatch(session, &id).await {
            Ok(receipt) => receipt,
            Err(DispatchError::Refused) => return refusal(REFUSED),
            Err(DispatchError::Uncertain) => return Err(ToolError::Uncertain(UNKNOWN.into())),
        };
        // Gent uses the same call to create and to check a request. Only
        // a validated receipt on the unchanged binding proves one exists.
        if let Some(transfer) = approved {
            *self.chat.transfer.lock().expect("Gent transfer") = Some(transfer);
        }
        if let Some(offer) = &receipt.offer {
            if !fresh {
                return refusal(UNKNOWN);
            }
            match self.review(session, &id, offer).await {
                Review::Manual => {}
                Review::Lost => return refusal(UNKNOWN),
                Review::Skipped => self.request.skip(self.chat),
                Review::Check => {
                    // Process exit cannot establish delivery. Only this
                    // status read may confirm it, never open another helper.
                    if !self.checked(session, &id).await {
                        return refusal(UNKNOWN);
                    }
                    let Some(status) = self.dispatch(session, &id).await.ok().filter(|s| {
                        s.result["created"] == false
                            && s.result["recipient"] == receipt.result["recipient"]
                    }) else {
                        return refusal(UNKNOWN);
                    };
                    receipt = status;
                }
            }
        }
        if receipt.result["state"] == "pending" && self.request.skipped(self.chat) {
            receipt
                .result
                .as_object_mut()
                .expect("status object")
                .remove("command");
            receipt.result["next_action"] = "The user skipped entry. Stop and let the pending request expire. Do not prompt again.".into();
        }
        Ok(ToolResult::text(receipt.result.to_string()))
    }
}
