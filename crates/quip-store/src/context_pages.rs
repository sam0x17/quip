//! A bounded read of the immutable path needed to project a branch.
//! The journal and the paged client fallback share the stopping rules.

use crate::*;

/// The last projection's immutable head and the allowance its records used.
/// Keep this with the projection itself, never with a branch advanced by writes.
#[derive(Clone, Debug)]
pub struct ContextCursor {
    branch: Branch,
    bytes: usize,
    messages: usize,
}

impl ContextCursor {
    pub fn branch(&self) -> &Branch {
        &self.branch
    }
}

/// Bounds apply to the whole active context, including any reused prefix.
#[derive(Clone, Debug)]
pub struct ContextRequest {
    pub branch_id: BranchId,
    pub max_messages: usize,
    pub max_text_bytes: usize,
    pub after: Option<ContextCursor>,
}

#[derive(Debug)]
pub struct ContextPages {
    pub cursor: ContextCursor,
    /// Newest first. Includes retained system records, so the caller can
    /// tell whether the branch ever initialized a system prompt.
    pub nodes: Vec<ConversationNode>,
    /// True only for an unchanged projection or a proven append-only path
    /// back to the requested cursor, without edits or checkpoints.
    pub appended: bool,
}

/// Projection budgets are client policy, separate from journal errors.
#[derive(Debug)]
pub enum ContextRead {
    Complete(ContextPages),
    TextLimit,
    MessageLimit,
}

/// Incremental reader for journals which only support history pages. A page
/// may contain earlier records than the checkpoint needs. Stop feeding it
/// when `next_id` returns `None`.
pub struct ContextReader {
    request: ContextRequest,
    pages: ContextPages,
    next: Option<NodeId>,
    first_kept: Option<NodeId>,
    selected: usize,
    walked: u64,
    cycle_anchor: Option<NodeId>,
    limit: Option<ContextRead>,
}

impl ContextReader {
    pub fn new(mut request: ContextRequest, branch: Branch) -> Result<Self> {
        if branch.id != request.branch_id {
            return Err(StoreError::Corrupt("unexpected context branch".into()));
        }
        request.after = request.after.filter(|cursor| {
            let previous = &cursor.branch;
            previous.id == branch.id
                && previous.session_id == branch.session_id
                && previous.context_revision <= branch.context_revision
                && cursor.bytes <= request.max_text_bytes
                && cursor.messages <= request.max_messages
        });
        let mut reader = Self {
            request,
            next: branch.head,
            cycle_anchor: branch.head,
            pages: ContextPages {
                cursor: ContextCursor {
                    branch,
                    bytes: 0,
                    messages: 0,
                },
                nodes: Vec::new(),
                appended: false,
            },
            first_kept: None,
            selected: 0,
            walked: 0,
            limit: None,
        };
        reader.try_reuse();
        Ok(reader)
    }

    /// The next record in this walk. A full read stops at the first node
    /// retained by the newest checkpoint, even if that node is excluded.
    pub fn next_id(&self) -> Option<NodeId> {
        self.next
    }

    /// Matching revisions alone cannot prove an append. The parent walk
    /// must reach the old head at exactly the revision distance, including
    /// shell records excluded from model context.
    fn try_reuse(&mut self) {
        let Some(previous) = self.request.after.as_ref() else {
            return;
        };
        let cursor = &mut self.pages.cursor;
        let distance = cursor.branch.context_revision - previous.branch.context_revision;
        if self.walked < distance && self.next != previous.branch.head {
            return;
        }
        if self.walked == distance
            && self.next == previous.branch.head
            && cursor.bytes <= self.request.max_text_bytes - previous.bytes
            && cursor.messages <= self.request.max_messages - previous.messages
        {
            cursor.bytes += previous.bytes;
            cursor.messages += previous.messages;
            self.pages.appended = true;
            self.next = None;
        }
        // On a rewind, a gap or a tighter budget, finish a full walk
        // instead. This also preserves the first limit the full read hits.
        self.request.after = None;
    }

    pub fn push(&mut self, node: ConversationNode) -> Result<()> {
        let branch = &self.pages.cursor.branch;
        if self.next != Some(node.id) || node.session_id != branch.session_id {
            return Err(StoreError::Corrupt("invalid context ancestry".into()));
        }
        self.walked += 1;
        self.next = node.parent;
        // A cycle consisting only of excluded shell records would never
        // consume either budget. Check it in constant space by comparing
        // to a fixed ancestor over progressively longer stretches.
        if self.next.is_some() && self.next == self.cycle_anchor {
            return Err(StoreError::Corrupt("cycle in context ancestry".into()));
        }
        if self.walked.is_power_of_two() {
            self.cycle_anchor = self.next;
        }
        if node.branch_id != branch.id
            || matches!(
                node.payload,
                NodePayload::ContextEdit { .. } | NodePayload::Compaction { .. }
            )
        {
            self.request.after = None;
        }
        let at_boundary = self.first_kept == Some(node.id);
        if !node.payload.is_excluded_user_shell() {
            let cursor = &mut self.pages.cursor;
            // Re-encoding counts the canonical size of older records too.
            // Never charge a cached prefix twice.
            match record_size_within(&node, self.request.max_text_bytes - cursor.bytes) {
                Ok(bytes) => cursor.bytes += bytes,
                Err(StoreError::Invalid(_)) => {
                    self.limit = Some(ContextRead::TextLimit);
                    self.next = None;
                    return Ok(());
                }
                Err(error) => return Err(error),
            }
            // Before the checkpoint count the tail. Behind it, count only
            // retained non-system nodes. The limit was checked before each
            // record, including the checkpoint and retained system nodes.
            if self.selected >= self.request.max_messages {
                self.limit = Some(ContextRead::MessageLimit);
                self.next = None;
                return Ok(());
            }
            cursor.messages = self.selected + 1;
            match (&node.payload, self.first_kept) {
                (NodePayload::Compaction { first_kept, .. }, None) => {
                    self.first_kept = *first_kept;
                    if first_kept.is_none() {
                        self.next = None;
                    }
                }
                (
                    NodePayload::Compaction { .. }
                    | NodePayload::SystemPatch(_)
                    | NodePayload::Message(Message {
                        role: Role::System, ..
                    }),
                    Some(_),
                ) => {}
                _ => self.selected += 1,
            }
            self.pages.nodes.push(node);
        }
        if at_boundary {
            self.next = None;
        } else if self.next.is_none() && self.first_kept.is_some() {
            return Err(StoreError::Corrupt(
                "missing context retention boundary".into(),
            ));
        }
        self.try_reuse();
        Ok(())
    }

    pub fn finish(self) -> Result<ContextRead> {
        if self.next.is_some() {
            return Err(StoreError::Corrupt("incomplete context ancestry".into()));
        }
        Ok(self.limit.unwrap_or(ContextRead::Complete(self.pages)))
    }
}

impl Store {
    /// Read one stable branch and its active context in a single SQLite
    /// snapshot. Parent IDs come from that same snapshot, so there is no
    /// untrusted page cursor and no ancestry query at each page boundary.
    pub fn read_context_pages(&self, request: ContextRequest) -> Result<ContextRead> {
        let tx = self.connection.unchecked_transaction()?;
        let branch = branch(&tx, request.branch_id)?;
        let session = branch.session_id.to_string();
        let mut reader = ContextReader::new(request, branch)?;
        {
            let mut statement = tx
                .prepare("SELECT parent_id, record FROM nodes WHERE id = ?1 AND session_id = ?2")?;
            while let Some(id) = reader.next_id() {
                let (parent, record): (Option<String>, String) = statement
                    .query_row(params![id.to_string(), session], |row| {
                        Ok((row.get(0)?, row.get(1)?))
                    })?;
                check_record(&record)?;
                let node: ConversationNode = serde_json::from_str(&record)?;
                if parent != node.parent.map(|id| id.to_string()) {
                    return Err(StoreError::Corrupt(
                        "context parent does not match record".into(),
                    ));
                }
                reader.push(node)?;
            }
        }
        let pages = reader.finish()?;
        tx.commit()?;
        Ok(pages)
    }
}
