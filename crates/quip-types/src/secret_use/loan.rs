//! Public description of one use of another assignment's references.
//! The live terminal and daemon decide whether the exact use is authorized.
use super::{Actor, MAX_REFERENCES, Reference, Run, Selection, template_references, valid_command};
use crate::{CommandId, ToolInvocationId};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeUse {
    pub attachment: CommandId,
    pub snapshot: CommandId,
    pub selection: Selection,
    /// The recipient's started secret_run call.
    pub invocation: ToolInvocationId,
    pub operation: Run,
    /// Only labels supplied by the other assignment. The template can also
    /// contain the recipient's own labels, and can repeat either kind.
    pub borrowed: Vec<Reference>,
}

impl NativeUse {
    pub fn parent(&self) -> Actor {
        let Selection { owner, recipient } = self.selection;
        if owner.session == owner.root {
            owner
        } else {
            recipient
        }
    }

    pub fn child(&self) -> Actor {
        let Selection { owner, recipient } = self.selection;
        if owner.session == owner.root {
            recipient
        } else {
            owner
        }
    }

    pub fn valid(&self) -> bool {
        let parent = self.parent();
        let child = self.child();
        if self.attachment.0.is_nil()
            || self.snapshot.0.is_nil()
            || self.invocation.0.is_nil()
            || !self.selection.valid(parent.session)
            || child.parent != Some(parent.session)
            || parent.branch == child.branch
            || [parent, child].iter().any(|actor| {
                actor.session.0.is_nil()
                    || actor.branch.0.is_nil()
                    || actor.lease.run_id.0.is_nil()
                    || actor.lease.epoch != 1
            })
            || !(1..=MAX_REFERENCES).contains(&self.borrowed.len())
            || !valid_command(&self.operation.command)
        {
            return false;
        }
        let Some(markers) = template_references(&self.operation.stdin) else {
            return false;
        };
        // Each marker passed the same canonical parser as a secret_run.
        self.borrowed.iter().enumerate().all(|(index, label)| {
            !self.borrowed[..index].contains(label) && markers.iter().any(|(_, key)| key == label)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        BranchId, RunId, RunLease, SessionId,
        secret_use::{Call, Exchange, MAX_COMMAND_BYTES, MAX_STDIN_BYTES, RUN, Reply},
    };
    use serde_json::json;
    use std::num::NonZeroU64;
    use uuid::Uuid;

    fn reference() -> Reference {
        Reference::new(CommandId::new(), NonZeroU64::MIN)
    }

    fn fixture() -> NativeUse {
        let root = SessionId::new();
        let owner = Actor {
            root,
            session: root,
            parent: None,
            assignment: 0,
            branch: BranchId::new(),
            lease: RunLease {
                run_id: RunId::new(),
                epoch: 1,
            },
        };
        let recipient = Actor {
            root,
            session: SessionId::new(),
            parent: Some(root),
            assignment: 12,
            branch: BranchId::new(),
            lease: RunLease {
                run_id: RunId::new(),
                epoch: 1,
            },
        };
        let borrowed = reference();
        NativeUse {
            attachment: CommandId::new(),
            snapshot: CommandId::new(),
            invocation: ToolInvocationId::new(),
            selection: Selection { owner, recipient },
            operation: Run {
                command: "consume".into(),
                stdin: format!("{0}\n{1}\n{0}", borrowed.label(), reference().label()),
            },
            borrowed: vec![borrowed],
        }
    }

    #[test]
    fn secret_use_keeps_both_directions_and_the_exact_template_on_the_wire() {
        let mut review = fixture();
        let Selection {
            owner: parent,
            recipient: child,
        } = review.selection;
        for _ in 0..2 {
            assert!(review.valid());
            assert_eq!(review.parent(), parent);
            assert_eq!(review.child(), child);
            let reply = Reply::UsePending {
                review: Some(Box::new(review.clone())),
                remaining_ms: 1,
            };
            assert_eq!(
                serde_json::from_value::<Reply>(json!(reply)).unwrap(),
                reply
            );
            for message in [
                Exchange::ApproveUse {
                    review: Box::new(review.clone()),
                },
                Exchange::DeclineUse {
                    review: Box::new(review.clone()),
                },
            ] {
                let wire = json!(message);
                assert_eq!(
                    serde_json::from_value::<Exchange>(wire.clone()).unwrap(),
                    message
                );
                for path in ["/review", "/review/selection", "/review/operation"] {
                    let mut extra = wire.clone();
                    extra.pointer_mut(path).unwrap()["value"] = json!("synthetic");
                    assert!(serde_json::from_value::<Exchange>(extra).is_err());
                }
            }
            std::mem::swap(&mut review.selection.owner, &mut review.selection.recipient);
        }
    }

    #[test]
    fn secret_use_requires_distinct_live_root_and_direct_child_identities() {
        let review = fixture();
        for (field, value) in [
            ("/attachment", json!(Uuid::nil())),
            ("/snapshot", json!(Uuid::nil())),
            ("/invocation", json!(Uuid::nil())),
            ("/selection/owner/session", json!(Uuid::nil())),
            ("/selection/owner/assignment", json!(1)),
            ("/selection/owner/branch", json!(Uuid::nil())),
            ("/selection/owner/lease/run_id", json!(Uuid::nil())),
            ("/selection/owner/lease/epoch", json!(2)),
            ("/selection/recipient", json!(review.parent())),
            ("/selection/recipient/session", json!(Uuid::nil())),
            ("/selection/recipient/root", json!(SessionId::new())),
            ("/selection/recipient/parent", json!(SessionId::new())),
            ("/selection/recipient/assignment", json!(0)),
            ("/selection/recipient/branch", json!(Uuid::nil())),
            ("/selection/recipient/branch", json!(review.parent().branch)),
            ("/selection/recipient/lease/run_id", json!(Uuid::nil())),
            ("/selection/recipient/lease", json!(review.parent().lease)),
            ("/selection/recipient/lease/epoch", json!(2)),
        ] {
            let mut wire = json!(review);
            *wire.pointer_mut(field).unwrap() = value;
            let invalid: NativeUse = serde_json::from_value(wire).unwrap();
            assert!(!invalid.valid(), "{field}");
        }
        // A pair may be immediate relatives without either party being the root.
        let mut nested = review;
        let root = SessionId::new();
        nested.selection.owner.parent = Some(root);
        nested.selection.owner.assignment = 7;
        nested.selection.owner.root = root;
        nested.selection.recipient.root = root;
        assert!(nested.selection.valid(root));
        assert!(!nested.valid());
    }

    #[test]
    fn secret_use_borrows_only_unique_canonical_markers_in_a_valid_run() {
        let mut review = fixture();
        let first = review.borrowed[0].clone();
        for borrowed in [
            vec![],
            vec![first.clone(), first.clone()],
            vec![reference()],
        ] {
            review.borrowed = borrowed;
            assert!(!review.valid());
        }
        review.borrowed = vec![first.clone()];
        let valid = review.operation.clone();
        for (command, stdin) in [
            (first.label().to_owned(), valid.stdin.clone()),
            ("x".repeat(MAX_COMMAND_BYTES + 1), valid.stdin.clone()),
            (
                valid.command.clone(),
                "x".repeat(MAX_STDIN_BYTES) + first.label(),
            ),
            (
                valid.command.clone(),
                valid.stdin.clone() + "{{SECRET_ID=invalid}}",
            ),
            (
                valid.command.clone(),
                first.label().replace("-1}}", "-01}}"),
            ),
        ] {
            review.operation = Run { command, stdin };
            assert!(Call::parse(RUN, &json!(review.operation)).is_none());
            assert!(!review.valid());
        }
        review.operation = valid;
        review.borrowed = (0..MAX_REFERENCES).map(|_| reference()).collect();
        review.operation.stdin = review.borrowed.iter().map(Reference::label).collect();
        assert!(review.valid());
        let extra = reference();
        review.operation.stdin.push_str(extra.label());
        review.borrowed.push(extra);
        assert!(!review.valid());
    }
}
