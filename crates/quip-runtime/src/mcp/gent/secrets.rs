//! Gent v1 secret entry. Decode the first native response directly. Nothing
//! from the raw response, including parse errors or instructions, is logged,
//! sent to a terminal or persisted without a field-specific check here.
use quip_types::SessionId;
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::{Value, json};
use std::path::Path;

#[cfg(test)]
mod tests;

const LIFETIME: u64 = 300;
const CLOCK_SKEW: u64 = 60;
const MAX_GENERATION: u64 = (1 << 53) - 1;
const INSTALLED: &str = "Gent installed a private file. Use only the path. Never read the value into chat. Verify application use separately.";

// The Gent transport uses canonical, nonzero UUIDs. Only request IDs must
// carry a timestamp. Chat and message IDs can be scoped UUIDs.
fn canonical(id: &str) -> Option<SessionId> {
    let parsed = id.parse::<SessionId>().ok()?;
    (!parsed.0.is_nil() && parsed.to_string() == id).then_some(parsed)
}

fn deadline(id: &str) -> Option<u64> {
    let uuid = canonical(id)?.0;
    if uuid.get_version_num() != 7 || uuid.as_bytes()[8] >> 6 != 2 {
        return None;
    }
    uuid.get_timestamp()?.to_unix().0.checked_add(LIFETIME)
}

fn purpose(s: &str) -> bool {
    (1..=48).contains(&s.len())
        && s.trim() == s
        && s.bytes().any(|b| b.is_ascii_alphanumeric())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b" ._/-".contains(&b))
}

// Match Gent's display restrictions. Never let direction overrides,
// line separators or terminal controls change the apparent destination.
fn printable(s: &str) -> bool {
    !s.trim().is_empty()
        && !s.chars().any(|c| {
            c.is_control()
                || matches!(
                    c,
                    '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
                )
        })
}

fn label(s: &str) -> bool {
    s.len() <= 128 && printable(s)
}

// Serde also accepts structs represented as positional arrays. Require named
// fields on the wire, and deserialize directly to detect duplicate fields.
fn decode<T: de::DeserializeOwned>(text: &str) -> Option<T> {
    if !text.trim_ascii_start().starts_with('{') {
        return None;
    }
    serde_json::from_str(text).ok()
}

fn object<'de, T: Deserialize<'de>, D: Deserializer<'de>>(d: D) -> Result<T, D::Error> {
    struct Object<T>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>> de::Visitor<'de> for Object<T> {
        type Value = T;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("an object")
        }
        fn visit_map<A: de::MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
            T::deserialize(de::value::MapAccessDeserializer::new(map))
        }
    }
    d.deserialize_map(Object(std::marker::PhantomData))
}

fn optional_object<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    object(d).map(Some)
}

// Optional fields are absent or have their actual type. Explicit nulls
// cannot stand for absent delivery details or an omitted recipient.
fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

#[derive(Clone, PartialEq, Eq)]
pub(in crate::mcp) struct Identity {
    cluster_id: String,
    chat_id: String,
    registration_generation: u64,
    node_id: String,
    node_name: String,
}

/// Compare only the registration, never changing inbox counters or timestamps.
pub(in crate::mcp) fn identity(text: &str) -> Option<Identity> {
    #[derive(Deserialize, PartialEq, Eq)]
    struct Agent {
        id: String,
        #[serde(default, deserialize_with = "present")]
        chat_id: Option<String>,
        provider: String,
        node_id: String,
        revoked: bool,
    }
    #[derive(Deserialize)]
    struct Route {
        mode: String,
    }
    #[derive(Deserialize)]
    struct Binding {
        #[serde(deserialize_with = "object")]
        agent: Agent,
        #[serde(default, deserialize_with = "optional_object")]
        chat: Option<Agent>,
        #[serde(deserialize_with = "object")]
        access_route: Route,
        cluster_id: String,
        registration_generation: u64,
        node_kind: String,
        node_name: String,
        node_suspended: bool,
        messaging_enabled: bool,
        transport_node: String,
        transport_node_name: String,
    }
    let binding: Binding = decode(text)?;
    let agent = binding.agent;
    if binding.access_route.mode != "native_stdio"
        || agent.provider != "quip"
        || agent.revoked
        || binding.node_kind != "native"
        || binding.node_suspended
        || !binding.messaging_enabled
        || agent.node_id != binding.transport_node
        || binding.node_name != binding.transport_node_name
        || !label(&binding.node_name)
        || !(1..=MAX_GENERATION).contains(&binding.registration_generation)
        || agent.chat_id.as_ref().is_some_and(|id| id != &agent.id)
        || binding.chat.is_some_and(|chat| chat != agent)
    {
        return None;
    }
    canonical(&agent.id)?;
    canonical(&agent.node_id)?;
    canonical(&binding.cluster_id)?;
    Some(Identity {
        cluster_id: binding.cluster_id,
        chat_id: agent.id,
        registration_generation: binding.registration_generation,
        node_id: agent.node_id,
        node_name: binding.node_name,
    })
}

#[derive(Clone, PartialEq, Eq)]
pub(in crate::mcp) struct Request {
    request_id: String,
    expires_at: u64,
    operation: Operation,
}

#[derive(Clone, PartialEq, Eq)]
enum Operation {
    Request {
        purpose: String,
        recipient: Option<String>,
    },
    Prepare {
        purpose: String,
        collector: String,
    },
    Accept,
}

pub(in crate::mcp) fn parse(raw: &str, arguments: &Value) -> Option<Request> {
    let args = arguments.as_object()?;
    let request_id = args.get("request_id")?.as_str()?;
    let expires_at = deadline(request_id)?;
    let public_purpose = || {
        args.get("purpose")?
            .as_str()
            .filter(|s| purpose(s))
            .map(str::to_owned)
    };
    let peer = |key: &str| {
        let id = args.get(key)?.as_str()?;
        canonical(id)?;
        Some(id.to_owned())
    };
    let operation = match (raw, args.len()) {
        ("gent_secret_request", 2 | 3) => Operation::Request {
            purpose: public_purpose()?,
            recipient: if args.len() == 3 {
                Some(peer("recipient")?)
            } else {
                None
            },
        },
        ("gent_secret_prepare", 3) => Operation::Prepare {
            purpose: public_purpose()?,
            collector: peer("collector")?,
        },
        ("gent_secret_accept", 1) => Operation::Accept,
        _ => return None,
    };
    Some(Request {
        request_id: request_id.to_owned(),
        expires_at,
        operation,
    })
}

pub(in crate::mcp) struct Offer {
    pub request_id: String,
    pub purpose: String,
    pub chat_id: String,
    pub registration_generation: u64,
    pub node_id: String,
    pub node_name: String,
    pub expires_at: u64,
    pub recipient: Option<String>,
}

pub(in crate::mcp) struct Receipt {
    pub result: Value,
    pub offer: Option<Offer>,
}

/// One row per request until expiry. Declining stops the transfer here.
/// Skipping entry still permits status checks on the existing Gent request.
pub(in crate::mcp) struct EntryAttempt {
    expires_at: u64,
    state: EntryState,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryState {
    Reserved,
    Dispatched,
    Declined,
    Skipped,
}

impl EntryAttempt {
    pub(in crate::mcp) fn live(&self, now: u64) -> bool {
        self.expires_at > now
    }
}

pub(super) enum AdmissionError {
    Declined,
    Full,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Recipient {
    chat_id: String,
    chat_name: String,
    generation: u64,
    node_id: String,
    node_name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Status {
    version: u32,
    #[serde(default)]
    created: bool,
    request_id: String,
    chat_id: String,
    registration_generation: u64,
    node_id: String,
    node_name: String,
    expires_at: u64,
    state: String,
    next_action: String,
    #[serde(default, deserialize_with = "optional_object")]
    recipient: Option<Recipient>,
    #[serde(default, deserialize_with = "present")]
    command: Option<String>,
    #[serde(default, deserialize_with = "present")]
    path: Option<String>,
    #[serde(default, deserialize_with = "present")]
    message_id: Option<String>,
}

fn checked_path(home: &Path, request_id: &str, path: &str) -> Option<String> {
    let expected = home.join("secrets").join(request_id);
    // Status survives file removal. Never touch the file to check a receipt.
    (home.is_absolute() && expected.to_str()? == path && printable(path)).then(|| path.to_owned())
}

impl Request {
    /// Only collection for a different chat needs pre-dispatch consent.
    pub(super) fn authorization(&self, identity: &Identity) -> Option<Offer> {
        let Operation::Request {
            purpose,
            recipient: Some(recipient),
        } = &self.operation
        else {
            return None;
        };
        Some(Offer {
            request_id: self.request_id.clone(),
            purpose: purpose.clone(),
            recipient: Some(recipient.clone()),
            chat_id: identity.chat_id.clone(),
            registration_generation: identity.registration_generation,
            node_id: identity.node_id.clone(),
            node_name: identity.node_name.clone(),
            expires_at: self.expires_at,
        })
    }

    /// Reserve space before asking the user. Never evict a live decision
    /// to make room for another prompt. Calls hold the original slot lock.
    pub(super) fn admit(&self, chat: &crate::mcp::Chat, now: u64) -> Result<(), AdmissionError> {
        if !matches!(self.operation, Operation::Request { .. }) || self.expires_at <= now {
            return Ok(());
        }
        let mut seen = chat.entry_attempts.lock().expect("Gent entry attempts");
        seen.retain(|_, attempt| attempt.live(now));
        if let Some(attempt) = seen.get(&self.request_id) {
            return if attempt.state == EntryState::Declined {
                Err(AdmissionError::Declined)
            } else {
                Ok(())
            };
        }
        if seen.len() >= 64 {
            return Err(AdmissionError::Full);
        }
        seen.insert(
            self.request_id.clone(),
            EntryAttempt {
                expires_at: self.expires_at,
                state: EntryState::Reserved,
            },
        );
        Ok(())
    }

    pub(super) fn decline(&self, chat: &crate::mcp::Chat) {
        let mut seen = chat.entry_attempts.lock().expect("Gent entry attempts");
        if let Some(attempt) = seen.get_mut(&self.request_id) {
            attempt.state = EntryState::Declined;
        }
    }

    pub(super) fn first_attempt(&self, chat: &crate::mcp::Chat, now: u64) -> bool {
        if !matches!(self.operation, Operation::Request { .. }) || self.expires_at <= now {
            return false;
        }
        let mut seen = chat.entry_attempts.lock().expect("Gent entry attempts");
        if let Some(attempt) = seen.get_mut(&self.request_id)
            && attempt.state == EntryState::Reserved
        {
            attempt.state = EntryState::Dispatched;
            return true;
        }
        false
    }

    pub(super) fn skip(&self, chat: &crate::mcp::Chat) {
        let mut seen = chat.entry_attempts.lock().expect("Gent entry attempts");
        if let Some(attempt) = seen.get_mut(&self.request_id) {
            attempt.state = EntryState::Skipped;
        }
    }

    pub(super) fn skipped(&self, chat: &crate::mcp::Chat) -> bool {
        chat.entry_attempts
            .lock()
            .expect("Gent entry attempts")
            .get(&self.request_id)
            .is_some_and(|attempt| attempt.state == EntryState::Skipped)
    }

    pub(super) fn valid_time(&self, now: u64) -> bool {
        self.expires_at <= now.saturating_add(LIFETIME + CLOCK_SKEW)
    }

    pub(in crate::mcp) fn receipt(
        &self,
        identity: &Identity,
        home: &Path,
        text: &str,
        now_secs: u64,
    ) -> Option<Receipt> {
        // Gent tolerates up to one minute of clock skew. A completed
        // operation may still be queried after its entry window closes.
        if !self.valid_time(now_secs) {
            return None;
        }
        let result = match &self.operation {
            Operation::Request { purpose, recipient } => {
                return self.status(
                    identity,
                    home,
                    text,
                    now_secs,
                    purpose,
                    recipient.as_deref(),
                );
            }
            Operation::Prepare { purpose, collector } => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Prepared {
                    request_id: String,
                    state: String,
                    purpose: String,
                    collector: String,
                    recipient: String,
                    expires_at: u64,
                    message_id: String,
                    duplicate: bool,
                    next_action: String,
                }
                let ready: Prepared = decode(text)?;
                if ready.state != "prepared"
                    || ready.request_id != self.request_id
                    || &ready.collector != collector
                    || &ready.purpose != purpose
                    || ready.recipient != identity.chat_id
                    || ready.collector == ready.recipient
                    || ready.expires_at != self.expires_at
                    || self.expires_at <= now_secs
                    || !printable(&ready.next_action)
                {
                    return None;
                }
                canonical(&ready.message_id)?;
                json!({"state":"prepared","request_id":self.request_id,"purpose":purpose,
                    "collector":collector,"recipient":identity.chat_id,"expires_at":self.expires_at,
                    "message_id":ready.message_id,"duplicate":ready.duplicate,
                    "next_action":"Wait for delivery, then call gent_secret_accept with this request ID. Preparation alone does not authorize collection."})
            }
            Operation::Accept => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Accepted {
                    request_id: String,
                    state: String,
                    collector: String,
                    acknowledged: bool,
                    message_id: String,
                    path: String,
                    next_action: String,
                }
                let done: Accepted = decode(text)?;
                if done.state != "installed"
                    || done.request_id != self.request_id
                    || done.collector == identity.chat_id
                    || !printable(&done.next_action)
                {
                    return None;
                }
                canonical(&done.collector)?;
                canonical(&done.message_id)?;
                let path = checked_path(home, &self.request_id, &done.path)?;
                json!({"state":"installed","request_id":self.request_id,"collector":done.collector,
                    "acknowledged":done.acknowledged,"message_id":done.message_id,
                    "path":path,"next_action":INSTALLED})
            }
        };
        Some(Receipt {
            result,
            offer: None,
        })
    }

    fn status(
        &self,
        identity: &Identity,
        home: &Path,
        text: &str,
        now_secs: u64,
        purpose: &str,
        recipient: Option<&str>,
    ) -> Option<Receipt> {
        let status: Status = decode(text)?;
        if status.version != 1
            || status.request_id != self.request_id
            || status.chat_id != identity.chat_id
            || status.node_id != identity.node_id
            || status.node_name != identity.node_name
            || status.registration_generation != identity.registration_generation
            || status.expires_at != self.expires_at
            || !printable(&status.next_action)
        {
            return None;
        }
        let mut result = json!({"version":1,"created":status.created,"request_id":self.request_id,
            "chat_id":identity.chat_id,"node_id":identity.node_id,"node_name":identity.node_name,
            "registration_generation":identity.registration_generation,
            "expires_at":self.expires_at,"state":status.state});
        let destination = match (&status.recipient, recipient) {
            (Some(peer), Some(id))
                if id == peer.chat_id
                    && id != identity.chat_id
                    && (1..=MAX_GENERATION).contains(&peer.generation)
                    && (peer.node_id != identity.node_id
                        || peer.node_name == identity.node_name)
                    && label(&peer.node_name)
                    && label(&peer.chat_name) =>
            {
                canonical(&peer.node_id)?;
                result["recipient"] = json!(peer);
                Some(format!("{} on {} ({})", peer.chat_name, peer.node_name, id))
            }
            (None, None) => None,
            _ => return None,
        };
        let mut offer = None;
        let live = now_secs < self.expires_at;
        let next = match (
            status.state.as_str(),
            status.command,
            status.message_id,
            status.path,
        ) {
            ("pending", Some(command), None, None) if live => {
                let manual = format!("gent secret enter {}", self.request_id);
                if command != manual {
                    return None;
                }
                result["command"] = manual.into();
                if status.created {
                    offer = Some(Offer {
                        request_id: self.request_id.clone(),
                        purpose: purpose.to_owned(),
                        chat_id: identity.chat_id.clone(),
                        registration_generation: identity.registration_generation,
                        node_id: identity.node_id.clone(),
                        node_name: identity.node_name.clone(),
                        expires_at: self.expires_at,
                        recipient: destination,
                    });
                }
                "Only the user may enter the secret. If Quip cannot open Gent, show the command and node name for manual entry. Never run it or ask for the value in chat. Use identical arguments to check status."
            }
            ("entering", None, None, None) if live => {
                "Gent is awaiting private entry. Check status with identical arguments. Do not create a second request."
            }
            ("installed", None, Some(id), Some(path)) if recipient.is_none() => {
                canonical(&id)?;
                result["message_id"] = id.into();
                result["path"] = checked_path(home, &self.request_id, &path)?.into();
                INSTALLED
            }
            ("sent", None, Some(id), None) if recipient.is_some() => {
                canonical(&id)?;
                result["message_id"] = id.into();
                "Gent accepted the transfer. The recipient must call gent_secret_accept. Confirm installation and application use separately. Do not resend."
            }
            ("expired", None, None, None) if !live => {
                "Entry expired. Ask for authorization before creating a new request."
            }
            ("cancelled" | "failed", None, None, None) => {
                "Stop. Another request requires fresh authorization."
            }
            _ => return None,
        };
        result["next_action"] = next.into();
        Some(Receipt { result, offer })
    }
}
