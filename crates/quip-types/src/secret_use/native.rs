//! Public metadata for a single foreground turn on a bound attachment.
//! Private bytes travel separately, in the order of the staged entries.
use super::{MAX_REFERENCES, MAX_STDIN_BYTES, Reference};
use crate::{
    BranchId, Command, CommandId, CommandRequest, ContentBlock, MAX_STORED_TEXT_BYTES, Message,
    NodeId, Revision, Role, RunId, SessionId,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeBatch {
    pub attachment: CommandId,
    pub batch: CommandId,
    pub command: CommandId,
    pub run: RunId,
    pub root: SessionId,
    pub branch: BranchId,
    pub revision: Revision,
    pub prompt: NodeId,
    /// A later foreground turn can reuse the attachment with no new values.
    pub entries: Vec<NativeEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeEntry {
    pub reference: Reference,
    /// Byte offset of the public label in the submitted UTF-8 message.
    pub offset: u32,
    /// Byte count of the separate private body for this entry.
    pub length: u32,
}

impl NativeBatch {
    pub fn valid(&self) -> bool {
        if self.attachment.0.is_nil()
            || self.batch.0.is_nil()
            || self.command.0.is_nil()
            || self.run.0.is_nil()
            || self.root.0.is_nil()
            || self.branch.0.is_nil()
            || self.prompt.0.is_nil()
            || self.entries.len() > MAX_REFERENCES
        {
            return false;
        }
        let mut end = 0;
        for (index, entry) in self.entries.iter().enumerate() {
            let offset = entry.offset as usize;
            let label = entry.reference.label();
            if !(1..=MAX_STDIN_BYTES).contains(&(entry.length as usize))
                || offset < end
                || Reference::try_from(label.to_owned()).is_err()
                || self.entries[..index]
                    .iter()
                    .any(|prior| prior.reference == entry.reference)
            {
                return false;
            }
            let Some(next) = offset.checked_add(label.len()) else {
                return false;
            };
            if next > MAX_STORED_TEXT_BYTES {
                return false;
            }
            end = next;
        }
        true
    }

    /// Recheck the final projection after any input filtering. Public
    /// labels outside this batch confer no additional rights.
    pub fn accepts(&self, request: &CommandRequest) -> bool {
        let Command::BeginTurn {
            id,
            session_id,
            branch_id,
            expected_revision,
            user_node_id,
            message:
                Message {
                    role: Role::User,
                    content,
                    tool_call_id: None,
                    model: None,
                    usage: None,
                },
            supersede: None,
            from_queue: None,
        } = &request.command
        else {
            return false;
        };
        let [ContentBlock::Text { text, item: None }] = content.as_slice() else {
            return false;
        };
        self.valid()
            && request.step_ms.is_none()
            && request.id == self.command
            && *id == self.run
            && *session_id == self.root
            && *branch_id == self.branch
            && *expected_revision == self.revision
            && *user_node_id == self.prompt
            && text.len() <= MAX_STORED_TEXT_BYTES
            && !text.trim().is_empty()
            && !text.contains('\0')
            && self.entries.iter().all(|entry| {
                let mut matches = text.match_indices(entry.reference.label());
                matches
                    .next()
                    .is_some_and(|(start, _)| start == entry.offset as usize)
                    && matches.next().is_none()
            })
    }

    /// Keep the attachment and one-shot batch identifier out of the journal.
    pub fn request(&self, text: String) -> Option<CommandRequest> {
        let request = CommandRequest {
            id: self.command,
            step_ms: None,
            command: Command::BeginTurn {
                id: self.run,
                session_id: self.root,
                branch_id: self.branch,
                expected_revision: self.revision,
                user_node_id: self.prompt,
                message: Message::text(Role::User, text),
                supersede: None,
                from_queue: None,
            },
        };
        self.accepts(&request).then_some(request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BlobRef, GoalId, QueuedDraftId, RunLease,
        secret_use::{Exchange, Reply},
    };
    use serde_json::json;
    use std::num::NonZeroU64;

    fn batch() -> NativeBatch {
        NativeBatch {
            attachment: CommandId::new(),
            batch: CommandId::new(),
            command: CommandId::new(),
            run: RunId::new(),
            root: SessionId::new(),
            branch: BranchId::new(),
            revision: 0,
            prompt: NodeId::new(),
            entries: vec![],
        }
    }

    fn entry(offset: usize) -> NativeEntry {
        NativeEntry {
            reference: Reference::new(CommandId::new(), NonZeroU64::MIN),
            offset: offset.try_into().unwrap(),
            length: 1,
        }
    }

    #[test]
    fn native_batch_counts_public_bytes_and_requires_unique_exact_positions() {
        let mut batch = batch();
        let old = entry(0).reference;
        let mut text = format!("☂ {}\n{}", old.label(), old.label());
        assert!(batch.request(text.clone()).is_some());
        let mut first = entry(text.len());
        first.length = 16 * 1024;
        text.push_str(first.reference.label());
        let second = entry(text.len());
        text.push_str(second.reference.label());
        batch.entries = vec![first, second];
        assert!(batch.request(text.clone()).is_some());
        let label = batch.entries[0].reference.label();
        assert!(batch.request(format!("{text}{label}")).is_none());
        assert!(batch.request(text.replace(label, old.label())).is_none());
        assert!(batch.request(format!(" {text}")).is_none());
        assert!(batch.request(text.replace('☂', "x")).is_none());
        let mut wrong = batch.clone();
        wrong.entries[0].offset = 1;
        assert!(wrong.request(text).is_none());
        let mut single = batch;
        single.entries = vec![entry(0)];
        assert!(
            single
                .request(single.entries[0].reference.label().to_owned())
                .is_some()
        );
    }

    #[test]
    fn native_batch_checks_metadata_before_any_body_is_received() {
        let mut batch = batch();
        for field in [
            "attachment",
            "batch",
            "command",
            "run",
            "root",
            "branch",
            "prompt",
        ] {
            let mut bad = json!(batch);
            bad[field] = json!(uuid::Uuid::nil());
            assert!(!serde_json::from_value::<NativeBatch>(bad).unwrap().valid());
        }
        batch.entries = (0..MAX_REFERENCES).map(|i| entry(i * 100)).collect();
        assert!(batch.valid());
        batch.entries.push(entry(MAX_REFERENCES * 100));
        assert!(!batch.valid());
        batch.entries.truncate(2);
        for length in [0, 16 * 1024 + 1, u32::MAX] {
            batch.entries[1].length = length;
            assert!(!batch.valid());
        }
        batch.entries[1].length = 1;
        for offset in [0, 1, MAX_STORED_TEXT_BYTES as u32 - 1, u32::MAX] {
            batch.entries[1].offset = offset;
            assert!(!batch.valid());
        }
        batch.entries[1].offset = 100;
        batch.entries.swap(0, 1);
        assert!(!batch.valid());
        batch.entries.swap(0, 1);
        batch.entries[1].reference = batch.entries[0].reference.clone();
        assert!(!batch.valid());
        batch.entries[1].reference = Reference::new(CommandId(uuid::Uuid::nil()), NonZeroU64::MIN);
        assert!(!batch.valid());
    }

    #[test]
    fn native_batch_accepts_only_the_bound_plain_text_turn() {
        let batch = batch();
        for invalid in ["", "  ", "ok\0more"] {
            assert!(batch.request(invalid.into()).is_none());
        }
        assert!(
            batch
                .request("a".repeat(MAX_STORED_TEXT_BYTES + 1))
                .is_none()
        );
        let request = batch.request("continue".into()).unwrap();
        for field in ["command", "run", "root", "branch", "prompt", "revision"] {
            let mut wrong = json!(batch);
            wrong[field] = if field == "revision" {
                json!(1)
            } else {
                json!(CommandId::new())
            };
            assert!(
                !serde_json::from_value::<NativeBatch>(wrong)
                    .unwrap()
                    .accepts(&request)
            );
        }
        let mut timed = request.clone();
        timed.step_ms = Some(0);
        assert!(!batch.accepts(&timed));
        let mut stopped = request.clone();
        let Command::BeginTurn { supersede, .. } = &mut stopped.command else {
            unreachable!()
        };
        *supersede = Some(RunLease {
            run_id: RunId::new(),
            epoch: 1,
        });
        assert!(!batch.accepts(&stopped));
        let mut queued = request.clone();
        let Command::BeginTurn { from_queue, .. } = &mut queued.command else {
            unreachable!()
        };
        *from_queue = Some(QueuedDraftId {
            goal_id: GoalId::new(),
            input_id: NodeId::new(),
        });
        assert!(!batch.accepts(&queued));

        let reject = |change: fn(&mut Message)| {
            let mut altered = request.clone();
            let Command::BeginTurn { message, .. } = &mut altered.command else {
                unreachable!()
            };
            change(message);
            assert!(!batch.accepts(&altered));
        };
        reject(|m| m.role = Role::Assistant);
        reject(|m| m.tool_call_id = Some("tool".into()));
        reject(|m| m.model = Some("fixture".into()));
        reject(|m| m.usage = Some(Default::default()));
        reject(|m| m.content.push(ContentBlock::text("extra")));
        reject(|m| {
            m.content = vec![ContentBlock::Text {
                text: "continue".into(),
                item: Some(Default::default()),
            }]
        });
        reject(|m| {
            m.content.push(ContentBlock::Image {
                source: BlobRef {
                    sha256: "0".repeat(64),
                    byte_length: 1,
                    media_type: "image/png".into(),
                },
            })
        });
    }

    #[test]
    fn native_batch_wire_contains_public_metadata_and_rejects_extra_fields() {
        let mut batch = Box::new(batch());
        batch.entries.push(entry(0));
        let stage = Exchange::StageNative {
            batch: batch.clone(),
        };
        let receive = Reply::ReceiveNative {
            batch: batch.clone(),
        };
        let submit = Exchange::SubmitNative {
            attachment: batch.attachment,
            batch: batch.batch,
            text: batch.entries[0].reference.label().into(),
        };
        assert_eq!(
            serde_json::from_value::<Exchange>(json!(stage)).unwrap(),
            stage
        );
        assert_eq!(
            serde_json::from_value::<Reply>(json!(receive)).unwrap(),
            receive
        );
        assert_eq!(
            serde_json::from_value::<Exchange>(json!(submit)).unwrap(),
            submit
        );
        let mut extra = json!(stage);
        extra["batch"]["entries"][0]["value"] = json!("extra");
        assert!(serde_json::from_value::<Exchange>(extra).is_err());
        let mut extra = json!(receive);
        extra["batch"]["grant"] = json!(true);
        assert!(serde_json::from_value::<Reply>(extra).is_err());
        let mut extra = json!(submit);
        extra["request"] = json!({});
        assert!(serde_json::from_value::<Exchange>(extra).is_err());
    }
}
