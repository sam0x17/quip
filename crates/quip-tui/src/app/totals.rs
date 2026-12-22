//! The footer's token totals.

use crate::network::totals::{add, counted};
use quip_types::{ConversationNode, NodeId, SessionId, TokenUsage};

/// The footer's `↑`, `↓`, `R` and `W`. The network worker reads the whole
/// chat's totals from the daemon in the background, every branch and
/// the history before the window included, and keeps them current. Until
/// they arrive, or when the daemon could not count them, the footer counts
/// the nodes this client has read on the active branch, by the same rules.
#[derive(Debug, Default)]
pub(super) struct Totals {
    /// The worker's, and the chat they count.
    chat: Option<(SessionId, TokenUsage)>,
    counting: Option<SessionId>,
    /// The nodes read since the chat or branch was shown, and the last.
    read: TokenUsage,
    tail: Option<NodeId>,
}

impl Totals {
    /// The worker's totals for `session`; `None` when the daemon could not
    /// count them.
    pub(super) fn chat(&mut self, session: SessionId, usage: Option<TokenUsage>, counting: bool) {
        self.counting = counting.then_some(session);
        // Keep a previous whole-chat count while refreshing that same
        // anonymous chat. On failure, fall back to marked window totals.
        if !counting || usage.is_some() || self.chat.as_ref().is_none_or(|(id, _)| *id != session) {
            self.chat = usage.map(|usage| (session, usage));
        }
    }

    pub(super) fn anonymous_label(&self, session: SessionId) -> Option<&'static str> {
        if self.counting == Some(session) {
            Some("counting…")
        } else if self.chat.as_ref().is_none_or(|(id, _)| *id != session) {
            Some("partial")
        } else {
            None
        }
    }

    /// Counts read nodes from nothing again, for another chat or branch.
    /// The worker's totals stay: they name their chat.
    pub(super) fn restart(&mut self) {
        self.read = TokenUsage::default();
        self.tail = None;
    }

    /// Counts the nodes of a new window of the active branch that follow the
    /// last node counted, or all of them when it is not in the window.
    pub(super) fn read(&mut self, nodes: &[ConversationNode]) {
        let start = self
            .tail
            .and_then(|tail| nodes.iter().position(|node| node.id == tail))
            .map_or(0, |index| index + 1);
        for node in &nodes[start..] {
            if let Some(usage) = counted(node) {
                add(&mut self.read, &usage);
            }
        }
        self.tail = nodes.last().map(|node| node.id).or(self.tail);
    }

    /// What the footer shows for the chat `session`: the worker's totals
    /// when they count it, else the nodes read. Input leaves out the cached
    /// part of the prompt, which `R` and `W` show.
    pub(super) fn shown(&self, session: Option<SessionId>) -> TokenUsage {
        let usage = match &self.chat {
            Some((chat, usage)) if Some(*chat) == session => usage,
            _ => &self.read,
        };
        TokenUsage {
            input: usage
                .input
                .saturating_sub(usage.cache_read)
                .saturating_sub(usage.cache_write),
            ..usage.clone()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        App, Update,
        tests::{attached, drawn_screen},
    };
    use quip_types::{
        ConversationNode, ImportedMetadata, Message, NodeId, NodePayload, Role, SessionId,
        TokenUsage,
    };

    fn usage(input: u64, output: u64, cache_read: u64, cache_write: u64) -> TokenUsage {
        TokenUsage {
            input,
            output,
            cache_read,
            cache_write,
        }
    }

    /// The footer's statistics line.
    fn footer(app: &mut App) -> String {
        let screen = drawn_screen(app, 120, 24);
        let line = screen
            .lines()
            .find(|line| line.contains("?/0"))
            .unwrap_or_else(|| panic!("{screen}"));
        line.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// Shows a window of the active branch ending in `payloads`.
    fn read(app: &mut App, payloads: Vec<NodePayload>) {
        let branch = app.branch.clone().unwrap();
        let mut parent = None;
        let nodes = payloads
            .into_iter()
            .map(|payload| {
                let node = ConversationNode {
                    step_ms: None,
                    id: NodeId::new(),
                    parent,
                    session_id: branch.session_id,
                    branch_id: branch.id,
                    created_at: 1,
                    payload,
                };
                parent = Some(node.id);
                node
            })
            .collect();
        app.update(Update::History {
            branch,
            nodes,
            older: false,
            summaries: Vec::new(),
            names: Default::default(),
        });
    }

    fn reply(usage: TokenUsage) -> NodePayload {
        NodePayload::Message(Message {
            usage: Some(usage),
            ..Message::text(Role::Assistant, "reply")
        })
    }

    /// The whole chat's totals: input leaves out the cached part of the
    /// prompt, which `R` and `W` show.
    #[test]
    fn the_footer_shows_the_whole_chats_totals_with_input_uncached() {
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        app.update(Update::Totals {
            counting: false,
            session_id: id,
            usage: Some(usage(50, 6, 8, 3)),
        });
        assert!(footer(&mut app).starts_with("?/0 ↑39 ↓6 R8 W3 "));
    }

    /// Until the chat's totals arrive, when the daemon could not count
    /// them, and for another chat's, the footer counts the replies read.
    #[test]
    fn without_the_chats_totals_the_footer_counts_the_replies_read() {
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        read(
            &mut app,
            vec![
                reply(usage(100, 10, 60, 0)),
                NodePayload::ImportedMetadata(ImportedMetadata::Usage(usage(5, 1, 2, 0))),
            ],
        );
        let counted = "?/0 ↑45 ↓11 R62 ";
        assert!(
            footer(&mut app).starts_with(counted),
            "{}",
            footer(&mut app)
        );
        app.update(Update::Totals {
            counting: false,
            session_id: SessionId::new(),
            usage: Some(usage(9_000, 900, 0, 0)),
        });
        assert!(footer(&mut app).starts_with(counted));
        app.update(Update::Totals {
            counting: false,
            session_id: id,
            usage: None,
        });
        assert!(footer(&mut app).starts_with(counted));
        app.update(Update::Totals {
            counting: false,
            session_id: id,
            usage: Some(usage(9_000, 900, 0, 0)),
        });
        assert!(footer(&mut app).starts_with("?/0 ↑9.0k ↓900 "));
    }

    #[test]
    fn anonymous_totals_mark_a_refresh_and_never_reuse_another_chats_count() {
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        app.anonymous.id = Some(id);
        read(&mut app, vec![reply(usage(7, 2, 0, 0))]);
        let totals = |session_id, usage, counting| Update::Totals {
            session_id,
            usage,
            counting,
        };
        app.update(totals(SessionId::new(), Some(usage(999, 0, 0, 0)), false));
        app.update(totals(id, None, true));
        assert!(footer(&mut app).starts_with("?/0 counting… ↑7 ↓2 "));
        app.update(totals(id, Some(usage(90, 10, 0, 0)), false));
        assert!(footer(&mut app).starts_with("?/0 ↑90 ↓10 "));
        app.update(totals(id, None, true));
        assert!(footer(&mut app).starts_with("?/0 counting… ↑90 ↓10 "));
        app.update(totals(id, None, false));
        assert!(footer(&mut app).starts_with("?/0 partial ↑7 ↓2 "));
    }

    #[test]
    fn cache_hit_rate_and_context_follow_the_reply_model() {
        let mut app = attached();
        let from = |model: &str, usage| {
            NodePayload::Message(Message {
                model: Some(model.into()),
                usage: Some(usage),
                ..Message::text(Role::Assistant, "reply")
            })
        };
        read(&mut app, vec![from("local-qwen4", usage(100, 10, 80, 0))]);
        assert_eq!(app.context_used(), 110);
        assert!(footer(&mut app).contains("CH80.0%"));
        read(
            &mut app,
            vec![from("codex/gpt-5.5", usage(14, 41, 4096, 322))],
        );
        assert_eq!(app.context_used(), 4473);
        assert!(footer(&mut app).contains("CH92.4%"));
        read(
            &mut app,
            vec![from("local-qwen4", usage(u64::MAX, 1, 2, 0))],
        );
        assert_eq!(app.context_used(), u64::MAX);
        assert!(footer(&mut app).contains("CH0.0%"));
    }

    /// Claude and Codex replies keep the cached part of the prompt apart
    /// from their input, so `↑` is their input as recorded, on the counted
    /// replies as on the whole chat's totals, which hold the whole prompt.
    #[test]
    fn claude_and_codex_replies_show_their_recorded_input() {
        let mut app = attached();
        let id = app.session.as_ref().unwrap().id;
        let from = |model: &str, usage: TokenUsage| {
            NodePayload::Message(Message {
                model: Some(model.into()),
                usage: Some(usage),
                ..Message::text(Role::Assistant, "reply")
            })
        };
        read(
            &mut app,
            vec![
                from("claude/claude-opus-5-5", usage(14, 41, 4_096, 322)),
                from("codex/gpt-5.5", usage(1_104, 58, 4_096, 0)),
            ],
        );
        let shown = "?/0 ↑1.1k ↓99 R8.2k W322 ";
        assert!(footer(&mut app).starts_with(shown), "{}", footer(&mut app));
        // The daemon's statistics for the same replies.
        app.update(Update::Totals {
            counting: false,
            session_id: id,
            usage: Some(usage(9_632, 99, 8_192, 322)),
        });
        assert!(footer(&mut app).starts_with(shown), "{}", footer(&mut app));
    }
}
