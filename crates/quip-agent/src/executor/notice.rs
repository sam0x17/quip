//! What the model is told about its agent permissions.
//!
//! Under full access nothing: no section, no note and no journal node, so a
//! full-access request is what it was before the executor told the model
//! anything. While the effective permissions are restricted, the system
//! prompt carries a section that says what they allow and what restricts the
//! rest, patched together with the tools they change.

use super::*;
use quip_types::AgentCapability;

/// The system section that describes restricted permissions.
pub(super) const SECTION: &str = "agent_permissions";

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
    fn lists_read_as_a_sentence() {
        assert_eq!(sentence_list(&["a"]), "a");
        assert_eq!(sentence_list(&["a", "b"]), "a and b");
        assert_eq!(sentence_list(&["a", "b", "c"]), "a, b and c");
    }
}
