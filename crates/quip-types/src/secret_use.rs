//! Public metadata for a proposed use of a terminal secret. No payload,
//! bearer authority or user decisions belong in the journal or protocol.

use crate::{BranchId, CommandId, RunLease, SessionId, ToolInvocationId};
use serde::{Deserialize, Serialize};
use serde_json::Value;

mod loan;
mod native;
pub use loan::NativeUse;
pub use native::{NativeBatch, NativeEntry};

pub const ASK: &str = "secret_ask";
pub const REQUEST: &str = "secret_request";
pub const SHARE: &str = "secret_share";
pub const WAIT: &str = "secret_wait";
pub const CAPTURE: &str = "secret_capture";
pub const RUN: &str = "secret_run";
pub const CLEAR: &str = "secret_clear";
/// Share one list between provider ingress, tool selection and dispatch.
/// These names cannot fall through to an ordinary tool of the same name.
pub const PROTECTED: [&str; 7] = [REQUEST, SHARE, WAIT, CAPTURE, RUN, CLEAR, ASK];
pub const MAX_COMMAND_BYTES: usize = 8 * 1024;
pub const MAX_STDIN_BYTES: usize = 16 * 1024;
pub const MAX_REFERENCES: usize = 16;
pub const MAX_REVIEW_MS: u64 = 120_000;

pub fn requires_bash(name: &str) -> bool {
    matches!(name, CAPTURE | RUN)
}

/// Public identity of a single active root invocation. The attachment
/// and snapshot are checked on the original connection at every step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeAsk {
    pub attachment: CommandId,
    pub actor: Actor,
    pub invocation: ToolInvocationId,
    pub snapshot: CommandId,
}

impl NativeAsk {
    pub fn valid(&self) -> bool {
        let actor = self.actor;
        actor.valid()
            && actor.root == actor.session
            && actor.lease.epoch == 1
            && !actor.root.0.is_nil()
            && !actor.branch.0.is_nil()
            && !actor.lease.run_id.0.is_nil()
            && !self.attachment.0.is_nil()
            && !self.snapshot.0.is_nil()
            && !self.invocation.0.is_nil()
    }
}

/// Connection-local messages. Never wrap these in a journal command or
/// transfer them into an action queue on reconnect.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Exchange {
    /// Link the original chat connection to a separate private socket.
    Register {
        root: SessionId,
        branch: BranchId,
        revision: crate::Revision,
    },
    Attach {
        registration: CommandId,
        root: SessionId,
        branch: BranchId,
    },
    /// Metadata only. The receiving peer must acknowledge it on the
    /// attached local socket before it accepts the single private body.
    Protect {
        attachment: CommandId,
        reference: Reference,
        length: u32,
    },
    InspectUse {
        attachment: CommandId,
    },
    /// Authorize only the displayed invocation, including its command,
    /// stdin template, borrowed labels and both live assignments.
    ApproveUse {
        review: Box<NativeUse>,
    },
    DeclineUse {
        review: Box<NativeUse>,
    },
    InspectAsk {
        attachment: CommandId,
    },
    DeclineAsk {
        ask: NativeAsk,
    },
    /// Accept one body into staging only. It carries no authority to use it.
    AnswerAsk {
        ask: NativeAsk,
        length: u32,
    },
    /// Confirm that the foreground review survived the entire transfer.
    CommitAsk {
        ask: NativeAsk,
    },
    /// Stage metadata before the separate, ordered private bodies.
    StageNative {
        batch: Box<NativeBatch>,
    },
    /// Only the public projection crosses this channel. The staged
    /// batch fixes the turn identity and the exact positions of new labels.
    SubmitNative {
        attachment: CommandId,
        batch: CommandId,
        text: String,
    },
    Publish {
        attachment: CommandId,
        selection: Box<Selection>,
        references: Vec<Reference>,
    },
    Poll {
        attachment: CommandId,
        // A terminal may withdraw labels. Extra labels grant no access.
        references: Vec<Reference>,
    },
    Check {
        attachment: CommandId,
        snapshot: CommandId,
        correlation: CommandId,
    },
    Claim {
        attachment: CommandId,
        snapshot: CommandId,
        correlation: CommandId,
    },
    Decline {
        attachment: CommandId,
        snapshot: CommandId,
        reason: NonUse,
    },
    Finish {
        attachment: CommandId,
        snapshot: CommandId,
        correlation: CommandId,
        outcome: Status,
    },
    Detach {
        attachment: CommandId,
    },
}

/// Pre-claim outcomes cannot communicate a service response or success.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NonUse {
    Declined,
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reply {
    Registered {
        daemon: CommandId,
        registration: CommandId,
    },
    Attached {
        daemon: CommandId,
        attachment: CommandId,
    },
    Receive {
        attachment: CommandId,
        reference: Reference,
        length: u32,
    },
    UsePending {
        review: Option<Box<NativeUse>>,
        remaining_ms: u64,
    },
    Asked {
        ask: Option<NativeAsk>,
        remaining_ms: u64,
    },
    ReceiveAnswer {
        ask: NativeAsk,
        length: u32,
    },
    /// The complete stage must match before sending any private bytes.
    ReceiveNative {
        batch: Box<NativeBatch>,
    },
    Published,
    Pending {
        review: Option<Box<TimedReview>>,
        retained: Vec<Retained>,
    },
    Claimed {
        review: Box<TimedReview>,
        correlation: CommandId,
    },
    Active {
        snapshot: CommandId,
        correlation: CommandId,
    },
    Recorded,
}

/// The budget may shrink between replies for the same review. Measure it
/// from the start of the exchange and keep the earliest observed deadline.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TimedReview {
    pub review: Review,
    pub remaining_ms: u64,
}

impl<'de> Deserialize<'de> for TimedReview {
    fn deserialize<D: serde::Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        // A derived struct alone accepts positional arrays as well as maps.
        // Keep the named envelope mandatory on both poll and claim.
        struct Envelope;

        impl<'de> serde::de::Visitor<'de> for Envelope {
            type Value = TimedReview;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a review object with a remaining duration")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                map: A,
            ) -> Result<Self::Value, A::Error> {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Fields {
                    review: Review,
                    remaining_ms: u64,
                }

                let fields =
                    Fields::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                if !(1..=MAX_REVIEW_MS).contains(&fields.remaining_ms) {
                    return Err(serde::de::Error::custom("invalid review duration"));
                }
                Ok(TimedReview {
                    review: fields.review,
                    remaining_ms: fields.remaining_ms,
                })
            }
        }

        input.deserialize_map(Envelope)
    }
}

/// The complete live set on one attached terminal. An entry can keep an
/// existing local binding alive. It cannot create a binding or approve use.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Retained {
    pub reference: Reference,
    pub selection: Selection,
    pub offer: Option<ToolInvocationId>,
}

impl Retained {
    pub fn matches(&self, review: &Review) -> bool {
        self.selection.owner == review.from
            && self.selection.recipient == review.recipient
            && match &review.purpose {
                ReviewPurpose::Entry => false,
                ReviewPurpose::Selected(r) | ReviewPurpose::Offer(r) => {
                    self.offer.is_none() && self.reference == *r
                }
                ReviewPurpose::Redeem { reference, offer } => {
                    self.offer == Some(*offer) && self.reference == *reference
                }
            }
    }
}

/// Only these fixed outcomes can flow back from a terminal operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Offered,
    Passed,
    Failed,
    Running,
    NoRuns,
    Refused,
    Unavailable,
    Uncertain,
}

/// Public identity checked during a review. Only the daemon can confirm
/// that this lease still owns the displayed assignment.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Actor {
    pub session: SessionId,
    pub root: SessionId,
    pub parent: Option<SessionId>,
    pub branch: BranchId,
    pub assignment: u64,
    pub lease: RunLease,
}

impl Actor {
    pub fn valid(self) -> bool {
        self.lease.epoch != 0
            && if self.session == self.root {
                self.parent.is_none() && self.assignment == 0
            } else {
                self.parent.is_some_and(|p| p != self.session) && self.assignment != 0
            }
    }
}

/// Chosen locally before a proposal. A direct use has the same owner
/// and recipient. A transfer names one live parent and its direct child.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    pub owner: Actor,
    pub recipient: Actor,
}

impl Selection {
    pub fn valid(self, root: SessionId) -> bool {
        let (a, b) = (self.owner, self.recipient);
        a.valid()
            && b.valid()
            && a.root == root
            && b.root == root
            && (a == b
                || (a.session != b.session
                    && a.lease.run_id != b.lease.run_id
                    && ((a.parent == Some(b.session)) ^ (b.parent == Some(a.session)))))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub enum ReviewPurpose {
    Entry,
    Selected(Reference),
    Offer(Reference),
    Redeem {
        reference: Reference,
        offer: ToolInvocationId,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case")]
pub struct Review {
    pub purpose: ReviewPurpose,
    pub from: Actor,
    pub recipient: Actor,
    pub invocation: ToolInvocationId,
    // The daemon invalidates this snapshot on any relevant permission,
    // assignment, lease, branch, policy or ancestor change.
    pub snapshot: CommandId,
    pub repository: GitHubRepository,
}

impl Review {
    pub fn valid(&self, root: SessionId) -> bool {
        let (a, b) = (self.from, self.recipient);
        Selection {
            owner: a,
            recipient: b,
        }
        .valid(root)
            && if matches!(
                self.purpose,
                ReviewPurpose::Entry | ReviewPurpose::Selected(_)
            ) {
                a == b
            } else {
                a != b
            }
    }
}

/// A reference can be copied freely. The separate, non-serializable
/// authority to use it belongs to the live owner.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct Reference(String);

impl Reference {
    const PREFIX: &'static str = "{{SECRET_ID=";
    const SUFFIX: &'static str = "}}";

    /// Scan a public action before touching any values. Keep byte ranges
    /// into the original text. A replacement is data, never another template.
    /// A malformed reserved marker rejects the entire proposed action.
    pub fn occurrences(text: &str) -> Result<Vec<(std::ops::Range<usize>, Self)>, &'static str> {
        const INVALID: &str = "invalid secret reference in action";
        let mut found = Vec::new();
        let mut cursor = 0;
        while let Some(offset) = text[cursor..].find(Self::PREFIX) {
            let start = cursor + offset;
            let value = start + Self::PREFIX.len();
            let end = value + text[value..].find(Self::SUFFIX).ok_or(INVALID)? + Self::SUFFIX.len();
            // UUID, separator and a nonzero decimal u64. Bound the input
            // before making a copy, including on malformed calls.
            if end - value > 36 + 1 + 20 + Self::SUFFIX.len() || found.len() >= 256 {
                return Err(INVALID);
            }
            let reference = Self::try_from(text[start..end].to_owned())?;
            found.push((start..end, reference));
            cursor = end;
        }
        Ok(found)
    }

    pub fn new(namespace: CommandId, generation: std::num::NonZeroU64) -> Self {
        Self(format!("{{{{SECRET_ID={namespace}-{generation}}}}}"))
    }
    pub fn label(&self) -> &str {
        &self.0
    }

    /// The canonical public namespace and generation. A programmatically
    /// constructed reference can still have an invalid namespace.
    pub fn parts(&self) -> Option<(CommandId, std::num::NonZeroU64)> {
        let (name, counter) = self
            .0
            .strip_prefix(Self::PREFIX)?
            .strip_suffix(Self::SUFFIX)?
            .rsplit_once('-')?;
        let id: CommandId = name.parse().ok()?;
        let generation = counter.parse().ok()?;
        (id.0.get_version_num() == 7 && self == &Self::new(id, generation))
            .then_some((id, generation))
    }
}

impl AsRef<str> for Reference {
    fn as_ref(&self) -> &str {
        self.label()
    }
}

impl TryFrom<String> for Reference {
    type Error = &'static str;
    fn try_from(s: String) -> Result<Self, Self::Error> {
        const INVALID: &str = "expected a public secret reference";
        let reference = Self(s);
        reference.parts().ok_or(INVALID)?;
        Ok(reference)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Slug")]
pub struct GitHubRepository {
    owner: String,
    name: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Slug {
    owner: String,
    name: String,
}
impl TryFrom<Slug> for GitHubRepository {
    type Error = &'static str;
    fn try_from(slug: Slug) -> Result<Self, Self::Error> {
        Self::new(&slug.owner, &slug.name)
    }
}

impl GitHubRepository {
    pub fn new(owner: &str, name: &str) -> Result<Self, &'static str> {
        if !(1..=39).contains(&owner.len())
            || !owner
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || owner.starts_with('-')
            || owner.ends_with('-')
            || owner.contains("--")
            || !(1..=100).contains(&name.len())
            || matches!(name, "." | "..")
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        {
            return Err("invalid repository");
        }
        Ok(Self {
            owner: owner.to_owned(),
            name: name.to_owned(),
        })
    }
    pub fn owner(&self) -> &str {
        &self.owner
    }
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// A closed operation list. The HTTP method, host, headers, path template
/// and output fields are fixed by the terminal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    LatestWorkflowRun { repository: GitHubRepository },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub action: Operation,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference: Option<Reference>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Share {
    pub action: Operation,
    pub reference: Reference,
    pub recipient: SessionId,
}

/// A readiness observation never grants approval or confirms an operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WaitStage {
    Selection,
    Offer,
    Released,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Wait {
    pub reference: Reference,
    #[serde(deserialize_with = "wait_peer")]
    pub peer: SessionId,
    pub stage: WaitStage,
}

/// A direct handoff exchanges only the public label. Neither stage can
/// approve a command, clear the value or report its use as successful.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "lowercase", deny_unknown_fields)]
pub enum Handoff {
    Send {
        #[serde(deserialize_with = "wait_peer")]
        peer: SessionId,
        reference: Reference,
    },
    Receive {
        #[serde(deserialize_with = "wait_peer")]
        peer: SessionId,
    },
}

impl Handoff {
    pub fn peer(&self) -> SessionId {
        match self {
            Self::Send { peer, .. } | Self::Receive { peer } => *peer,
        }
    }
}

fn wait_peer<'de, D: serde::Deserializer<'de>>(input: D) -> Result<SessionId, D::Error> {
    let peer = SessionId::deserialize(input)?;
    if peer.0.is_nil() {
        return Err(serde::de::Error::custom("expected a non-nil peer"));
    }
    Ok(peer)
}

/// Public command text is journaled. The command's output never belongs
/// in these arguments, even for a subsequent call.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capture {
    #[serde(deserialize_with = "public_command")]
    pub command: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Run {
    #[serde(deserialize_with = "public_command")]
    pub command: String,
    #[serde(deserialize_with = "public_template")]
    pub stdin: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Clear {
    pub reference: Reference,
}

fn valid_command(command: &str) -> bool {
    command.len() <= MAX_COMMAND_BYTES
        && !command.trim().is_empty()
        && !command.contains('\0')
        && !command.contains(Reference::PREFIX)
}

fn public_command<'de, D: serde::Deserializer<'de>>(input: D) -> Result<String, D::Error> {
    let command = String::deserialize(input)?;
    if !valid_command(&command) {
        return Err(serde::de::Error::custom(
            "expected a public command without secret references",
        ));
    }
    Ok(command)
}

fn template_references(text: &str) -> Option<Vec<(std::ops::Range<usize>, Reference)>> {
    if text.len() > MAX_STDIN_BYTES {
        return None;
    }
    Reference::occurrences(text)
        .ok()
        .filter(|refs| !refs.is_empty())
}

fn public_template<'de, D: serde::Deserializer<'de>>(input: D) -> Result<String, D::Error> {
    let text = String::deserialize(input)?;
    if template_references(&text).is_none() {
        return Err(serde::de::Error::custom(
            "expected a bounded template with public secret references",
        ));
    }
    Ok(text)
}

/// Parsed model arguments. The actor, live lease, assignment and owner
/// connection must be independently supplied by the execution layer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Call {
    /// Ask the foreground user for a fresh private value. No model input
    /// is displayed in the entry prompt.
    Ask,
    Request(Request),
    Share(Share),
    Wait(Wait),
    Handoff(Handoff),
    Capture(Capture),
    Run(Run),
    Clear(Clear),
}

impl Call {
    /// Compare the canonical public arguments with the started tool. A
    /// supplied null, extra field or non-canonical ID cannot be discarded.
    pub fn parse(name: &str, arguments: &Value) -> Option<Self> {
        let call = match name {
            ASK => Self::Ask,
            REQUEST => Self::Request(serde_json::from_value(arguments.clone()).ok()?),
            SHARE => Self::Share(serde_json::from_value(arguments.clone()).ok()?),
            WAIT if matches!(arguments.get("stage")?.as_str()?, "send" | "receive") => {
                Self::Handoff(serde_json::from_value(arguments.clone()).ok()?)
            }
            WAIT => Self::Wait(serde_json::from_value(arguments.clone()).ok()?),
            CAPTURE => Self::Capture(serde_json::from_value(arguments.clone()).ok()?),
            RUN => Self::Run(serde_json::from_value(arguments.clone()).ok()?),
            CLEAR => Self::Clear(serde_json::from_value(arguments.clone()).ok()?),
            _ => return None,
        };
        (call.arguments() == *arguments).then_some(call)
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Ask => ASK,
            Self::Request(_) => REQUEST,
            Self::Share(_) => SHARE,
            Self::Wait(_) | Self::Handoff(_) => WAIT,
            Self::Capture(_) => CAPTURE,
            Self::Run(_) => RUN,
            Self::Clear(_) => CLEAR,
        }
    }

    pub fn arguments(&self) -> Value {
        match self {
            Self::Ask => Ok(Value::Object(Default::default())),
            Self::Request(request) => serde_json::to_value(request),
            Self::Share(share) => serde_json::to_value(share),
            Self::Wait(wait) => serde_json::to_value(wait),
            Self::Handoff(handoff) => serde_json::to_value(handoff),
            Self::Capture(capture) => serde_json::to_value(capture),
            Self::Run(run) => serde_json::to_value(run),
            Self::Clear(clear) => serde_json::to_value(clear),
        }
        .expect("public operation contains only text and IDs")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn action_references_are_canonical_and_non_recursive() {
        let id: CommandId = "018ef785-bbf1-7a01-8f43-cc4c7c3043a0".parse().unwrap();
        let first = Reference::new(id, std::num::NonZeroU64::MIN);
        let second = Reference::new(id, std::num::NonZeroU64::MAX);
        assert_eq!(first.parts(), Some((id, std::num::NonZeroU64::MIN)));
        assert_eq!(second.parts(), Some((id, std::num::NonZeroU64::MAX)));
        assert_eq!(
            Reference::new(CommandId(uuid::Uuid::nil()), std::num::NonZeroU64::MIN).parts(),
            None
        );
        assert_eq!(
            first.label(),
            "{{SECRET_ID=018ef785-bbf1-7a01-8f43-cc4c7c3043a0-1}}"
        );
        let text = ["☂ ", first.label(), second.label(), "/", first.label()].concat();
        let marks = Reference::occurrences(&text).unwrap();
        assert_eq!(marks.len(), 3);
        for ((range, actual), expected) in marks.into_iter().zip([&first, &second, &first]) {
            assert_eq!(&actual, expected);
            assert_eq!(&text[range], expected.label());
        }
        for plain in ["[[SECRET_ID=example]]", "[secret 1]", "{{ordinary}}"] {
            assert!(Reference::occurrences(plain).unwrap().is_empty());
            assert!(Reference::try_from(plain.to_owned()).is_err());
        }
        for bad in [
            "{{SECRET_ID=",
            "{{SECRET_ID=}}",
            "{{SECRET_ID={{SECRET_ID=oops}}}}",
            "{{SECRET_ID=guess}}",
            "{{SECRET_ID=018ef785-bbf1-7a01-8f43-cc4c7c3043a0-01}}",
        ] {
            assert!(Reference::occurrences(&[first.label(), bad].concat()).is_err());
        }
        assert!(Reference::occurrences(&first.label().repeat(257)).is_err());
    }

    #[test]
    fn ask_accepts_only_an_empty_object() {
        assert!(PROTECTED.contains(&ASK));
        assert!(!requires_bash(ASK));
        assert_eq!(Call::Ask.name(), ASK);
        assert_eq!(Call::Ask.arguments(), json!({}));
        assert_eq!(Call::parse(ASK, &json!({})), Some(Call::Ask));
        assert!(Call::parse(REQUEST, &json!({})).is_none());
        for bad in [
            Value::Null,
            json!([]),
            json!(""),
            json!(false),
            json!(0),
            json!({"value": "synthetic"}),
            json!({"purpose": null}),
            json!({"reference": null}),
            json!({"action": action()}),
        ] {
            assert!(Call::parse(ASK, &bad).is_none());
        }
    }

    #[test]
    fn native_commands_accept_only_public_bounded_metadata() {
        let reference = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
        let command = "a".repeat(MAX_COMMAND_BYTES);
        let stdin = format!(
            "{}{}",
            "x".repeat(MAX_STDIN_BYTES - reference.label().len()),
            reference.label()
        );
        for (name, args) in [
            (CAPTURE, json!({"command":command})),
            (RUN, json!({"command":command, "stdin":stdin})),
            (
                RUN,
                json!({"command":"consume", "stdin":reference.label().repeat(256)}),
            ),
            (CLEAR, json!({"reference":reference})),
        ] {
            let call = Call::parse(name, &args).unwrap();
            assert_eq!(call.name(), name);
            assert_eq!(call.arguments(), args);
            for key in ["secret", "value", "session", "recipient", "owner", "grant"] {
                let mut bad = args.clone();
                bad[key] = json!("synthetic");
                assert!(Call::parse(name, &bad).is_none());
            }
        }
        for invalid in [
            "".into(),
            " \t\n".into(),
            "test\0next".into(),
            format!("{command}x"),
            format!("consume {}", reference.label()),
            "consume {{SECRET_ID=".into(),
        ] {
            assert!(Call::parse(CAPTURE, &json!({"command": invalid})).is_none());
            assert!(Call::parse(RUN, &json!({"command": invalid, "stdin": reference})).is_none());
        }
        for invalid in [
            "".into(),
            "unmarked".into(),
            "[[SECRET_ID=synthetic]]".into(),
            format!("{stdin}x"),
            reference.label().repeat(257),
            format!("{}{}", reference.label(), "{{SECRET_ID=invalid}}"),
        ] {
            assert!(Call::parse(RUN, &json!({"command":"consume", "stdin":invalid})).is_none());
            assert!(Call::parse(CLEAR, &json!({"reference":invalid})).is_none());
        }
        assert!(Call::parse(CAPTURE, &json!(["generate"])).is_none());
        assert!(Call::parse(RUN, &json!({"command": "consume"})).is_none());
        assert!(Call::parse(CLEAR, &json!({"reference": null})).is_none());
    }

    fn action() -> Operation {
        Operation::LatestWorkflowRun {
            repository: GitHubRepository::new("fixture", "test").unwrap(),
        }
    }

    #[test]
    fn live_replies_require_a_bounded_integer_budget() {
        let root = SessionId::new();
        let actor = Actor {
            session: root,
            root,
            parent: None,
            branch: BranchId::new(),
            assignment: 0,
            lease: RunLease {
                run_id: crate::RunId::new(),
                epoch: 1,
            },
        };
        let Operation::LatestWorkflowRun { repository } = action();
        let review = Review {
            purpose: ReviewPurpose::Entry,
            from: actor,
            recipient: actor,
            invocation: ToolInvocationId::new(),
            snapshot: CommandId::new(),
            repository,
        };
        let timed = |remaining_ms| {
            Box::new(TimedReview {
                review: review.clone(),
                remaining_ms,
            })
        };
        for reply in [
            Reply::Pending {
                review: Some(timed(MAX_REVIEW_MS)),
                retained: Vec::new(),
            },
            Reply::Claimed {
                review: timed(1),
                correlation: CommandId::new(),
            },
        ] {
            let mut wire = serde_json::to_value(&reply).unwrap();
            assert_eq!(
                serde_json::from_value::<Reply>(wire.clone()).unwrap(),
                reply
            );
            for invalid in [
                json!(0),
                json!(-1),
                json!(MAX_REVIEW_MS + 1),
                json!("1"),
                json!(1.5),
                Value::Null,
            ] {
                wire["review"]["remaining_ms"] = invalid;
                assert!(serde_json::from_value::<Reply>(wire.clone()).is_err());
            }
            wire["review"] = json!([review, 1]);
            assert!(serde_json::from_value::<Reply>(wire.clone()).is_err());
            wire["review"] = json!({"review": review});
            assert!(serde_json::from_value::<Reply>(wire.clone()).is_err());
            wire["review"] = json!({"review": review, "remaining_ms": 1, "extra": true});
            assert!(serde_json::from_value::<Reply>(wire.clone()).is_err());
            wire["review"] = json!(review);
            assert!(serde_json::from_value::<Reply>(wire).is_err());
        }
        let idle = json!({"kind": "pending", "review": null, "retained": []});
        assert_eq!(
            serde_json::from_value::<Reply>(idle).unwrap(),
            Reply::Pending {
                review: None,
                retained: Vec::new()
            }
        );
    }

    #[test]
    fn handoff_requires_the_public_reference_only_on_send() {
        let peer = SessionId::new();
        let reference = Reference::new(CommandId::new(), std::num::NonZeroU64::MAX);
        let send = json!({"stage":"send","peer":peer,"reference":reference});
        let receive = json!({"stage":"receive","peer":peer});
        for (args, observation) in [
            (
                &send,
                Handoff::Send {
                    peer,
                    reference: reference.clone(),
                },
            ),
            (&receive, Handoff::Receive { peer }),
        ] {
            assert_eq!(observation.peer(), peer);
            let call = Call::Handoff(observation);
            assert_eq!(call.name(), WAIT);
            assert_eq!(call.arguments(), *args);
            assert_eq!(Call::parse(WAIT, args), Some(call));
            for (key, value) in [
                ("peer", json!(uuid::Uuid::nil())),
                ("peer", json!(peer.0.simple().to_string())),
                ("peer", Value::Null),
                ("stage", Value::Null),
                ("reference", Value::Null),
                ("value", json!("synthetic")),
                ("approval", json!(true)),
            ] {
                let mut invalid = args.clone();
                invalid[key] = value;
                assert!(Call::parse(WAIT, &invalid).is_none());
            }
        }
        for args in [
            json!({"stage":"send","peer":peer}),
            json!({"stage":"send","peer":peer,"reference":"synthetic"}),
            json!({"stage":"receive","peer":peer,"reference":reference}),
            json!({"stage":"receive"}),
            json!({"stage":"send","reference":reference}),
            json!({"stage":"Receive","peer":peer}),
            json!(["send", peer, reference]),
        ] {
            assert!(Call::parse(WAIT, &args).is_none());
        }
    }

    #[test]
    fn waits_accept_only_a_public_reference_canonical_peer_and_known_stage() {
        let reference = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
        let peer = SessionId::new();
        for (stage, label) in [
            (WaitStage::Selection, "selection"),
            (WaitStage::Offer, "offer"),
            (WaitStage::Released, "released"),
        ] {
            let call = Call::Wait(Wait {
                reference: reference.clone(),
                peer,
                stage,
            });
            let args = json!({"reference": reference, "peer": peer, "stage": label});
            assert_eq!(call.name(), WAIT);
            assert_eq!(call.arguments(), args);
            assert_eq!(Call::parse(WAIT, &args), Some(call));
        }
        let args = json!({"reference": reference, "peer": peer, "stage": "offer"});
        for field in ["reference", "peer", "stage"] {
            let mut invalid = args.clone();
            invalid[field] = Value::Null;
            assert!(Call::parse(WAIT, &invalid).is_none());
            invalid.as_object_mut().unwrap().remove(field);
            assert!(Call::parse(WAIT, &invalid).is_none());
        }
        for (field, value) in [
            ("reference", json!("synthetic")),
            (
                "reference",
                json!(reference.label().replace("-1}}", "-01}}")),
            ),
            ("peer", json!("synthetic")),
            ("peer", json!(uuid::Uuid::nil())),
            ("peer", json!(peer.0.simple().to_string())),
            ("stage", json!("Offer")),
            ("stage", json!("approved")),
            ("action", json!(action())),
            ("value", json!("synthetic")),
        ] {
            let mut invalid = args.clone();
            invalid[field] = value;
            assert!(Call::parse(WAIT, &invalid).is_none());
        }
        assert!(Call::parse(WAIT, &json!([reference, peer, "offer"])).is_none());
    }

    #[test]
    fn only_canonical_public_arguments_are_admitted() {
        let reference = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
        let share = Call::Share(Share {
            action: action(),
            reference: reference.clone(),
            recipient: SessionId::new(),
        });
        let request = Call::Request(Request {
            action: action(),
            reference: None,
        });
        let selected = Call::Request(Request {
            action: action(),
            reference: Some(reference),
        });
        for call in [share, request, selected] {
            let args = call.arguments();
            assert_eq!(Call::parse(call.name(), &args), Some(call.clone()));
            for key in [
                "value",
                "shell",
                "header",
                "token",
                "owner",
                "permission",
                "lease",
                "reference",
                "recipient",
            ] {
                let mut malformed = args.clone();
                malformed[key] = json!("synthetic");
                assert!(Call::parse(call.name(), &malformed).is_none());
            }
            let mut extra = args.clone();
            extra["action"]["repository"]["url"] = json!("https://example.invalid");
            assert!(Call::parse(call.name(), &extra).is_none());
            extra = args.clone();
            extra["action"]["repository"]["name"] = json!("../x");
            assert!(Call::parse(call.name(), &extra).is_none());
            extra = args.clone();
            extra["reference"] = Value::Null;
            assert!(Call::parse(call.name(), &extra).is_none());
            assert!(Call::parse("read", &args).is_none());
        }
    }
}
