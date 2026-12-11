use super::{ContentError, LegacySession};
use std::collections::BTreeMap;

/// Source indices are distinct from insertion order. The parser proves the
/// graph acyclic, so iterative DFS can compute subtree intervals for reference
/// checks without walking the same branch repeatedly.
pub(super) struct Graph<'a> {
    pub session: &'a LegacySession,
    pub order: Vec<usize>,
    pub leaves: Vec<usize>,
    parents: Vec<Option<usize>>,
    positions: Vec<usize>,
    depths: Vec<usize>,
    ends: Vec<usize>,
    by_id: BTreeMap<&'a str, usize>,
}

impl<'a> Graph<'a> {
    pub fn new(session: &'a LegacySession) -> Self {
        let entries = session.entries();
        let by_id: BTreeMap<_, _> = entries
            .iter()
            .enumerate()
            .map(|(index, entry)| (entry.id.as_str(), index))
            .collect();
        let parents: Vec<_> = entries
            .iter()
            .map(|entry| entry.parent_id.as_ref().map(|id| by_id[id.as_str()]))
            .collect();
        let mut children = vec![Vec::new(); entries.len()];
        let mut roots = Vec::new();
        for (index, &parent) in parents.iter().enumerate() {
            if let Some(parent) = parent {
                children[parent].push(index);
            } else {
                roots.push(index);
            }
        }
        let leaves = children
            .iter()
            .enumerate()
            .filter_map(|(index, children)| children.is_empty().then_some(index))
            .collect();
        let mut positions = vec![0; entries.len()];
        let mut depths = vec![0; entries.len()];
        let mut ends = vec![0; entries.len()];
        let mut order = Vec::with_capacity(entries.len());
        let mut pending: Vec<_> = roots
            .into_iter()
            .rev()
            .map(|index| (index, false))
            .collect();
        while let Some((index, visited)) = pending.pop() {
            if visited {
                ends[index] = order.len();
            } else {
                positions[index] = order.len();
                depths[index] = parents[index].map_or(0, |parent| depths[parent] + 1);
                order.push(index);
                pending.push((index, true));
                pending.extend(children[index].iter().rev().map(|&child| (child, false)));
            }
        }
        Self {
            session,
            order,
            leaves,
            parents,
            positions,
            depths,
            ends,
            by_id,
        }
    }

    pub fn position(&self, index: usize) -> usize {
        self.positions[index]
    }
    pub fn depth(&self, index: usize) -> usize {
        self.depths[index]
    }
    pub fn parent(&self, index: usize) -> Option<usize> {
        self.parents[index]
    }
    pub fn resolve(&self, id: &str) -> Result<usize, ContentError> {
        self.by_id
            .get(id)
            .copied()
            .ok_or(ContentError::Invalid("Pi entry reference does not exist"))
    }
    pub fn is_ancestor(&self, ancestor: usize, descendant: usize) -> bool {
        (self.positions[ancestor] + 1..self.ends[ancestor]).contains(&self.positions[descendant])
    }
}
