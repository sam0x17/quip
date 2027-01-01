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
//! What the model was last told is read from the journal when an execution
//! starts: the system state as of the last message it wrote, or of a note
//! it has yet to read. A change patched in before a pause or a restart, and
//! not sent, is still noted.

use super::*;
use crate::context::SystemState;
use quip_types::AgentCapability;
use std::collections::HashSet;

/// The system section that describes restricted permissions.
pub(super) const SECTION: &str = "agent_permissions";

/// The system section that carries a goal attempt's instructions.
const GOAL_SECTION: &str = "active_goal";

/// The kind of the hidden custom message that carries a note where no tool
/// result can.
pub const PERMISSIONS_NOTE: &str = "quip_permissions";

/// How every note begins, so that one ending a tool result is told apart.
const NOTE_START: &str = "[Quip] Agent permissions changed.";

/// Whether `content`, a tool result's, ends with a note.
fn ends_with_note(content: &[ContentBlock]) -> bool {
    matches!(content.last(), Some(ContentBlock::Text { text, .. }) if text.starts_with(NOTE_START))
}

/// Whether `edited`, a context edit's replacement for a tool result whose
/// own content is `original`, is that content with a note appended, as a
/// request's note is put in the tool result it answers. The note is then
/// Quip's, not the tool's, and stays outside the result's data wrapper.
pub(crate) fn appends_note(original: &[ContentBlock], edited: &[ContentBlock]) -> bool {
    edited.len() == original.len() + 1
        && edited.starts_with(original)
        && matches!(edited.last(), Some(ContentBlock::Text { text, .. }) if is_note(text))
}

/// Whether `text` is exactly a note `Change::note` could write: what it
/// starts with, then what is allowed now, what is no longer allowed or both,
/// naming only listed capabilities.
fn is_note(text: &str) -> bool {
    let Some(mut rest) = text.strip_prefix(NOTE_START) else {
        return false;
    };
    let mut changed = false;
    for lead in [" Now allowed: ", " No longer allowed: "] {
        let Some(after) = rest.strip_prefix(lead) else {
            continue;
        };
        let Some((labels, tail)) = after.split_once('.') else {
            return false;
        };
        if !labels
            .split(", ")
            .all(|label| LISTED.iter().any(|listed| listed.label() == label))
        {
            return false;
        }
        rest = tail;
        changed = true;
    }
    changed && rest.is_empty()
}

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

    /// The one line that tells the model of this change.
    fn note(&self) -> String {
        let labels = |capabilities: &[AgentCapability]| {
            capabilities
                .iter()
                .map(|capability| capability.label())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let mut text = String::from(NOTE_START);
        if !self.allowed.is_empty() {
            text.push_str(&format!(" Now allowed: {}.", labels(&self.allowed)));
        }
        if !self.revoked.is_empty() {
            text.push_str(&format!(" No longer allowed: {}.", labels(&self.revoked)));
        }
        text
    }
}

/// What one execution told the model about its permissions, and what its
/// next request tells it.
#[derive(Default)]
pub(super) struct Notice {
    /// Whether `told` was read from the journal the execution started with.
    started: bool,
    /// What the model was last told it may use: by its last message or
    /// note when the execution started, then by each request. `None` until
    /// the model first wrote something, which needs no note before it.
    told: Option<View>,
    /// What the next request tells the model, or `None` while its note
    /// waits for a request it can go in.
    telling: Option<View>,
    /// The note the next request carries, put there at an earlier pass.
    placed: Option<Placed>,
}

/// A note at the end of the context, not sent yet.
struct Placed {
    /// The tool result or custom message that carries it.
    node: NodeId,
    /// The tool result's content without the note; `None` for a custom
    /// message, which is only the note.
    original: Option<Vec<ContentBlock>>,
    text: String,
}

impl Placed {
    // Steering or mail can follow an unsent note while the model waits.
    // Only revise the exact message we wrote if it survived compaction.
    fn present(&self, projection: &NativeProjection) -> bool {
        projection
            .message_source_ids()
            .zip(&projection.messages)
            .any(|(id, message)| {
                id == self.node
                    && matches!(message.content.split_last(),
                        Some((ContentBlock::Text { text, .. }, original))
                            if text == &self.text && original == self.original.as_deref().unwrap_or_default())
            })
    }
}

impl Notice {
    /// Record the current behavior in the normal first system patch of a
    /// saved chat. Only a chat with prior work needs an explanation. The
    /// empty receipt stays out of the prompt and survives both compaction
    /// and tool selection changes. A pending notice remains until an
    /// assistant message reads it, even if execution stops after this patch.
    pub(super) fn handoff_patch(&self, system: &SystemState, patch: &mut SystemPatch) {
        if system.section(HANDOFF_UPDATE_RECEIPT).is_some() {
            return;
        }
        patch
            .sections
            .push((HANDOFF_UPDATE_RECEIPT.into(), Some("".into())));
        if self.told.is_some() && system.section(HANDOFF_UPDATE_SECTION).is_none() {
            patch
                .sections
                .push((HANDOFF_UPDATE_SECTION.into(), Some(HANDOFF_UPDATE.into())));
        }
    }

    /// A request was sent: what it told the model is what the model knows.
    pub(super) fn sent(&mut self) {
        if let Some(view) = self.telling.take() {
            self.told = Some(view);
        }
        self.placed = None;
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
    Message(NodeId),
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
            _ => Self::Message(source.node_id),
        }
    }

    fn node(&self) -> Option<NodeId> {
        match self {
            Self::Result { node, .. } | Self::Message(node) => Some(*node),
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
    /// whenever it would have nothing to say. In a goal attempt (`goal`) it
    /// also says how to report what the settings turned off.
    fn section(&self, permissions: Option<AgentPermissions>, goal: bool) -> Option<String> {
        let effective = permissions?.intersect(AgentPermissions::FULL);
        if effective == AgentPermissions::FULL {
            return None;
        }
        let view = self.view(Some(effective));
        let off = view.0.contains(&Some(false));
        (off || self.has_full_access_tools()).then(|| self.section_text(view, goal))
    }

    /// The section's text for restricted permissions that allow `view`, in
    /// a goal attempt when `goal`.
    fn section_text(&self, view: View, goal: bool) -> String {
        // The reviewer keeps the read-only research cap. Its one writable
        // file is a daemon-provided working copy outside that workspace.
        if self.memory_migration() && view.allows(AgentCapability::FileRead) == Some(true) {
            return "Your research workspace is read-only. You may read the approved parent history. \
                    The only file you may read or edit is the temporary MEMORY.md at the path Quip \
                    provides for this review. Use the available tools and report any gaps to your parent."
                .into();
        }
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
                 follow the same settings",
            );
            // A research workspace, which the settings may make the default
            // for agent_spawn, keeps writes and the shell from a child.
            if view.allows(AgentCapability::FileWrite) == Some(true)
                || view.allows(AgentCapability::Shell) == Some(true)
            {
                text.push_str(
                    ", except that in a research workspace, which may be the configured default, \
                     they get no file writes or shell commands",
                );
            }
            text.push('.');
        }
        // The goal reads what a report names, and waits for the settings to
        // allow it. Only what the settings turned off can be named.
        let settings_off: Vec<_> = labelled(false)
            .filter(|capability| self.restricted_by(*capability) == "Quip settings")
            .collect();
        if goal && let Some(first) = settings_off.first() {
            let keys: Vec<_> = settings_off
                .iter()
                .map(|capability| format!("{} for {}", capability.key(), capability.label()))
                .collect();
            text.push_str(&format!(
                " In this goal, if the work needs something that is off in Quip settings, end your \
                 message with a quip-goal block that names it by key ({}), for example \
                 {{\"revision\":1,\"needs\":[\"{}\"]}}. The goal then waits until the user \
                 turns it on.",
                sentence_list(&keys.iter().map(String::as_str).collect::<Vec<_>>()),
                first.key()
            ));
        }
        text
    }

    /// What `system` tells the model it may use: its section, or for a
    /// context without one, the tools it offers.
    fn told_by(&self, system: &SystemState) -> View {
        system
            .section(SECTION)
            .and_then(|value| system.text_of(value))
            .and_then(|text| self.read_section(text))
            // A context without a section, or with one this build did not
            // write, says what is allowed by the tools it offers.
            .unwrap_or_else(|| self.offered(&system.tools))
    }

    /// The view whose section is `text`, among those this chat can be told,
    /// in a goal attempt or not.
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
            .find(|view| {
                [false, true]
                    .into_iter()
                    .any(|goal| self.section_text(*view, goal) == text)
            })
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

    /// Reads, once, what the model was last told when the execution starts,
    /// before it patches the context.
    pub(super) async fn begin_notice(
        &self,
        notice: &mut Notice,
        loaded: &LoadedContext,
    ) -> Result<(), ExecutorError> {
        if !notice.started {
            notice.started = true;
            if loaded.initialized {
                notice.told = self
                    .last_told(loaded.branch.id)
                    .await?
                    .map(|system| self.told_by(&system));
            }
        }
        Ok(())
    }

    /// The system state the model was last told by: as of the last message
    /// it wrote, or of a note at the end of the context that it has yet to
    /// read, whichever is later. Patches after that were written before a
    /// pause or a restart and never sent. A compaction since then, which
    /// follows a request's note, stands for both. `None` when the model
    /// wrote nothing in this context and nothing was compacted.
    async fn last_told(&self, branch: BranchId) -> Result<Option<SystemState>, ExecutorError> {
        // Newest first: the patches older than the point the model was told
        // at, back to the newest compaction.
        let mut patches = Vec::new();
        let mut edited = HashSet::new();
        let mut told = false;
        let mut before = None;
        let checkpoint = 'pages: loop {
            let page = self
                .journal
                .read_branch(branch, before, MAX_QUERY_ITEMS)
                .await?;
            let Some(last) = page.last() else {
                break None;
            };
            before = Some(last.id);
            for node in page {
                match node.payload {
                    NodePayload::Compaction {
                        system_checkpoint, ..
                    } => break 'pages Some(system_checkpoint),
                    NodePayload::SystemPatch(patch) if told => patches.push(patch),
                    NodePayload::Message(Message {
                        role: Role::Assistant,
                        ..
                    }) => told = true,
                    // A note taken back has a newer edit.
                    NodePayload::CustomMessage { kind, .. }
                        if kind == PERMISSIONS_NOTE && !edited.contains(&node.id) =>
                    {
                        told = true;
                    }
                    // The newest edit of a tool result is what it says.
                    NodePayload::ContextEdit {
                        target,
                        replacement,
                    } if !told && edited.insert(target) => {
                        told = replacement.is_some_and(|content| ends_with_note(&content));
                    }
                    _ => {}
                }
            }
        };
        if !told && checkpoint.is_none() {
            return Ok(None);
        }
        let mut system = SystemState::default();
        for patch in checkpoint.iter().chain(patches.iter().rev()) {
            system.apply(patch);
        }
        Ok(Some(system))
    }

    /// At the boundary before a model request, once its tools are patched
    /// for `permissions`: puts a note of what changed since the model was
    /// last told at the end of the context, or revises the note an earlier
    /// pass put there when they changed again.
    pub(super) async fn tell(
        &self,
        lease: RunLease,
        loaded: &mut LoadedContext,
        notice: &mut Notice,
        permissions: Option<AgentPermissions>,
    ) -> Result<(), ExecutorError> {
        let now = self.view(permissions);
        notice.telling = Some(now);
        let note = notice
            .told
            .map(|told| told.changes(now))
            .filter(|change| !change.is_empty())
            .map(|change| change.note());
        if let Some(placed) = notice.placed.take()
            && placed.present(&loaded.projection)
        {
            if note.as_ref() == Some(&placed.text) {
                notice.placed = Some(placed);
                return Ok(());
            }
            // They changed again since it was put there: take it back.
            self.edit_notice(lease, loaded, placed.node, placed.original)
                .await?;
        }
        let Some(text) = note else {
            return Ok(());
        };
        match Tail::of(&loaded.projection) {
            Tail::Result { node, content } => {
                let mut edited = content.clone();
                edited.push(ContentBlock::text(text.clone()));
                self.edit_notice(lease, loaded, node, Some(edited)).await?;
                notice.placed = Some(Placed {
                    node,
                    original: Some(content),
                    text,
                });
            }
            Tail::Message(_) => {
                let payload = NodePayload::CustomMessage {
                    kind: PERMISSIONS_NOTE.into(),
                    content: vec![ContentBlock::text(text.clone())],
                    display: false,
                };
                self.append(lease, &loaded.branch, payload).await?;
                self.reload_context(loaded).await?;
                if let Some(node) = Tail::of(&loaded.projection).node() {
                    notice.placed = Some(Placed {
                        node,
                        original: None,
                        text,
                    });
                }
            }
            // The note waits for a request it can go in.
            Tail::Other => notice.telling = None,
        }
        Ok(())
    }

    /// Replace the notice or restore the original content, then reload.
    /// A standalone notice is removed with `None`.
    async fn edit_notice(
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
        self.reload_context(loaded).await?;
        Ok(())
    }

    /// Adds the section for `permissions` to `patch` when it differs from
    /// the one `projection` has, or removes it when they allow everything.
    /// The context is a goal attempt's when it has the goal's section, or
    /// `patch` adds it.
    pub(super) fn permissions_section_patch(
        &self,
        projection: &NativeProjection,
        patch: &mut SystemPatch,
        permissions: Option<AgentPermissions>,
    ) {
        let goal = patch
            .sections
            .iter()
            .rev()
            .find(|(name, _)| name == GOAL_SECTION)
            .map_or_else(
                || {
                    projection
                        .system
                        .sections
                        .iter()
                        .any(|(name, _)| name == GOAL_SECTION)
                },
                |(_, text)| text.is_some(),
            );
        let desired = self.section(permissions, goal);
        if !projection
            .system
            .section_matches(SECTION, desired.as_deref())
        {
            patch
                .sections
                .push((SECTION.into(), desired.map(SectionText::from)));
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
            change.note(),
            "[Quip] Agent permissions changed. Now allowed: file writes, shell commands. No \
             longer allowed: sub-agents."
        );
        assert!(now.changes(now).is_empty());
        assert_eq!(
            now.changes(before).note(),
            "[Quip] Agent permissions changed. Now allowed: sub-agents. No longer allowed: file \
             writes, shell commands."
        );
    }

    #[test]
    fn lists_read_as_a_sentence() {
        assert_eq!(sentence_list(&["a"]), "a");
        assert_eq!(sentence_list(&["a", "b"]), "a and b");
        assert_eq!(sentence_list(&["a", "b", "c"]), "a, b and c");
    }
}
