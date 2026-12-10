//! What the model is told about its agent permissions.
//!
//! Under full access nothing: no section, no note and no journal node, so a
//! full-access request is what it was before the executor told the model
//! anything. While the effective permissions are restricted, the system
//! prompt carries a section that says what they allow and what restricts the
//! rest, patched together with the tools they change.
//!
//! When what the model may use changed since it was last told, the next
//! request carries a one-line note at its end, where it changes nothing the
//! model has read: in the tool result the request answers, so no user
//! message enters a turn and the turn's reasoning keeps being replayed, or
//! as a hidden custom message after the user's message when a turn starts.
//! Agent mail at the end of the context leaves nothing to extend, so the
//! note waits for the next request.
//!
//! A final answer written while a widening arrived may say that the model
//! could not do what it now can. The turn then goes on for one more request,
//! whose note asks the model to continue if that was why it stopped.

use super::*;
use quip_types::AgentCapability;

/// The system section that describes restricted permissions.
pub(super) const SECTION: &str = "agent_permissions";

/// The kind of the hidden custom message that carries a note where no tool
/// result can.
pub const PERMISSIONS_NOTE: &str = "quip_permissions";

/// How a goal attempt's report begins. The goal settles a report as the
/// model wrote it, so a widening during one does not continue the turn.
const GOAL_REPORT: &str = "```quip-goal";

/// The capabilities the section lists, in the order it lists them. Full
/// access, which MCP and extension tools need, gets a sentence of its own.
const LISTED: [AgentCapability; 5] = [
    AgentCapability::FileRead,
    AgentCapability::FileWrite,
    AgentCapability::Shell,
    AgentCapability::Browser,
    AgentCapability::Spawn,
];

/// What the model may use, per listed capability: `None` where this chat
/// has no tool for it, or where its context does not say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct View([Option<bool>; LISTED.len()]);

impl View {
    /// Whether the model may use `capability`, when this says.
    fn allows(self, capability: AgentCapability) -> Option<bool> {
        LISTED
            .iter()
            .position(|listed| *listed == capability)
            .and_then(|index| self.0[index])
    }

    /// What `now` allows that this did not, and what it no longer allows,
    /// among the capabilities both say something about.
    fn changes(self, now: Self) -> Change {
        let mut change = Change::default();
        for ((capability, before), now) in LISTED.into_iter().zip(self.0).zip(now.0) {
            match (before, now) {
                (Some(false), Some(true)) => change.allowed.push(capability),
                (Some(true), Some(false)) => change.revoked.push(capability),
                _ => {}
            }
        }
        change
    }
}

/// A change in what the model may use.
#[derive(Debug, Default, PartialEq, Eq)]
struct Change {
    allowed: Vec<AgentCapability>,
    revoked: Vec<AgentCapability>,
}

impl Change {
    fn is_empty(&self) -> bool {
        self.allowed.is_empty() && self.revoked.is_empty()
    }

    /// The one line that tells the model of this change, or for a
    /// `continuation`, of one made while it wrote its final answer.
    fn note(&self, continuation: bool) -> String {
        let labels = |capabilities: &[AgentCapability]| {
            capabilities
                .iter()
                .map(|capability| capability.label())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut text = String::from("[Quip] Agent permissions changed");
        if continuation {
            text.push_str(" while you were writing your last message");
        }
        text.push('.');
        if !self.allowed.is_empty() {
            text.push_str(&format!(" Now allowed: {}.", labels(&self.allowed)));
        }
        if !self.revoked.is_empty() {
            text.push_str(&format!(" No longer allowed: {}.", labels(&self.revoked)));
        }
        if continuation {
            text.push_str(
                " If you stopped because you lacked them, continue now; otherwise reply only \
                 with \"OK\".",
            );
        }
        text
    }
}

/// What one execution told the model about its permissions, and what its
/// next request tells it.
#[derive(Default)]
pub(super) struct Notice {
    /// Whether `told` was read from the context the execution started with.
    started: bool,
    /// What the model was last told it may use: by its context when the
    /// execution started, then by each request. `None` until a new chat's
    /// first request, which needs no note.
    told: Option<View>,
    /// What the next request tells the model, or `None` while its note
    /// waits for a request it can go in.
    telling: Option<View>,
    /// The note the next request carries, put there at an earlier pass.
    placed: Option<Placed>,
    /// What the last request prepared let the model use.
    prepared: Option<View>,
    /// What a final answer was continued for, so that a change continues
    /// one only once.
    continued: Option<View>,
    /// The turn goes on after a final answer, for a widening that arrived
    /// while it was written.
    continuing: bool,
}

/// What the boundary before a model request decided.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Told {
    /// Send the request.
    Send,
    /// A continuation has nothing left to tell, since the widening it was
    /// for was undone: the final answer stands, and the turn takes queued
    /// follow-ups or ends as it would have at that answer.
    Finish,
}

/// A note at the end of the context, not sent yet.
struct Placed {
    /// The tool result or custom message that carries it.
    node: NodeId,
    /// The tool result's content without the note; `None` for a custom
    /// message, which is only the note.
    original: Option<Vec<ContentBlock>>,
    /// Whether it follows a final answer it asks the model to continue.
    continuation: bool,
    text: String,
}

impl Notice {
    /// A request was sent: what it told the model is what the model knows.
    pub(super) fn sent(&mut self) {
        if let Some(view) = self.telling.take() {
            self.told = Some(view);
        }
        self.placed = None;
        self.continuing = false;
    }
}

/// The end of the context a request is built from.
enum Tail {
    /// A tool result of its own node, which a context edit can extend.
    Result {
        node: NodeId,
        content: Vec<ContentBlock>,
    },
    /// A message of its own node, which a custom message can follow.
    Message { node: NodeId, role: Role },
    /// Agent mail, whose call and result come from one node, or nothing.
    Other,
}

impl Tail {
    fn of(projection: &NativeProjection) -> Self {
        let (Some(message), Some(source)) = (
            projection.messages.last(),
            projection
                .sources
                .iter()
                .rev()
                .find(|source| source.message_count > 0),
        ) else {
            return Self::Other;
        };
        match (message.role, source.message_count) {
            (Role::Tool, 1) => Self::Result {
                node: source.node_id,
                content: message.content.clone(),
            },
            (Role::Tool, _) => Self::Other,
            (role, _) => Self::Message {
                node: source.node_id,
                role,
            },
        }
    }

    fn node(&self) -> Option<NodeId> {
        match self {
            Self::Result { node, .. } | Self::Message { node, .. } => Some(*node),
            Self::Other => None,
        }
    }
}

/// `items` as a sentence lists them: "a", "a and b", "a, b and c".
fn sentence_list(items: &[&str]) -> String {
    match items {
        [] => String::new(),
        [one] => (*one).to_owned(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

impl Executor {
    /// Whether this chat has a tool that needs `capability`, so the section
    /// and the note name it.
    fn lists(&self, capability: AgentCapability) -> bool {
        match capability {
            AgentCapability::Browser => self.browser.is_some(),
            AgentCapability::Spawn => self.coordinated.is_some(),
            _ => true,
        }
    }

    /// Whether this chat has MCP or extension adapters, whose tools need
    /// full access.
    fn has_full_access_tools(&self) -> bool {
        self.mcp.is_some() || self.extensions.is_some()
    }

    /// What `permissions` let the model use, among the capabilities this
    /// chat lists. `None` allows everything.
    pub(super) fn view(&self, permissions: Option<AgentPermissions>) -> View {
        // Shell commands need file writes, so a cap that allows the shell
        // without them allows no shell.
        let effective = permissions
            .unwrap_or(AgentPermissions::FULL)
            .intersect(AgentPermissions::FULL);
        View(LISTED.map(|capability| {
            self.lists(capability)
                .then(|| capability.allowed_by(effective))
        }))
    }

    /// What restricts `capability` when it is off: the most deliberate
    /// restriction that excludes it, as a refusal names it.
    fn restricted_by(&self, capability: AgentCapability) -> &'static str {
        if self.research_workspace && !capability.allowed_by(AgentPermissions::RESEARCH) {
            "research workspace"
        } else if self
            .permissions
            .is_some_and(|cap| !capability.allowed_by(cap.intersect(AgentPermissions::FULL)))
        {
            "your parent's assignment"
        } else {
            "Quip settings"
        }
    }

    /// The section for `permissions`, or `None` under full access and
    /// whenever it would have nothing to say.
    fn section(&self, permissions: Option<AgentPermissions>) -> Option<String> {
        let effective = permissions?.intersect(AgentPermissions::FULL);
        if effective == AgentPermissions::FULL {
            return None;
        }
        let view = self.view(Some(effective));
        let off = view.0.contains(&Some(false));
        (off || self.has_full_access_tools()).then(|| self.section_text(view))
    }

    /// The section's text for restricted permissions that allow `view`.
    fn section_text(&self, view: View) -> String {
        let labelled = |allowed: bool| {
            LISTED
                .into_iter()
                .zip(view.0)
                .filter(move |(_, listed)| *listed == Some(allowed))
                .map(|(capability, _)| capability)
        };
        let allowed: Vec<_> = labelled(true).map(AgentCapability::label).collect();
        let mut text = format!(
            "Agent permissions now: {}.",
            if allowed.is_empty() {
                "none".to_owned()
            } else {
                sentence_list(&allowed)
            }
        );
        let groups: Vec<_> = [
            "research workspace",
            "your parent's assignment",
            "Quip settings",
        ]
        .into_iter()
        .filter_map(|source| {
            let off: Vec<_> = labelled(false)
                .filter(|capability| self.restricted_by(*capability) == source)
                .map(AgentCapability::label)
                .collect();
            (!off.is_empty()).then(|| format!("{} ({source})", sentence_list(&off)))
        })
        .collect();
        if !groups.is_empty() {
            text.push_str(&format!(" Off: {}.", groups.join("; ")));
        }
        if self.has_full_access_tools() {
            text.push_str(" MCP and extension tools need full permissions.");
        }
        text.push_str(
            " Tools that are off are not in your tool list. The user can change Quip settings at \
             any time, and a change applies at your next request. If you need something that is \
             off, say so.",
        );
        if view.allows(AgentCapability::Spawn) == Some(true) {
            text.push_str(
                " Sub-agents you start without a permissions argument get your permissions and \
                 follow the same settings.",
            );
        }
        text
    }

    /// What `projection` tells the model it may use: its section, or for a
    /// context without one, the tools it offers.
    fn told_by(&self, projection: &NativeProjection) -> View {
        projection
            .system
            .sections
            .iter()
            .find(|(name, _)| name == SECTION)
            .and_then(|(_, text)| self.read_section(text))
            // A context without a section, or with one this build did not
            // write, says what is allowed by the tools it offers.
            .unwrap_or_else(|| self.offered(&projection.system.tools))
    }

    /// The view whose section is `text`, among those this chat can be told.
    fn read_section(&self, text: &str) -> Option<View> {
        let listed: Vec<_> = (0..LISTED.len())
            .filter(|index| self.lists(LISTED[*index]))
            .collect();
        (0..1_u32 << listed.len())
            .map(|mask| {
                let mut view = View([None; LISTED.len()]);
                for (bit, index) in listed.iter().enumerate() {
                    view.0[*index] = Some(mask >> bit & 1 == 1);
                }
                view
            })
            .find(|view| self.section_text(*view) == text)
    }

    /// What `tools` show the model may use: a capability one of them needs.
    /// A missing tool says nothing, since the context may predate it.
    fn offered(&self, tools: &[ToolDefinition]) -> View {
        let offers = |capability| {
            tools.iter().any(|tool| match capability {
                AgentCapability::FileRead => tool.name == "read",
                AgentCapability::FileWrite => tool.name == "write",
                AgentCapability::Shell => tool.name == "bash",
                AgentCapability::Browser => super::browser::is_browser_tool(&tool.name),
                AgentCapability::Spawn => tool.name == "agent_spawn",
                AgentCapability::FullAccess => false,
            })
        };
        View(
            LISTED.map(|capability| (self.lists(capability) && offers(capability)).then_some(true)),
        )
    }

    /// Reads, once, what the context the execution started with told the
    /// model, before the execution patches it.
    pub(super) fn begin_notice(&self, notice: &mut Notice, loaded: &LoadedContext) {
        if !notice.started {
            notice.started = true;
            notice.told = loaded.initialized.then(|| self.told_by(&loaded.projection));
        }
    }

    /// Whether a final answer without tool calls, whose text is `text`,
    /// goes on in one more request: the permissions widened since its
    /// request was prepared, so it may say that the model could not do what
    /// it now can. Once for each set they widen to, and never after a goal
    /// report.
    pub(super) fn continues(&self, notice: &mut Notice, text: &str) -> bool {
        let (Some(prepared), Ok(current)) = (notice.prepared, self.current_permissions()) else {
            return false;
        };
        let current = self.view(current);
        if text.contains(GOAL_REPORT)
            || prepared.changes(current).allowed.is_empty()
            || notice.continued == Some(current)
        {
            return false;
        }
        notice.continued = Some(current);
        notice.continuing = true;
        true
    }

    /// At the boundary before a model request, once its tools are patched
    /// for `permissions`: puts a note of what changed since the model was
    /// last told at the end of the context, or revises the note an earlier
    /// pass put there when they changed again. A continuation whose
    /// widening was undone meanwhile has nothing to send.
    pub(super) async fn tell(
        &self,
        lease: RunLease,
        loaded: &mut LoadedContext,
        notice: &mut Notice,
        permissions: Option<AgentPermissions>,
    ) -> Result<Told, ExecutorError> {
        let now = self.view(permissions);
        notice.prepared = Some(now);
        notice.telling = Some(now);
        let change = notice
            .told
            .map(|told| told.changes(now))
            .filter(|change| !change.is_empty());
        if let Some(placed) = notice.placed.take()
            && Tail::of(&loaded.projection).node() == Some(placed.node)
        {
            let note = change
                .as_ref()
                .map(|change| change.note(placed.continuation));
            if note.as_ref() == Some(&placed.text) {
                notice.placed = Some(placed);
                return Ok(Told::Send);
            }
            // They changed again since it was put there: take it back.
            self.edit_tail(lease, loaded, placed.node, placed.original)
                .await?;
        }
        let tail = Tail::of(&loaded.projection);
        // Only a final answer ends the context of a continuation, and only a
        // note of what the model may now use gives it something to answer.
        let continuation = notice.continuing
            && matches!(
                tail,
                Tail::Message {
                    role: Role::Assistant,
                    ..
                }
            );
        let change = match change {
            Some(change) if !continuation || !change.allowed.is_empty() => change,
            _ if continuation => {
                notice.continuing = false;
                return Ok(Told::Finish);
            }
            _ => return Ok(Told::Send),
        };
        let text = change.note(continuation);
        match tail {
            Tail::Result { node, content } => {
                let mut edited = content.clone();
                edited.push(ContentBlock::text(text.clone()));
                self.edit_tail(lease, loaded, node, Some(edited)).await?;
                notice.placed = Some(Placed {
                    node,
                    original: Some(content),
                    continuation,
                    text,
                });
            }
            Tail::Message { .. } => {
                let payload = NodePayload::CustomMessage {
                    kind: PERMISSIONS_NOTE.into(),
                    content: vec![ContentBlock::text(text.clone())],
                    display: false,
                };
                self.append(lease, &loaded.branch, payload).await?;
                *loaded = self.load_context(loaded.branch.id).await?;
                if let Some(node) = Tail::of(&loaded.projection).node() {
                    notice.placed = Some(Placed {
                        node,
                        original: None,
                        continuation,
                        text,
                    });
                }
            }
            // The note waits for a request it can go in.
            Tail::Other => notice.telling = None,
        }
        Ok(Told::Send)
    }

    /// Replaces the content of `node` at the end of the context, or removes
    /// it with `None`, and loads the context again.
    async fn edit_tail(
        &self,
        lease: RunLease,
        loaded: &mut LoadedContext,
        target: NodeId,
        replacement: Option<Vec<ContentBlock>>,
    ) -> Result<(), ExecutorError> {
        let edit = NodePayload::ContextEdit {
            target,
            replacement,
        };
        self.append(lease, &loaded.branch, edit).await?;
        *loaded = self.load_context(loaded.branch.id).await?;
        Ok(())
    }

    /// Adds the section for `permissions` to `patch` when it differs from
    /// the one `projection` has, or removes it when they allow everything.
    pub(super) fn permissions_section_patch(
        &self,
        projection: &NativeProjection,
        patch: &mut SystemPatch,
        permissions: Option<AgentPermissions>,
    ) {
        let previous = projection
            .system
            .sections
            .iter()
            .find(|(name, _)| name == SECTION)
            .map(|(_, text)| text);
        let desired = self.section(permissions);
        if previous != desired.as_ref() {
            patch.sections.push((SECTION.into(), desired));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_note_names_only_capabilities_both_views_know() {
        let before = View([Some(true), Some(false), Some(false), None, Some(true)]);
        let now = View([Some(true), Some(true), Some(true), Some(true), Some(false)]);
        let change = before.changes(now);
        assert_eq!(
            change.note(false),
            "[Quip] Agent permissions changed. Now allowed: file writes, shell commands. No \
             longer allowed: sub-agents."
        );
        assert!(now.changes(now).is_empty());
        assert_eq!(
            now.changes(before).note(false),
            "[Quip] Agent permissions changed. Now allowed: sub-agents. No longer allowed: file \
             writes, shell commands."
        );
    }

    #[test]
    fn a_continuation_note_asks_the_model_to_continue_or_say_ok() {
        let before = View([Some(true), Some(true), Some(false), None, None]);
        let now = View([Some(true), Some(true), Some(true), None, None]);
        assert_eq!(
            before.changes(now).note(true),
            "[Quip] Agent permissions changed while you were writing your last message. Now \
             allowed: shell commands. If you stopped because you lacked them, continue now; \
             otherwise reply only with \"OK\"."
        );
    }

    #[test]
    fn lists_read_as_a_sentence() {
        assert_eq!(sentence_list(&["a"]), "a");
        assert_eq!(sentence_list(&["a", "b"]), "a and b");
        assert_eq!(sentence_list(&["a", "b", "c"]), "a, b and c");
    }
}
