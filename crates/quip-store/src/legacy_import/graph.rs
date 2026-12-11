use super::*;
use std::collections::{BTreeSet, HashMap};

pub(super) struct ImportGraph {
    /// The reopened head appears first, even when it is an interior node.
    pub branch_heads: Vec<Option<NodeId>>,
    pub branch_for_entry: Vec<usize>,
    pub depth: Vec<u64>,
    pub by_id: HashMap<NodeId, usize>,
}

impl ImportGraph {
    pub fn new(input: &PreparedImport) -> Result<Self> {
        let count = input.entries.len();
        let mut by_id = HashMap::with_capacity(count);
        let mut source_ids = BTreeSet::new();
        let mut source_lines = BTreeSet::new();
        let mut parent = Vec::with_capacity(count);
        let mut depth = Vec::<u64>::with_capacity(count);
        let mut children = vec![Vec::new(); count];
        let mut roots = Vec::new();
        let mut last_line = None;
        for (index, entry) in input.entries.iter().enumerate() {
            if !bounded_id(&entry.source_id)
                || entry.source_line < 2
                || !valid_digest(&entry.source_sha256)
                || !source_ids.insert(entry.source_id.as_str())
                || !source_lines.insert(entry.source_line)
            {
                return Err(invalid(
                    "legacy import entry identity, source line, or digest is invalid",
                ));
            }
            let previous = match (&entry.source_parent_id, entry.parent) {
                (None, None) => {
                    roots.push(index);
                    None
                }
                (Some(source), Some(native)) => {
                    let Some(&p): Option<&usize> = by_id.get(&native) else {
                        return Err(invalid("legacy import parent must precede its child"));
                    };
                    if input.entries[p].source_id != *source {
                        return Err(invalid("legacy import native and source parents disagree"));
                    }
                    children[p].push(index);
                    Some(p)
                }
                _ => return Err(invalid("legacy import native and source parents disagree")),
            };
            if by_id.insert(entry.id, index).is_some() {
                return Err(invalid("legacy import entry node IDs must be unique"));
            }
            parent.push(previous);
            depth.push(previous.map_or(1, |p| depth[p] + 1));
            if last_line.is_none_or(|(line, _)| entry.source_line > line) {
                last_line = Some((entry.source_line, entry.id));
            }
        }
        if last_line.map(|(_, id)| id) != input.reopened_head {
            return Err(invalid(
                "legacy import must reopen its last serialized entry",
            ));
        }
        let leaves = input
            .entries
            .iter()
            .enumerate()
            .filter(|(index, _)| children[*index].is_empty())
            .map(|(_, entry)| entry.id)
            .collect::<BTreeSet<_>>();
        if input.heads.len() != leaves.len()
            || input.heads.iter().copied().collect::<BTreeSet<_>>() != leaves
        {
            return Err(invalid(
                "legacy import branch heads must cover every tree leaf",
            ));
        }
        let intervals = ancestry_intervals(&roots, &children);
        for (index, entry) in input.entries.iter().enumerate() {
            validate_payload(input, entry, index, &by_id, &intervals)?;
        }
        let branch_heads: Vec<_> = std::iter::once(input.reopened_head)
            .chain(
                input
                    .heads
                    .iter()
                    .copied()
                    .map(Some)
                    .filter(|head| *head != input.reopened_head),
            )
            .collect();
        let mut branch_for_entry = vec![usize::MAX; count];
        for (branch, head) in branch_heads.iter().copied().enumerate() {
            let mut cursor = head.map(|head| by_id[&head]);
            while let Some(index) = cursor {
                if branch_for_entry[index] != usize::MAX {
                    break;
                }
                branch_for_entry[index] = branch;
                cursor = parent[index];
            }
        }
        Ok(Self {
            branch_heads,
            branch_for_entry,
            depth,
            by_id,
        })
    }

    pub fn head_depth(&self, head: Option<NodeId>) -> u64 {
        head.map_or(0, |id| self.depth[self.by_id[&id]])
    }
}

/// DFS over an explicit stack keeps deep conversations off the call stack and
/// makes reference validation constant time per edit or checkpoint.
fn ancestry_intervals(roots: &[usize], children: &[Vec<usize>]) -> Vec<(usize, usize)> {
    let mut intervals = vec![(0, 0); children.len()];
    let mut clock = 0;
    let mut stack: Vec<_> = roots.iter().rev().map(|&root| (root, false)).collect();
    while let Some((index, exiting)) = stack.pop() {
        if exiting {
            intervals[index].1 = clock;
        } else {
            intervals[index].0 = clock;
            clock += 1;
            stack.push((index, true));
            stack.extend(children[index].iter().rev().map(|&child| (child, false)));
        }
    }
    intervals
}

fn validate_payload(
    input: &PreparedImport,
    entry: &PreparedImportEntry,
    index: usize,
    by_id: &HashMap<NodeId, usize>,
    intervals: &[(usize, usize)],
) -> Result<()> {
    let resolve = |id: NodeId| {
        by_id
            .get(&id)
            .copied()
            .ok_or_else(|| invalid("legacy import node refers outside its source tree"))
    };
    let ancestor = |id: NodeId| {
        let target = resolve(id)?;
        let (start, end) = intervals[target];
        if target == index || !(start..end).contains(&intervals[index].0) {
            return Err(invalid(
                "legacy import edit or checkpoint must refer to an ancestor",
            ));
        }
        Ok(target)
    };
    match &entry.payload {
        NodePayload::ContextEdit { target, .. } => {
            let target = ancestor(*target)?;
            if !matches!(
                input.entries[target].payload,
                NodePayload::Message(Message {
                    role: Role::User | Role::Assistant | Role::Tool,
                    ..
                }) | NodePayload::CustomMessage { .. }
            ) {
                return Err(invalid(
                    "legacy import edit must target a conversational message",
                ));
            }
        }
        NodePayload::Compaction {
            first_kept: Some(id),
            ..
        } => {
            ancestor(*id)?;
        }
        NodePayload::BranchSummary { from, .. } => {
            resolve(*from)?;
        }
        NodePayload::InterruptedAssistant { .. } => {
            return Err(invalid(
                "legacy import cannot attach diagnostic history to a native run",
            ));
        }
        NodePayload::ImportedOpaque { .. } if !input.read_only => {
            return Err(invalid(
                "opaque imported history requires a read-only import",
            ));
        }
        _ => {}
    }
    validate_record_size(&entry.payload)
}
