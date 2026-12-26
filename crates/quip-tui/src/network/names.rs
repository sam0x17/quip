//! Names for the attached chat's parent and child agents, which agent rows
//! and mail rows show in place of IDs (design 3.10). A spawn can supply
//! an explicit name. For other children, including those named by the
//! daemon, the worker reads the chat's children (`ListAgents`) and their
//! sessions (`GetSession`) before painting the window. A failed lookup
//! leaves the short ID visible until a later window resolves the name.

use super::Worker;
use crate::transcript::{AgentNames, names_in};
use quip_types::{ClientAction, ConversationNode, ServerResult, Session, SessionId};
use std::collections::{HashMap, HashSet};

/// Children read in one `ListAgents` page.
const PAGE: u32 = 256;
/// Pages read for one window before the rest go unnamed.
const PAGES: usize = 8;
/// Children asked for by name for one window.
const LOOKUPS: usize = 64;
/// The longest name kept; rows show fewer columns.
const NAME_CHARS: usize = 64;

/// What the daemon said about the agents the attached chat's windows
/// referred to.
#[derive(Default)]
pub(super) struct Names {
    session: Option<SessionId>,
    /// `None`: neither the chat's parent nor one of its children.
    known: HashMap<SessionId, Option<String>>,
}

impl Names {
    /// Forget the chat's names.
    pub(super) fn forget(&mut self) {
        *self = Self::default();
    }

    /// What is known of `id`: `Some(None)` for an agent that is neither
    /// the chat's parent nor its child.
    #[cfg(test)]
    pub(super) fn known(&self, id: SessionId) -> Option<Option<&str>> {
        self.known.get(&id).map(Option::as_deref)
    }
}

impl Worker {
    /// The names of the agents `nodes` refer to: the parent is `main` when
    /// it is the root chat, and a child is named by its spawn in the window
    /// or else by its session.
    pub(super) async fn names_for(
        &mut self,
        session: &Session,
        nodes: &[ConversationNode],
    ) -> AgentNames {
        if self.agent_names.session != Some(session.id) {
            self.agent_names = Names {
                session: Some(session.id),
                known: HashMap::new(),
            };
        }
        let (spawned, referred, waited_for) = names_in(nodes);
        let wanted: Vec<SessionId> = referred
            .iter()
            .copied()
            .filter(|id| *id != session.id && !self.agent_names.known.contains_key(id))
            .collect();
        if let Some(parent) = session.parent_id
            && wanted.contains(&parent)
            && let Ok(ServerResult::Session(found)) = self
                .ask(ClientAction::GetSession { session_id: parent })
                .await
            && found.id == parent
        {
            let name = if found.parent_id.is_none() {
                "main".to_owned()
            } else {
                found.name.chars().take(NAME_CHARS).collect()
            };
            self.agent_names.known.insert(parent, Some(name));
        }
        let wanted: Vec<SessionId> = wanted
            .into_iter()
            .filter(|id| Some(*id) != session.parent_id)
            .collect();
        if !wanted.is_empty() {
            self.name_children(session.id, wanted, waited_for).await;
        }
        let mut names: AgentNames = referred
            .iter()
            .filter_map(|id| {
                let name = self.agent_names.known.get(id)?.clone()?;
                Some((*id, name))
            })
            .collect();
        // Keep explicit names consistent with the original launch.
        names.extend(spawned);
        names
    }

    /// Learn which of `wanted` are children of `parent`, and their names.
    /// An agent the daemon could not answer for is asked about again with
    /// the next window.
    async fn name_children(
        &mut self,
        parent: SessionId,
        wanted: Vec<SessionId>,
        waited_for: Option<SessionId>,
    ) {
        let mut missing: HashSet<SessionId> = wanted.iter().copied().collect();
        let mut children = Vec::new();
        let mut after = None;
        let mut answered = true;
        for _ in 0..PAGES {
            let Ok(ServerResult::Agents(records)) = self
                .ask(ClientAction::ListAgents {
                    parent_id: parent,
                    after,
                    limit: PAGE,
                    visible_only: false,
                    include_capacity: false,
                })
                .await
            else {
                answered = false;
                break;
            };
            for record in &records {
                if record.parent_id != parent || !missing.remove(&record.id) {
                    continue;
                }
                if children.len() < LOOKUPS {
                    children.push(record.id);
                } else if Some(record.id) == waited_for {
                    // Keep daemon order unless the latest wait would miss out.
                    children[LOOKUPS - 1] = record.id;
                }
            }
            // The byte limit can end even a short page. Children are ordered
            // by ID, so only the missing IDs after this cursor can still turn up.
            match records.last() {
                Some(last) if missing.iter().any(|id| *id > last.id) => {
                    after = Some(last.id);
                }
                _ => break,
            }
        }
        // Past the pages read, an agent goes unnamed rather than costing
        // every window the same requests.
        if answered {
            for id in missing {
                self.agent_names.known.insert(id, None);
            }
        }
        for child in children {
            if let Ok(ServerResult::Session(found)) = self
                .ask(ClientAction::GetSession { session_id: child })
                .await
                && found.id == child
                && found.parent_id == Some(parent)
            {
                let name = found.name.chars().take(NAME_CHARS).collect();
                self.agent_names.known.insert(child, Some(name));
            }
        }
    }
}
