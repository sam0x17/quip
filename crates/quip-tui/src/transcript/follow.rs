//! Following the newest window of a branch (performance design R-P3): the
//! network worker sends each newer window of the branch the client shows,
//! and the transcript keeps what it prepared for the nodes both windows
//! hold instead of preparing the whole window again.

use super::{Item, Transcript};
use quip_types::ConversationNode;

impl Transcript {
    /// Show `nodes`, the newest window of the branch whose newest window
    /// `shown` the transcript shows, as [`Transcript::replace`] shows it, but
    /// without preparing again the nodes both windows hold: entries before
    /// `nodes`' first leave, and the nodes after `shown`'s last are added. A
    /// window that does not continue `shown` replaces it.
    pub(crate) fn follow(&mut self, shown: &[ConversationNode], nodes: &[ConversationNode]) {
        let Some(kept) = continued(shown, nodes) else {
            return self.replace(nodes);
        };
        // Every entry from the window's first node on stays; those before it
        // leave. Entries that start later were already let go by the bounds.
        let first = nodes[0].id;
        if self.contains_node(first) {
            while self.entries.front().is_some_and(|entry| entry.id != first) {
                if let Some(entry) = self.entries.pop_front() {
                    self.bytes -= entry.bytes;
                    self.earlier_history = true;
                    self.cached_width = None;
                }
            }
        }
        for node in &nodes[kept..] {
            self.append(node);
        }
        // `replace`'s rule for clicks: they hold for items still in the
        // window. The tests below compare the two after every step.
        let mut overrides = std::mem::take(&mut self.overrides);
        overrides.retain(|item, _| match item.node() {
            Some(node) => self.contains_node(node),
            None => matches!(item, Item::Tool(id) if self.shows_call(id)),
        });
        self.overrides = overrides;
    }
}

/// How many of `nodes`' first nodes are the last nodes of `shown`, when
/// `nodes` continues `shown`: it begins inside `shown` and holds its last
/// node. `None` when it does not, or either is empty.
fn continued(shown: &[ConversationNode], nodes: &[ConversationNode]) -> Option<usize> {
    let last = shown.last()?.id;
    let kept = nodes.iter().rposition(|node| node.id == last)? + 1;
    let start = shown.len().checked_sub(kept)?;
    shown[start..]
        .iter()
        .zip(&nodes[..kept])
        .all(|(old, new)| old.id == new.id)
        .then_some(kept)
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::{BranchId, ContentBlock, Message, NodeId, NodePayload, Role, SessionId};

    fn node(payload: NodePayload) -> ConversationNode {
        ConversationNode {
            step_ms: None,
            id: NodeId::new(),
            session_id: SessionId::new(),
            branch_id: BranchId::new(),
            parent: None,
            payload,
            created_at: 1,
        }
    }

    fn message(role: Role, text: String) -> ConversationNode {
        node(NodePayload::Message(Message::text(role, text)))
    }

    /// An assistant message that reads `call_id`.
    fn read_call(call_id: &str) -> ConversationNode {
        let mut request = Message::text(Role::Assistant, "");
        request.content = vec![ContentBlock::ToolCall {
            call_id: call_id.into(),
            name: "read".into(),
            arguments: serde_json::json!({ "path": call_id }),
            item: None,
        }];
        node(NodePayload::Message(request))
    }

    /// An assistant reply with a thinking run before its text.
    fn reply(text: String) -> ConversationNode {
        let mut reply = Message::text(Role::Assistant, "");
        reply.content = vec![
            ContentBlock::thinking(format!("thinking before {text}")),
            ContentBlock::text(text),
        ];
        node(NodePayload::Message(reply))
    }

    fn tool_result(call_id: &str, text: String) -> ConversationNode {
        let mut result = Message::text(Role::Tool, "");
        result.content = vec![ContentBlock::text(text)];
        result.tool_call_id = Some(call_id.into());
        node(NodePayload::Message(result))
    }

    fn lines(transcript: &mut Transcript, width: u16) -> String {
        transcript
            .rows(width)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The branch grown by `count` nodes, turn after turn of a request, a
    /// read call, its result and a reply that thinks first, each linked to
    /// the one before.
    fn grow(branch: &mut Vec<ConversationNode>, count: usize) {
        for _ in 0..count {
            let index = branch.len();
            let call = format!("call-{}", index / 4);
            let mut next = match index % 4 {
                0 => message(Role::User, format!("request {index}")),
                1 => read_call(&call),
                2 => tool_result(&call, format!("contents {index}")),
                _ => reply(format!("reply {index}")),
            };
            next.parent = branch.last().map(|node| node.id);
            branch.push(next);
        }
    }

    /// The branch's newest window, as the daemon pages it.
    fn newest(branch: &[ConversationNode]) -> &[ConversationNode] {
        &branch[branch.len().saturating_sub(100)..]
    }

    fn assert_same(followed: &mut Transcript, full: &mut Transcript, step: usize) {
        let ids = |transcript: &Transcript| -> Vec<NodeId> {
            transcript.entries.iter().map(|entry| entry.id).collect()
        };
        assert_eq!(ids(followed), ids(full), "entries after step {step}");
        assert_eq!(followed.bytes, full.bytes, "bytes after step {step}");
        assert_eq!(
            followed.earlier_history, full.earlier_history,
            "earlier history after step {step}"
        );
        assert_eq!(
            followed.overrides, full.overrides,
            "clicks kept after step {step}"
        );
        for width in [20, 80, 120, 200] {
            assert_eq!(
                lines(followed, width),
                lines(full, width),
                "rows at width {width} after step {step}"
            );
        }
    }

    #[test]
    fn following_the_newest_window_shows_what_reading_it_in_full_shows() {
        let mut branch = Vec::new();
        grow(&mut branch, 6);
        let mut followed = Transcript::new();
        let mut full = Transcript::new();
        followed.replace(newest(&branch));
        full.replace(newest(&branch));
        let mut shown = newest(&branch).to_vec();
        assert_same(&mut followed, &mut full, 0);
        // Clicks on everything drawn, tool boxes and thinking runs, all of
        // which later leave the window, and a notice.
        lines(&mut followed, 80);
        lines(&mut full, 80);
        let opened = Item::Tool("call-0".into());
        let drawn: Vec<Item> = followed
            .drawn()
            .map(|drawn| drawn.region.item.clone())
            .collect();
        assert!(drawn.contains(&opened));
        let thought = Item::Thinking {
            node: branch[3].id,
            run: 0,
        };
        assert!(drawn.contains(&thought), "{drawn:?}");
        for item in &drawn {
            assert_eq!(followed.toggle(item), full.toggle(item), "{item:?}");
        }
        assert!(!followed.overrides.is_empty());
        followed.add_notice("compacting".into(), true);
        full.add_notice("compacting".into(), true);
        // Commits of one node, none, a few, enough to push the oldest out of
        // the window, and more than it holds.
        for (step, count) in [1, 0, 5, 30, 64, 1, 120, 2].into_iter().enumerate() {
            grow(&mut branch, count);
            let window = newest(&branch);
            followed.follow(&shown, window);
            full.replace(window);
            assert_same(&mut followed, &mut full, step + 1);
            shown = window.to_vec();
        }
        assert!(followed.earlier_history);
        assert!(!followed.overrides.contains_key(&opened));
        assert!(!followed.overrides.contains_key(&thought));
        // Another branch's window does not continue the one shown.
        let mut fork = branch[..branch.len() - 3].to_vec();
        grow(&mut fork, 2);
        followed.follow(&shown, newest(&fork));
        full.replace(newest(&fork));
        assert_same(&mut followed, &mut full, 9);
        shown = newest(&fork).to_vec();
        grow(&mut fork, 3);
        followed.follow(&shown, newest(&fork));
        full.replace(newest(&fork));
        assert_same(&mut followed, &mut full, 10);
    }

    #[test]
    fn a_window_continues_the_shown_one_only_through_its_newest_node() {
        let mut branch = Vec::new();
        grow(&mut branch, 8);
        assert_eq!(continued(&branch[..5], &branch[2..8]), Some(3));
        assert_eq!(continued(&branch[..5], &branch[..5]), Some(5));
        // The shown window's newest node is not in the new one.
        assert_eq!(continued(&branch[..5], &branch[5..8]), None);
        assert_eq!(continued(&[], &branch), None);
        // The nodes before it differ.
        let mut other = branch[..5].to_vec();
        other[3] = branch[6].clone();
        assert_eq!(continued(&other, &branch[..8]), None);
    }
}
