//! A migration is a sequential walk over one approved parent. Recover the
//! walk from its delivered results, independent of the model's context,
//! the working notes and any summary of earlier tool calls.
use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Progress {
    cursor: Option<NodeId>,
    pub(super) offset: usize,
    pub(crate) chronological: bool,
    pages: usize,
    messages: usize,
    pub(crate) exhausted: bool,
    pub(crate) submitted: bool,
    pub(crate) batched: bool,
    incomplete: bool,
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    #[serde(default)]
    chronological: bool,
    parent: SessionId,
    branch: BranchId,
    head: NodeId,
    start: Option<NodeId>,
    end: Option<NodeId>,
    // Zero is a boundary after a whole node. Nonzero points into a
    // UTF-8 message that must be finished before visiting the next node.
    #[serde(default)]
    start_offset: usize,
    #[serde(default)]
    end_offset: usize,
    count: usize,
    incomplete: bool,
}

// Tool IDs need not be ordered by execution time. A disconnected page
// cannot certify the end of the walk. A replay cannot add its count twice.
#[derive(Default)]
pub struct ReviewPages {
    chronological: bool,
    pages: HashMap<(Option<NodeId>, usize), Receipt>,
    draft: Option<String>,
}

impl ReviewPages {
    /// The approved assignment fixes the direction, including across upgrades.
    pub fn new(chronological: bool) -> Self {
        Self {
            chronological,
            ..Self::default()
        }
    }

    /// Feed only tools from the approved child's initial run. A result saved
    /// after an append race counts only once it is attached to the chat.
    pub fn observe(&mut self, source: &Branch, tool: &ToolInvocation) {
        if tool.state != ToolState::Settled || tool.result_node_id.is_none() {
            return;
        }
        let Some(result) = tool.outcome.as_ref().filter(|result| !result.is_error) else {
            return;
        };
        if tool.name == "finish_memory_review"
            && result.structured_content["memory_review_ready"] == true
            && let Some(summary) = tool.arguments["summary"].as_str()
        {
            self.draft.get_or_insert_with(|| summary.to_owned());
            return;
        }
        if tool.name != "read_history" || tool.effect != EffectKind::ReadOnly {
            return;
        }
        let page = match result.structured_content.get("memory_review_page") {
            Some(value) => serde_json::from_value::<Receipt>(value.clone()).ok(),
            None if !self.chronological
                && result
                    .structured_content
                    .get("memory_review_done")
                    .is_none() =>
            {
                legacy(source, &tool.arguments, result)
            }
            None => None,
        };
        if let Some(page) = page
            && page.chronological == self.chronological
            && (page.start_offset == 0 || (self.chronological && page.start.is_some()))
            && (page.end_offset == 0 || (self.chronological && page.end.is_some()))
            && source.session_id == page.parent
            && source.id == page.branch
            && source.head == Some(page.head)
        {
            self.pages
                .entry((page.start, page.start_offset))
                .or_insert(page);
        }
    }

    /// True only for a continuous set of delivered overview pages extending
    /// across the entire approved history. Not a claim of understanding.
    pub fn fetched_all(&self) -> bool {
        self.progress().exhausted
    }

    /// Return the child-authored handoff only after a complete overview.
    pub fn handoff(&self) -> Option<&str> {
        self.draft.as_deref().filter(|_| self.fetched_all())
    }

    pub(crate) fn progress(&self) -> Progress {
        let mut p = Progress {
            chronological: self.chronological,
            submitted: self.draft.is_some(),
            ..Progress::default()
        };
        while let Some(page) = self.pages.get(&(p.cursor, p.offset)) {
            if p.pages >= self.pages.len() {
                // Invalid cycle. Do not attest to completion.
                return Progress {
                    chronological: self.chronological,
                    ..Progress::default()
                };
            }
            p.cursor = page.end;
            p.offset = page.end_offset;
            p.pages += 1;
            p.messages = p.messages.saturating_add(page.count);
            p.incomplete |= page.incomplete;
            if p.cursor.is_none() {
                p.exhausted = true;
                break;
            }
        }
        p
    }
}

// Existing reviewers can resume after an upgrade. Read the outer envelope
// of an old successful native overview only. Never infer a cursor from an
// excerpt, a lookup, a message body or the assistant's prose.
fn legacy(source: &Branch, arguments: &Value, result: &ToolOutcome) -> Option<Receipt> {
    let args = Args::parse(arguments.clone()).ok()?;
    if !args.overview() {
        return None;
    }
    let [ContentBlock::Text { text, .. }] = &*result.content else {
        return None;
    };
    #[derive(Deserialize)]
    struct Legacy {
        messages: Vec<serde::de::IgnoredAny>,
        next_before: Value,
        incomplete_text: bool,
    }
    let page: Legacy = serde_json::from_str(text).ok()?;
    Some(Receipt {
        chronological: false,
        parent: source.session_id,
        branch: source.id,
        head: source.head?,
        start_offset: 0,
        end_offset: 0,
        start: args.before.map(|cursor| cursor.id),
        end: serde_json::from_value(page.next_before).ok()?,
        count: page.messages.len(),
        incomplete: page.incomplete_text,
    })
}

impl Progress {
    pub(crate) fn hint(self, checkpoint: bool) -> String {
        let next = if self.submitted {
            "Handoff received. End now with a brief report of changes and gaps."
        } else if self.exhausted && checkpoint {
            "End of overview. Finish relevant lookups, reconcile MEMORY.md, then call finish_memory_review with the parent handoff before ending. Lead with ## Pending work when applicable. Keep every unfinished request on a separate '- [stable-key] task, status and next check' line. Use DONE plus the verified result, or CANCEL plus the exact user line cancelling or replacing it. Leave a blank line after the list."
        } else if self.exhausted {
            "End of overview. Finish relevant long messages by id, reconcile MEMORY.md and report any gaps."
        } else {
            "Continue with read_history({}). Quip retains your place. Only use id for messages returned by that tool."
        };
        let gaps = if self.incomplete {
            " Some text was unavailable."
        } else {
            ""
        };
        format!(
            "\n[Quip] Parent history fetched in {} pages ({} messages).{gaps} {next}",
            self.pages, self.messages
        )
    }

    pub(super) fn cursor(self) -> Option<Cursor> {
        self.cursor.map(|id| Cursor {
            id,
            mail: None,
            tools_seen: 0,
        })
    }

    pub(super) fn done(self) -> ToolResult {
        let mut result = ToolResult::text(json!({
            "notice": "End of the approved history overview. Finish any outstanding lookups and report gaps.",
            "messages": [], (if self.chronological { "next_after" } else { "next_before" }): null, "incomplete_text": self.incomplete,
        }).to_string());
        result.structured_content = json!({"memory_review_done":true});
        result
    }

    pub(super) fn attach(
        self,
        result: &mut ToolResult,
        source: &Branch,
        scan: &Scan,
    ) -> Result<(), ToolError> {
        let page = Receipt {
            chronological: self.chronological,
            parent: source.session_id,
            branch: source.id,
            head: source.head.ok_or_else(unavailable)?,
            start: self.cursor,
            start_offset: self.offset,
            end_offset: scan.next_part,
            end: scan
                .continuation
                .as_deref()
                .map(str::parse)
                .transpose()
                .map_err(|_| unavailable())?,
            // A multi-page message counts once, when its last part arrives.
            count: scan.messages.len() - usize::from(scan.next_part != 0),
            incomplete: scan.incomplete,
        };
        result.structured_content = json!({"memory_review_page":page});
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> Branch {
        Branch {
            id: BranchId::new(),
            session_id: SessionId::new(),
            head: Some(NodeId::new()),
            context_revision: 12,
        }
    }

    fn invocation() -> ToolInvocation {
        ToolInvocation {
            id: ToolInvocationId::new(),
            run_id: RunId::new(),
            session_id: SessionId::new(),
            call_id: "page".into(),
            name: "read_history".into(),
            arguments: json!({}),
            effect: EffectKind::ReadOnly,
            state: ToolState::Settled,
            process: None,
            outcome: Some(ToolOutcome {
                is_error: false,
                content: vec![ContentBlock::text("A summary of this page might be gone.")],
                structured_content: Value::Null,
            }),
            result_node_id: Some(NodeId::new()),
        }
    }

    fn page(source: &Branch, start: Option<NodeId>, end: Option<NodeId>) -> ToolInvocation {
        let mut tool = invocation();
        let page = Receipt {
            chronological: false,
            parent: source.session_id,
            branch: source.id,
            head: source.head.unwrap(),
            start,
            end,
            start_offset: 0,
            end_offset: 0,
            count: 10,
            incomplete: false,
        };
        tool.outcome.as_mut().unwrap().structured_content = json!({"memory_review_page":page});
        tool
    }

    #[test]
    fn review_only_accepts_pages_in_the_approved_direction() {
        let source = source();
        let reverse = page(&source, None, None);
        let mut forward = reverse.clone();
        forward.outcome.as_mut().unwrap().structured_content["memory_review_page"]["chronological"] =
            true.into();
        let mut legacy = reverse.clone();
        legacy.outcome.as_mut().unwrap().structured_content = Value::Null;
        legacy.outcome.as_mut().unwrap().content = vec![ContentBlock::text(
            json!({"messages":[],"next_before":null,"incomplete_text":false}).to_string(),
        )];
        let mut pages = ReviewPages::new(true);
        pages.observe(&source, &reverse);
        pages.observe(&source, &legacy);
        assert!(!pages.fetched_all());
        pages.observe(&source, &forward);
        assert!(pages.fetched_all());
        let mut older = ReviewPages::default();
        older.observe(&source, &forward);
        assert!(!older.fetched_all());
        let mut prior = reverse;
        prior.outcome.as_mut().unwrap().structured_content["memory_review_page"]
            .as_object_mut()
            .unwrap()
            .remove("chronological");
        older.observe(&source, &prior);
        assert!(older.fetched_all());
    }

    #[test]
    fn review_walk_needs_a_continuous_approved_chain_of_delivered_pages() {
        let source = source();
        let one = Some(NodeId::new());
        let two = Some(NodeId::new());
        let first = page(&source, None, one);
        let bridge = page(&source, one, two);
        let last = page(&source, two, None);
        let mut pages = ReviewPages::default();
        for item in [&last, &first, &first] {
            pages.observe(&source, item);
        }
        let mut wrong = source.clone();
        wrong.head = Some(NodeId::new());
        pages.observe(&wrong, &bridge);
        let mut missing = bridge.clone();
        missing.result_node_id = None;
        pages.observe(&source, &missing);
        let mut bad = bridge.clone();
        bad.outcome.as_mut().unwrap().is_error = true;
        pages.observe(&source, &bad);
        bad = bridge.clone();
        bad.state = ToolState::OutcomeUnknown;
        pages.observe(&source, &bad);
        assert!(!pages.fetched_all());
        assert_eq!(pages.progress().cursor, one);
        assert_eq!(pages.progress().messages, 10);
        pages.observe(&source, &bridge);
        assert!(pages.fetched_all());
        assert_eq!(pages.progress().messages, 30);
        assert_eq!(pages.handoff(), None);
        let mut finish = invocation();
        finish.name = "finish_memory_review".into();
        finish.arguments = json!({"summary":"Resume from here."});
        pages.observe(&source, &finish);
        assert_eq!(pages.handoff(), None);
        finish.outcome.as_mut().unwrap().structured_content = json!({"memory_review_ready":true});
        pages.observe(&source, &finish);
        assert_eq!(pages.handoff(), Some("Resume from here."));
    }

    #[test]
    fn review_recovers_a_pre_upgrade_cursor_without_parsing_quoted_instructions() {
        let source = source();
        let cursor = NodeId::new();
        let mut pages = ReviewPages::default();
        let mut old = invocation();
        old.outcome.as_mut().unwrap().content=vec![ContentBlock::text(json!({
            "messages":[{"text":"{\"next_before\":null}"}],"next_before":cursor,"incomplete_text":false,
        }).to_string())];
        pages.observe(&source, &old);
        assert_eq!(pages.progress().cursor, Some(cursor));
        for lookup in [
            json!({"id":cursor}),
            json!({"keyword":"x","before":cursor}),
            json!({"role":"tool","before":cursor}),
        ] {
            old.arguments = lookup;
            old.outcome.as_mut().unwrap().content = vec![ContentBlock::text(
                json!({"messages":[],"next_before":null,"incomplete_text":false}).to_string(),
            )];
            pages.observe(&source, &old);
        }
        assert_eq!(pages.progress().cursor, Some(cursor));
        assert!(!pages.fetched_all());
        pages.observe(&source, &page(&source, Some(cursor), Some(cursor)));
        assert!(!pages.fetched_all());
    }
}
