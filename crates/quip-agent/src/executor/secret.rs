//! Interactive secret use. Resuming an interrupted turn can reconstruct
//! the public call, but cannot reconstruct authority to prompt or send.

use super::*;
use crate::context::SystemState;
use quip_types::secret_use::{
    ASK, CAPTURE, CLEAR, Call, Handoff, MAX_COMMAND_BYTES, MAX_STDIN_BYTES, PROTECTED, REQUEST,
    RUN, Reference, SHARE, Status, WAIT, WaitStage, requires_bash,
};
use serde_json::{Value, json};

pub(super) fn reserved(name: &str) -> bool {
    PROTECTED.contains(&name)
}

/// A saved protected tool may have lost the current review or shell access.
/// Never copy conversation history or change the journal catalog.
pub(super) struct RequestSystem(Option<Box<SystemState>>);

impl RequestSystem {
    pub(super) fn new(system: &SystemState, catalog: Option<&Catalog>) -> Self {
        let offered = catalog.map_or(&[][..], |c| c.names.as_slice());
        let native_wait = catalog.and_then(|c| c.native_wait);
        // Private entry belongs only to the current foreground generation.
        // Never inherit an entry schema from the saved chat.
        let ask = offered.iter().any(|name| name == ASK);
        let keep =
            |t: &ToolDefinition| !reserved(&t.name) || (t.name != ASK && offered.contains(&t.name));
        Self(
            (ask || native_wait.is_some() || !system.tools.iter().all(keep)).then(|| {
                let mut filtered = Box::new(system.clone());
                filtered.tools.retain(keep);
                if let Some(send) = native_wait
                    && let Some(wait) = filtered.tools.iter_mut().find(|t| t.name == WAIT)
                {
                    *wait = handoff_definition(send);
                }
                if ask {
                    filtered.tools.push(ask_definition());
                }
                filtered
            }),
        )
    }

    pub(super) fn get<'a>(&'a self, system: &'a SystemState) -> &'a SystemState {
        self.0.as_deref().unwrap_or(system)
    }

    // The bridge and usage anchors read the system from the projection.
    // Restore it before the next await, checkpoint or incremental reload.
    pub(super) fn read<T>(
        &mut self,
        projection: &mut NativeProjection,
        read: impl FnOnce(&NativeProjection) -> T,
    ) -> T {
        let Some(filtered) = self.0.as_deref_mut() else {
            return read(projection);
        };
        std::mem::swap(&mut projection.system, filtered);
        let value = read(projection);
        std::mem::swap(&mut projection.system, filtered);
        value
    }
}

pub type SecretSnapshot<'a> =
    Pin<Box<dyn Future<Output = Option<Box<dyn SecretGeneration>>> + Send + 'a>>;

/// Available only when a local terminal can review an exact use. Snapshot
/// the attachment, active assignment and policy before generation. A new
/// attachment must never adopt a pending request.
pub trait SecretService: Send + Sync {
    /// Only the synthetic GitHub Actions fixture uses the legacy schema.
    fn native_only(&self) -> bool {
        true
    }

    fn snapshot(
        &self,
        caller: quip_store::SecretParticipant,
        branch: BranchId,
    ) -> SecretSnapshot<'_>;
}

/// A volatile snapshot for one model request. Recheck all live authority
/// before offering review and at claim. After possible dispatch, loss of
/// the result must return Uncertain even if cancellation won the race.
pub trait SecretGeneration: Send {
    /// Explicit opt-in for a foreground root with private entry enabled.
    /// The service must recheck the same live authority at dispatch.
    fn accepts_ask(&self) -> bool {
        false
    }

    fn dispatch(
        self: Box<Self>,
        call: FreshCall,
        cancellation: Cancellation,
    ) -> Pin<Box<dyn Future<Output = SecretResult> + Send>>;
}

/// Only a claimed operation can return a terminal status. Keep decisions
/// about admission and review out of the terminal's finish protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecretResult {
    Declined,
    Withdrawn,
    Busy,
    Unavailable,
    /// A bounded observation only. This never grants permission to use a secret.
    Ready(WaitStage),
    /// Handoff observations are public metadata, never a command receipt.
    Received(CommandId, std::num::NonZeroU64),
    HandedBack,
    Claimed(Status),
    /// The public namespace of the new reference, never command output.
    Captured(CommandId),
    /// A fresh public namespace from the foreground user's private entry.
    Entered(CommandId),
    Executed,
    Cleared,
}

enum Expected {
    Ask,
    Request,
    Share,
    Wait(WaitStage),
    Send,
    Receive,
    Capture,
    Run,
    Clear,
}

impl SecretResult {
    fn result(self, expected: Expected) -> Result<ToolResult, ToolError> {
        match (expected, self) {
            (Expected::Ask, Self::Entered(id)) | (Expected::Capture, Self::Captured(id))
                if id.0.get_version_num() == 7 =>
            {
                let reference = Reference::new(id, std::num::NonZeroU64::MIN);
                Ok(ToolResult::text(reference.label()))
            }
            (Expected::Receive, Self::Received(id, generation)) if id.0.get_version_num() == 7 => {
                Ok(ToolResult::text(Reference::new(id, generation).label()))
            }
            (Expected::Send, Self::HandedBack) => Ok(ToolResult::text(
                "Handoff closed. This does not confirm command success.",
            )),
            (Expected::Run, Self::Executed) => {
                Ok(ToolResult::text("Command succeeded. Output withheld."))
            }
            (Expected::Clear, Self::Cleared) => Ok(ToolResult::text("Secret cleared.")),
            (Expected::Wait(stage), Self::Ready(actual)) if actual == stage => {
                Ok(ToolResult::text(match stage {
                    WaitStage::Selection => {
                        "Selection ready for secret_share. Approval is still required."
                    }
                    WaitStage::Offer => {
                        "Offer ready for secret_request. Approval is still required."
                    }
                    WaitStage::Released => "Offer closed. This does not confirm the result.",
                }))
            }
            // A wait never requests review. Do not attribute the lack of a
            // signal to the user. A claimed result still needs reconciliation.
            (
                Expected::Wait(_) | Expected::Send | Expected::Receive,
                Self::Declined
                | Self::Withdrawn
                | Self::Busy
                | Self::Unavailable
                | Self::Ready(_)
                | Self::Received(..)
                | Self::HandedBack,
            ) => Err(ToolError::Refused(
                "Secret wait ended without confirmation. Do not poll or retry.".into(),
            )),
            (Expected::Share, Self::Claimed(Status::Offered)) => Ok(ToolResult::text(
                "Offered to the named agent. Use requires a separate request and approval.",
            )),
            (Expected::Request, Self::Claimed(Status::Passed)) => {
                Ok(ToolResult::text("Latest GitHub Actions run passed."))
            }
            (Expected::Request, Self::Claimed(Status::Failed)) => {
                Ok(ToolResult::text("Latest GitHub Actions run failed."))
            }
            (Expected::Request, Self::Claimed(Status::Running)) => Ok(ToolResult::text(
                "Latest GitHub Actions run is in progress.",
            )),
            (Expected::Request, Self::Claimed(Status::NoRuns)) => {
                Ok(ToolResult::text("No GitHub Actions runs found."))
            }
            (_, Self::Declined) => Err(ToolError::Refused(
                "Secret use declined. Do not retry.".into(),
            )),
            (_, Self::Withdrawn) => Err(ToolError::Refused(
                "Secret review is no longer valid. Do not retry.".into(),
            )),
            (_, Self::Busy) => Err(ToolError::Refused(
                "Another secret review is pending. Do not poll or retry.".into(),
            )),
            (_, Self::Unavailable | Self::Claimed(Status::Unavailable)) => {
                Err(ToolError::Refused("Secret operation unavailable.".into()))
            }
            (_, Self::Claimed(Status::Refused)) => Err(ToolError::Refused(
                "Secret operation refused. Do not retry.".into(),
            )),
            (
                _,
                Self::Ready(_)
                | Self::Received(..)
                | Self::HandedBack
                | Self::Claimed(_)
                | Self::Captured(_)
                | Self::Entered(_)
                | Self::Executed
                | Self::Cleared,
            ) => Err(ToolError::Uncertain(
                "Secret operation was not confirmed. Do not retry.".into(),
            )),
        }
    }
}

/// Proof that this exact invocation was generated, appended, prepared and
/// started by one execution. Not constructible from a journal receipt.
pub struct FreshCall {
    caller: quip_store::SecretParticipant,
    branch: BranchId,
    node: NodeId,
    id: ToolInvocationId,
    call_id: String,
    call: Call,
    context: ToolContext,
}

impl FreshCall {
    /// The tool's existing process observer binds the helper to this
    /// invocation before it can run the command.
    pub fn context(&self) -> &ToolContext {
        &self.context
    }

    pub fn origin(&self) -> (BranchId, NodeId) {
        (self.branch, self.node)
    }

    pub fn invocation(
        &self,
        relative: Option<quip_store::SecretParticipant>,
    ) -> quip_store::SecretInvocation<'_> {
        quip_store::SecretInvocation {
            caller: self.caller,
            relative,
            invocation: self.id,
            call_id: &self.call_id,
            call: &self.call,
        }
    }
}

/// Compare the actual schema as well as the names on both sides of
/// counting. The right to send is separate from a callable share tool.
#[derive(PartialEq, Eq)]
pub(super) struct Catalog {
    names: Vec<String>,
    native_wait: Option<bool>,
}

impl Catalog {
    fn allows(&self, call: &Call) -> bool {
        let enabled = |name: &str| self.names.iter().any(|t| t == name);
        enabled(call.name())
            && !(self.native_wait.is_some() && matches!(call, Call::Wait(_)))
            && permits_handoff(call, |name| {
                if name == SHARE
                    && let Some(send) = self.native_wait
                {
                    send
                } else {
                    enabled(name)
                }
            })
    }
}

pub(super) struct Proposal {
    generation: Box<dyn SecretGeneration>,
    pub(super) offered: Catalog,
}

// Both handoff stages require the command tool. A sender must also
// have permission to share, including after a schema was filtered out.
fn permits_handoff(call: &Call, enabled: impl Fn(&str) -> bool) -> bool {
    match call {
        Call::Handoff(Handoff::Send { .. }) => enabled(RUN) && enabled(SHARE),
        Call::Handoff(Handoff::Receive { .. }) => enabled(RUN),
        _ => true,
    }
}

pub(super) struct Pending {
    generation: Box<dyn SecretGeneration>,
    lease: RunLease,
    branch: Branch,
    call_id: String,
    call: Call,
}

// Keep review and the operation unambiguous. A second call in the same
// message could change the assignment or the work under review.
fn single_call(message: &Message) -> Option<(&str, &str, &Value)> {
    let mut calls = message.content.iter().filter_map(|block| match block {
        ContentBlock::ToolCall {
            call_id,
            name,
            arguments,
            ..
        } => Some((call_id.as_str(), name.as_str(), arguments)),
        _ => None,
    });
    let call = calls.next()?;
    (message.role == Role::Assistant && calls.next().is_none()).then_some(call)
}

impl Executor {
    // A terminal can arrive or leave while the turn waits for inference,
    // with no corresponding change to the chat's saved tool selection.
    pub(super) fn secret_catalog_changed(
        &self,
        projection: &NativeProjection,
        permissions: Option<AgentPermissions>,
        filter: &ToolFilter,
    ) -> bool {
        let available = self.secret_service().is_some();
        PROTECTED.into_iter().any(|name| {
            let present = projection.system.tools.iter().any(|t| t.name == name);
            present != (available && name != ASK && self.tool_enabled(name, permissions, filter))
        })
    }

    pub(super) fn secret_service(&self) -> Option<&dyn SecretService> {
        let service = self.coordinated.as_ref()?.secret_service()?;
        (self.cap().is_none_or(|cap| cap == AgentPermissions::FULL)
            && self.permission_ceiling.as_ref()?() == Ceiling::Ready(AgentPermissions::FULL)
            && self.tool_settings.is_some()
            && !self.private)
            .then_some(service)
    }

    pub(super) async fn secret_generation(
        &self,
        lease: RunLease,
        branch: &Branch,
        tools: &[ToolDefinition],
        probe_scope: Option<(Option<AgentPermissions>, &ToolFilter)>,
    ) -> Option<Proposal> {
        let service = self.secret_service()?;
        // Probe each definition with the same filter used before sending.
        // A change to one protected schema must not invalidate its peers.
        // The second snapshot sees the actual, already filtered request.
        let active = self
            .secrets
            .as_deref()
            .filter(|secrets| probe_scope.is_some() && secrets.has_active());
        let survives = |tool: &ToolDefinition| {
            active.is_none_or(|secrets| {
                let mut projected = tool.clone();
                bridge::active::definition(secrets, &mut projected)
                    && if tool.name == "bash" {
                        // Shell access depends on the name surviving, even
                        // when ordinary help text needs redaction.
                        projected.name == tool.name
                    } else {
                        projected == *tool
                    }
            })
        };
        let shell = tools
            .iter()
            .any(|tool| tool.name == "bash" && survives(tool));
        let mut offered: Vec<_> = definitions()
            .filter(|tool| {
                (shell || !requires_bash(&tool.name)) && tools.contains(tool) && survives(tool)
            })
            .map(|tool| tool.name)
            .collect();
        let mut native_wait = None;
        if service.native_only() {
            let enabled = |name: &str| offered.iter().any(|s| s == name);
            if enabled(RUN) {
                native_wait = if probe_scope.is_some() {
                    // Only a permitted, intact share schema can authorize
                    // the send stage. Never put that schema on the wire.
                    let send = enabled(SHARE);
                    (enabled(WAIT) && survives(&handoff_definition(send))).then_some(send)
                } else {
                    [true, false]
                        .into_iter()
                        .find(|&send| tools.contains(&handoff_definition(send)))
                };
            }
            offered.retain(|name| !matches!(name.as_str(), REQUEST | SHARE | WAIT));
            if native_wait.is_some() {
                offered.push(WAIT.into());
            }
        }
        // Only the first probe can add the ephemeral definition. After
        // preparation require the exact schema in the outgoing request.
        let ask = !self.delegated
            && match probe_scope {
                Some((permissions, filter)) => {
                    self.tool_enabled(ASK, permissions, filter) && survives(&ask_definition())
                }
                None => tools.contains(&ask_definition()),
            };
        if offered.is_empty() && !ask {
            return None;
        }
        let caller = quip_store::SecretParticipant {
            session: branch.session_id,
            lease,
        };
        let generation = service.snapshot(caller, branch.id).await?;
        if ask && generation.accepts_ask() {
            offered.push(ASK.to_owned());
        }
        (!offered.is_empty()).then_some(Proposal {
            generation,
            offered: Catalog {
                names: offered,
                native_wait,
            },
        })
    }

    pub(super) async fn append_assistant(
        &self,
        lease: RunLease,
        branch: &Branch,
        message: Message,
        step_ms: Option<u64>,
        proposal: Option<Proposal>,
    ) -> Result<Option<Box<Pending>>, ExecutorError> {
        let candidate = proposal.and_then(|proposal| {
            let (id, name, args) = single_call(&message)?;
            let call = Call::parse(name, args)?;
            proposal
                .offered
                .allows(&call)
                .then(|| (proposal.generation, id.to_owned(), call))
        });
        let id = NodeId::new();
        let receipt = self
            .append_receipt(
                lease,
                branch,
                id,
                NodePayload::Message(message),
                None,
                step_ms,
            )
            .await?;
        let CommandResult::Node {
            node,
            branch: updated,
        } = receipt.outcome.result
        else {
            return Err(ExecutorError::Invariant("append returned no branch".into()));
        };
        let Some((generation, call_id, call)) = candidate else {
            return Ok(None);
        };
        if receipt.disposition != CommandDisposition::Applied
            || node.id != id
            || node.parent != branch.head
            || node.session_id != branch.session_id
            || node.branch_id != branch.id
            || updated.session_id != branch.session_id
            || updated.id != branch.id
            || updated.head != Some(id)
            || !matches!(&node.payload, NodePayload::Message(m)
                if single_call(m) == Some((&call_id, call.name(), &call.arguments())))
        {
            return Ok(None);
        }
        Ok(Some(Box::new(Pending {
            generation,
            lease,
            branch: updated,
            call_id,
            call,
        })))
    }
}

impl Pending {
    pub(super) fn matches(&self, lease: RunLease, branch: &Branch, tool: &ToolInvocation) -> bool {
        self.lease == lease
            && self.branch == *branch
            && tool.session_id == branch.session_id
            && tool.run_id == lease.run_id
            && tool.call_id == self.call_id
            && tool.name == self.call.name()
            && tool.arguments == self.call.arguments()
            && tool.effect == EffectKind::Mutating
            && tool.outcome.is_none()
            && tool.result_node_id.is_none()
            && tool.process.is_none()
    }

    pub(super) async fn execute(
        self,
        executor: &Executor,
        tool: &ToolInvocation,
        context: ToolContext,
        cancellation: Cancellation,
    ) -> Result<ToolResult, ToolError> {
        // A flag or attachment may have changed during StartTool. Fail
        // closed on read errors. The service rechecks at actual spend.
        let denied = || ToolError::Refused("Secret request is no longer active.".into());
        let filter = executor
            .current_tool_filter(tool.session_id)
            .await
            .map_err(|_| denied())?;
        if cancellation.is_cancelled()
            || executor.secret_service().is_none()
            || (self.call == Call::Ask && !self.generation.accepts_ask())
            || !filter.enables(self.call.name())
            || !permits_handoff(&self.call, |tool| {
                filter.enables(tool) && (!requires_bash(tool) || filter.enables("bash"))
            })
            || (requires_bash(self.call.name()) && !filter.enables("bash"))
        {
            return Err(denied());
        }
        let expected = match &self.call {
            Call::Ask => Expected::Ask,
            Call::Request(_) => Expected::Request,
            Call::Share(_) => Expected::Share,
            Call::Wait(wait) => Expected::Wait(wait.stage),
            Call::Handoff(Handoff::Send { .. }) => Expected::Send,
            Call::Handoff(Handoff::Receive { .. }) => Expected::Receive,
            Call::Capture(_) => Expected::Capture,
            Call::Run(_) => Expected::Run,
            Call::Clear(_) => Expected::Clear,
        };
        let fresh = FreshCall {
            caller: quip_store::SecretParticipant {
                session: tool.session_id,
                lease: self.lease,
            },
            branch: self.branch.id,
            node: self.branch.head.ok_or_else(denied)?,
            id: tool.id,
            call_id: self.call_id,
            call: self.call,
            context,
        };
        self.generation
            .dispatch(fresh, cancellation)
            .await
            .result(expected)
    }
}

fn handoff_definition(send: bool) -> ToolDefinition {
    let mut parameters = json!({
        "type":"object", "additionalProperties":false, "required":["peer","stage"],
        "properties":{
            "peer":{"type":"string","description":"Full session ID of your immediate parent or child."},
            "stage":{"type":"string","enum":["receive"]}
        }
    });
    let description = if send {
        parameters["properties"]["reference"] = json!({"type":"string","description":"Only for send. One exact public {{SECRET_ID=...}} label."});
        parameters["properties"]["stage"]["enum"] = json!(["send", "receive"]);
        parameters["oneOf"] = json!([
            {"properties":{"stage":{"const":"receive"}},"not":{"required":["reference"]}},
            {"properties":{"stage":{"const":"send"}},"required":["reference"]}
        ]);
        "Wait once with an active parent or direct child for an authorized command. Use send with your own public label or receive without a label. Either may wait first. The recipient needs separate approval for one secret_run. Never poll or send a private value. Call alone."
    } else {
        "Wait once to receive a public reference from an active parent or direct child for an authorized command. Use receive without a label. One secret_run requires separate approval. Never poll or send a private value. Call alone."
    };
    ToolDefinition {
        name: WAIT.into(),
        description: description.into(),
        parameters,
    }
}

fn ask_definition() -> ToolDefinition {
    ToolDefinition {
        name: ASK.into(),
        description: "Ask the foreground user to enter a fresh secret privately. Pass an empty object and call alone. Never ask for a value in chat. Only the public {{SECRET_ID=...}} label is returned. Use secret_run for stdin and secret_clear when done.".into(),
        parameters: json!({
            "type":"object", "additionalProperties":false, "required":[], "properties":{}
        }),
    }
}

/// Only definitions that may be saved with the chat's tool selection.
pub(super) fn definitions() -> impl Iterator<Item = ToolDefinition> {
    PROTECTED.into_iter().filter(|&name| name != ASK).map(|name| {
        if requires_bash(name) {
            let mut parameters = json!({
                "type":"object", "additionalProperties":false, "required":["command"],
                "properties":{
                    "command":{"type":"string", "minLength":1, "maxLength":MAX_COMMAND_BYTES,
                        "description":"Public shell command only, up to 8192 bytes. Never put private values or secret references here."}
                }
            });
            let description = if name == CAPTURE {
                "Generate a secret locally without a user prompt. Print only the secret to stdout. Quip strips one final LF or CRLF, discards stderr and returns only a public {{SECRET_ID=...}} label. Use secret_run, then secret_clear when done. Call alone."
            } else {
                parameters["properties"]["stdin"] = json!({
                    "type":"string", "minLength":1, "maxLength":MAX_STDIN_BYTES,
                    "description":"Public text with 1 to 256 exact {{SECRET_ID=...}} labels, up to 16384 bytes. Never include private values."
                });
                parameters["required"] = json!(["command","stdin"]);
                "Run a command with secrets substituted only in stdin. Use a program that reads stdin as data. Quip withholds output. The program can save or send the input. For an authorized handoff use secret_wait with an active parent or direct child. Using their label requires separate user approval for each command. Never relay it or retry a refusal. Call alone."
            };
            return ToolDefinition { name: name.into(), description: description.into(), parameters };
        }
        if name == CLEAR {
            return ToolDefinition {
                name: name.into(),
                description: "Discard one secret captured by this chat. Pass only its public label. Call alone.".into(),
                parameters: json!({
                    "type":"object", "additionalProperties":false, "required":["reference"],
                    "properties":{
                        "reference":{"type":"string","description":"Exact public {{SECRET_ID=...}} label only."}
                    }
                }),
            };
        }
        if name == WAIT {
            return ToolDefinition {
                name: name.into(),
                description: "Wait once with your active parent or direct child. For an authorized command handoff, the owner uses send with its own public label and stays available. The peer uses receive without a label, then requests one secret_run with separate approval. Either may wait first. For GitHub Actions only, the sender waits for selection, calls secret_share, then waits for released. The recipient waits for offer, then calls secret_request. A bounded wait never approves or confirms use. Call alone. Never poll, sleep, or send a value.".into(),
                parameters: json!({
                    "type":"object", "additionalProperties":false, "required":["peer","stage"],
                    "properties":{
                        "reference":{"type":"string","description":"Omit for receive. Every other stage requires one exact public {{SECRET_ID=...}} label."},
                        "peer":{"type":"string","description":"Full session ID of your immediate parent or child."},
                        "stage":{"type":"string","enum":["selection","offer","released","send","receive"]}
                    },
                    "oneOf":[
                        {"properties":{"stage":{"const":"receive"}},"required":["peer","stage"],"not":{"required":["reference"]}},
                        {"properties":{"stage":{"enum":["selection","offer","released","send"]}},"required":["peer","stage","reference"]}
                    ]
                }),
            };
        }
        let mut parameters = json!({
            "type":"object", "additionalProperties":false, "required":["action"],
            "properties":{
                "reference":{"type":"string","description":"Exact public {{SECRET_ID=...}} label only."},
                "action":{
                    "type":"object","additionalProperties":false,"required":["operation","repository"],
                    "properties":{
                        "operation":{"type":"string","enum":["latest_workflow_run"]},
                        "repository":{
                            "type":"object","additionalProperties":false,"required":["owner","name"],
                            "properties":{"owner":{"type":"string"},"name":{"type":"string"}}
                        }
                    }
                }
            }
        });
        let description = if name == SHARE {
            parameters["properties"]["recipient"] = json!({"type":"string","description":"Full session ID of your immediate parent or child."});
            parameters["required"] = json!(["action","reference","recipient"]);
            "Offer a public reference to one active immediate relative for the named GitHub Actions check. Never forward an offer. Requires local approval. Call alone."
        } else {
            "Ask the user to authorize a single GitHub Actions status check. Only the root chat may omit reference to request private entry. A child needs an approved reference. Never ask for a value in chat or include one in arguments. Call alone."
        };
        ToolDefinition { name: name.into(), description: description.into(), parameters }
    })
}
