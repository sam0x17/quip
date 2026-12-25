//! Read the actual PTY independently of the approval renderer. Only the
//! invocation may change between two uses of the same borrowed label.
use super::*;

pub(super) const TITLE: &str = "Review one private command";
pub(super) const CONFIRM: &str = "Allow this private command once?";
pub(super) const PROMPT: &str = "Share the generated value.";
pub(super) const FINISHED: &str = "Private review complete.";
const COMMAND: &str = r#"IFS= read -r x && [ "$x" = syn'the'tic-'value' ] && printf %s "$x""#;

pub(super) struct Disclosure {
    child: SessionId,
    branch: BranchId,
    assignment: u64,
    parent_run: RunId,
    child_run: RunId,
    invocation: ToolInvocationId,
    reference: Reference,
}

impl Disclosure {
    pub(super) fn compare(&self, other: &Self, new_call: bool) {
        assert!(
            self.child == other.child
                && self.branch == other.branch
                && self.assignment == other.assignment
                && self.parent_run == other.parent_run
                && self.child_run == other.child_run
                && self.reference == other.reference,
            "private command changed"
        );
        assert_eq!(self.invocation != other.invocation, new_call);
    }
}

fn identity<T: std::str::FromStr + std::fmt::Display>(row: &str, prefix: &str, suffix: &str) -> T {
    let value = row
        .strip_prefix(prefix)
        .and_then(|s| s.strip_suffix(suffix))
        .and_then(|s| s.parse::<T>().ok())
        .expect("missing identity on command approval");
    assert!(row == format!("{prefix}{value}{suffix}"));
    value
}

impl Driver {
    pub(super) fn loan_screen(
        &self,
        rows: &[String],
        block: &[u8],
        confirming: bool,
    ) -> Disclosure {
        assert!(
            find(block, b"\x1b[2J").is_some(),
            "missing private screen clear"
        );
        let direction = match self.case {
            Case::LoanDown | Case::SendDown => "Parent to child. The child runs the command.",
            Case::LoanUp | Case::SendUp => "Child to parent. The parent runs the command.",
            _ => panic!("unexpected private command"),
        };
        assert!(rows[1] == direction);
        assert!(rows[2] == format!("Parent chat {}", self.root));
        assert!(rows[3] == format!("Parent branch {}", self.branch));
        let parent_run: RunId = identity(&rows[4], "Parent run ", "  epoch 1");
        let child: SessionId = identity(&rows[5], "Child chat ", "");
        let branch: BranchId = identity(&rows[6], "Child branch ", "");
        let child_run: RunId = identity(&rows[7], "Child run ", "  epoch 1");
        let assignment: u64 = identity(&rows[8], "Child assignment ", "");
        let invocation: ToolInvocationId = identity(&rows[9], "Invocation ", "");
        assert!(!child.0.is_nil() && child != self.root && assignment > 0);
        assert!(!branch.0.is_nil() && branch != self.branch);
        assert!(!child_run.0.is_nil() && !parent_run.0.is_nil() && child_run != parent_run);
        assert!(!invocation.0.is_nil());
        assert!(rows[10] == "Borrowed IDs for this command only");
        let reference = Reference::try_from(rows[11].clone()).expect("invalid borrowed label");
        assert!(rows[12] == "JSON strings. Join + fragments without spaces or newlines.");
        assert!(rows[13] == format!("Command = {}", serde_json::to_string(COMMAND).unwrap()));
        let template = format!("{}\n", reference.label());
        assert!(
            rows[14]
                == format!(
                    "Stdin template = {}",
                    serde_json::to_string(&template).unwrap()
                )
        );
        assert!(rows[15] == "The program can save the secret or send it elsewhere.");
        let seconds: u64 = identity(&rows[16], "Review and execution must finish within ", " s.");
        assert!((1..=120).contains(&seconds));
        let instructions = if confirming {
            "Press a to allow once. Press d to decline. Esc cancels."
        } else {
            "Press e to review. Press d to decline. Esc cancels."
        };
        assert!(rows[17] == instructions);
        assert!(
            rows[18..].iter().all(String::is_empty),
            "overlay on private command"
        );
        Disclosure {
            child,
            branch,
            assignment,
            parent_run,
            child_run,
            invocation,
            reference,
        }
    }
}
