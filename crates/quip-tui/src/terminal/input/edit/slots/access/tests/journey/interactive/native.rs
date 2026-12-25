//! No test sender. The focused fullscreen editor must own every key,
//! including a fresh approval key on each exclusive confirmation screen.
use super::{
    editor_text, find,
    review::{banner, editor_rows},
};
use quip_types::{BranchId, RunId, SessionId, ToolInvocationId, secret_use::Reference};
use std::{
    fs::File,
    io::Write,
    time::{Duration, Instant},
};

mod loan;

const PASTE: &str =
    "\x1b[200~Use ✦ secret`synthetic-value` and secret```fenced-row-a\nfenced-row-b\n```.\x1b[201~";
const CREATE: &str = "Generate a test value.";
const AGAIN: &str = "Use the generated value.";
const ASK: &str = "Ask for a test value.";
const REQUESTED: &str = "Use the requested value.";
const REUSE: &str = "Use both again.";
const TITLE: &str = "Allow command access for this turn?";
const REQUEST: &str = "New secret requested";
const MASK: &str = "Secret  /secret ******";
const ALLOW: &str = "Allow this secret for the current turn?";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Case {
    Typed,
    Generated,
    Ask,
    LoanDown,
    LoanUp,
    SendDown,
    SendUp,
}

pub(super) fn masked(bytes: &[u8]) {
    for body in [
        b"fenced-row-".as_slice(),
        b"ZmVuY2VkLXJvdy1hCmZlbmNlZC1yb3ctYgo=",
        // Also catch a PTY echo of the first two private CSI-u key
        // reports, including the caret notation used by ECHOCTL.
        b"\x1b[115;1:1u\x1b[121;1:1u",
        b"^[[115;1:1u^[[121;1:1u",
    ] {
        assert!(find(bytes, body).is_none(), "unsafe native terminal output");
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    OptIn,
    Draft,
    Submit,
    Approve,
    Request,
    Field,
    Allow,
    Review,
    Confirm,
    DeclineAgain,
    LoanReply,
    Reply,
    Reuse,
    ReuseApprove,
    ReuseReply,
    Exit,
}

pub(super) struct Driver {
    root: SessionId,
    branch: BranchId,
    case: Case,
    step: Step,
    labels: Option<[Reference; 2]>,
    request: Option<(RunId, ToolInvocationId)>,
    loan: Option<loan::Disclosure>,
    advanced: Instant,
    cues: String,
    after_approval: usize,
    restored: bool,
}

impl Driver {
    pub(super) fn new(root: SessionId, branch: BranchId, case: Case) -> Self {
        Self {
            root,
            branch,
            case,
            step: Step::OptIn,
            labels: None,
            request: None,
            loan: None,
            advanced: Instant::now(),
            cues: "no focused frame".into(),
            after_approval: 0,
            restored: false,
        }
    }

    pub(super) fn stalled(&self) -> ! {
        panic!(
            "native-editor stalled case={:?} step={:?} frames_after_approval={} keyboard_restored={} {}",
            self.case, self.step, self.after_approval, self.restored, self.cues
        )
    }

    pub(super) fn finished(&self) {
        if self.step != Step::Exit {
            self.stalled();
        }
    }

    pub(super) fn observe(&mut self, rows: &[String], master: &mut File, block: &[u8]) {
        assert_eq!(rows.len(), 20);
        let visible = |cue: &str| rows.iter().any(|row| row.contains(cue));
        assert!(
            !visible("Secret input discarded"),
            "discard during {:?}",
            self.step
        );
        let editor = editor_rows(rows).map(|range| {
            rows[range]
                .iter()
                .map(|row| editor_text(row))
                .collect::<String>()
        });
        let draft = editor.as_deref();
        let empty = draft == Some("");
        let notice = banner(rows, 3).unwrap_or_default();
        let opt_in = notice
            .contains("F10 enable secret review. Approve each turn. Disconnect forgets secrets.");
        let ready = notice.contains("Enter to review command access.");
        let title = rows[0] == TITLE;
        let (prompt, followup) = match self.case {
            Case::Typed => (PASTE, REUSE),
            Case::Generated => (CREATE, AGAIN),
            Case::Ask => (ASK, REQUESTED),
            Case::LoanDown | Case::LoanUp | Case::SendDown | Case::SendUp => (loan::PROMPT, ""),
        };
        let plain = self.case != Case::Typed;
        let answer = visible(if plain {
            "Value generated."
        } else {
            "Command checked."
        });
        let verified = visible(loan::FINISHED);
        let second_answer = visible("Reuse confirmed.");
        let working = visible("Working");
        let waiting = visible("Waiting") || visible("waiting");
        if matches!(
            self.step,
            Step::Request
                | Step::Reply
                | Step::ReuseReply
                | Step::Review
                | Step::DeclineAgain
                | Step::LoanReply
        ) {
            self.after_approval += 1;
            self.restored |= find(block, b"\x1b[<1u").is_some();
        }
        // No captured text or identifiers in timeout diagnostics. Distinguish
        // missing redraws from a restored editor that never got the reply.
        self.cues = format!(
            "opt_in={opt_in} ready={ready} empty={empty} draft_labels={} approval={title} \
             user={} working={working} waiting={waiting} answer={answer} reuse={} second_answer={second_answer} \
             unavailable={} rejected={} unknown={} loan_finished={verified}",
            draft.unwrap_or_default().matches("{{SECRET_ID=").count(),
            visible(if plain { prompt } else { "Use ✦" }),
            draft == Some(followup),
            visible("unavailable"),
            visible("Review requires")
                || visible("Secret turn cancelled")
                || visible("Secret request closed")
                || visible("Secret request declined"),
            visible("outcome unknown"),
        );
        if self.advanced.elapsed() >= Duration::from_secs(8) {
            self.stalled();
        }
        // A completed transcript may arrive before the worker clears the
        // running state. Only an idle editor is allowed to start another turn.
        let idle = empty && self.restored && !working && !waiting;
        let (next, input): (_, &[u8]) = match self.step {
            Step::OptIn if opt_in && empty => (Step::Draft, b"\x1b[21;1:1~"),
            Step::Draft if ready && empty => (Step::Submit, prompt.as_bytes()),
            Step::Submit if ready && plain && draft == Some(prompt) => (Step::Approve, b"\r"),
            Step::Submit if ready && !plain => {
                let Some(text) = draft.filter(|s| s.ends_with("}}.")) else {
                    return;
                };
                let refs = Reference::occurrences(text).unwrap();
                let [(_, inline), (_, fence)] = refs.as_slice() else {
                    panic!("expected two projected labels")
                };
                assert!(
                    inline != fence
                        && text == format!("Use ✦ {} and {}.", inline.label(), fence.label())
                );
                self.labels = Some([inline.clone(), fence.clone()]);
                (Step::Approve, b"\r")
            }
            Step::Approve | Step::ReuseApprove if title => {
                assert!(
                    find(block, b"\x1b[>9u").is_some(),
                    "missing approval keyboard mode"
                );
                assert!(
                    find(block, b"\x1b[2J").is_some(),
                    "missing screen clear before approval"
                );
                let reuse = self.step == Step::ReuseApprove;
                self.confirmation(rows, reuse);
                self.restored = false;
                self.after_approval = 0;
                let next = if reuse {
                    Step::ReuseReply
                } else if matches!(
                    self.case,
                    Case::LoanDown | Case::LoanUp | Case::SendDown | Case::SendUp
                ) {
                    Step::Review
                } else if self.case == Case::Ask {
                    Step::Request
                } else {
                    Step::Reply
                };
                (next, b"\x1b[97;1:1u")
            }
            Step::Review | Step::DeclineAgain if rows[0] == loan::TITLE => {
                assert!(self.restored, "previous keyboard mode still active");
                assert!(
                    find(block, b"\x1b[>9u").is_some(),
                    "missing private keyboard mode"
                );
                let review = self.loan_screen(rows, block, false);
                self.restored = false;
                self.after_approval = 0;
                if self.step == Step::Review {
                    assert!(self.loan.replace(review).is_none());
                    (Step::Confirm, b"\x1b[101;1:1u")
                } else {
                    self.loan.as_ref().unwrap().compare(&review, true);
                    (Step::LoanReply, b"\x1b[100;1:1u")
                }
            }
            Step::Confirm if rows[0] == loan::CONFIRM => {
                let review = self.loan_screen(rows, block, true);
                self.loan.as_ref().unwrap().compare(&review, false);
                let next = if matches!(self.case, Case::SendDown | Case::SendUp) {
                    Step::LoanReply
                } else {
                    Step::DeclineAgain
                };
                (next, b"\x1b[97;1:1u")
            }
            Step::LoanReply if verified && idle => (Step::Exit, b"\x04"),
            Step::Request if rows[0] == REQUEST => {
                assert!(self.restored, "first command approval still active");
                assert!(
                    find(block, b"\x1b[>9u").is_some(),
                    "missing private keyboard mode"
                );
                self.ask(
                    rows,
                    block,
                    "Press e to open a private field. Press d to decline.",
                );
                self.restored = false;
                (Step::Field, b"\x1b[101;1:1u")
            }
            Step::Field if rows[0] == MASK => {
                self.ask(
                    rows,
                    block,
                    "Type or paste one value. Enter seals it. Esc cancels.",
                );
                // This field has a fixed mask, with no per-key progress display.
                for key in b"synthetic-value" {
                    write!(master, "\x1b[{key};1:1u").unwrap();
                }
                (Step::Allow, b"\x1b[13;1:1u")
            }
            Step::Allow if rows[0] == ALLOW => {
                self.ask(rows, block, "Press a to allow. Press d to decline.");
                self.after_approval = 0;
                (Step::Reply, b"\x1b[97;1:1u")
            }
            Step::Reply if answer && idle && ready => (Step::Reuse, followup.as_bytes()),
            Step::Reuse if ready && draft == Some(followup) => (Step::ReuseApprove, b"\r"),
            Step::ReuseReply if second_answer && idle => (Step::Exit, b"\x04"),
            _ => return,
        };
        master.write_all(input).unwrap();
        self.step = next;
        self.advanced = Instant::now();
    }

    fn ask(&mut self, rows: &[String], block: &[u8], instruction: &str) {
        assert!(
            find(block, b"\x1b[2J").is_some(),
            "missing private screen clear"
        );
        let run = rows[3]
            .strip_prefix("Run ")
            .and_then(|s| s.parse::<RunId>().ok())
            .expect("missing request run");
        let invocation = rows[5]
            .strip_prefix("Invocation ")
            .and_then(|s| s.parse::<ToolInvocationId>().ok())
            .expect("missing request invocation");
        assert!(!run.0.is_nil() && !invocation.0.is_nil());
        let identity = (run, invocation);
        assert!(
            *self.request.get_or_insert(identity) == identity,
            "request changed"
        );
        assert!(rows[1] == format!("Root chat {}", self.root));
        assert!(rows[2] == format!("Branch {}", self.branch));
        assert!(rows[4] == "Epoch 1");
        assert!(rows[6] == "The model receives an ID. Commands can read the secret.");
        assert!(rows[7] == "Programs may save it or send it elsewhere.");
        assert!(rows[8] == "Later approved turns can use it until you disconnect.");
        let seconds = rows[9]
            .strip_prefix("Request expires within ")
            .and_then(|s| s.strip_suffix(" s."))
            .and_then(|s| s.parse::<u64>().ok())
            .expect("missing request deadline");
        assert!((1..=120).contains(&seconds));
        assert!(rows[10] == instruction);
        assert!(
            rows[11..].iter().all(String::is_empty),
            "overlay on private field"
        );
    }

    fn confirmation(&self, rows: &[String], reuse: bool) {
        let revision = rows[3]
            .strip_prefix("Revision ")
            .and_then(|s| s.parse::<u64>().ok())
            .expect("missing branch revision");
        assert_eq!(revision > 0, reuse);
        let mut expected = vec![
            TITLE.to_owned(),
            format!("Chat {}", self.root),
            format!("Branch {}", self.branch),
            format!("Revision {revision}"),
            "Arbitrary commands can receive secrets on standard input.".to_owned(),
            "Programs may save them, send them elsewhere or change external systems.".to_owned(),
            "This includes any values still available on this connection.".to_owned(),
        ];
        if self.case != Case::Typed {
            // Neither turn contains a typed or filter-only ID.
            assert!(self.labels.is_none());
            expected.push("Commands can create and use new secrets during this turn.".to_owned());
        } else {
            let [inline, fence] = self.labels.as_ref().unwrap();
            expected.push(
                if reuse {
                    "Previously submitted IDs"
                } else {
                    "New IDs"
                }
                .to_owned(),
            );
            expected.push(inline.label().to_owned());
            expected.push(fence.label().to_owned());
        }
        assert!(rows.starts_with(&expected), "incomplete command disclosure");
        let end = expected.len();
        let seconds = rows[end]
            .strip_prefix("Offer expires within ")
            .and_then(|s| s.strip_suffix(" s."))
            .and_then(|s| s.parse::<u64>().ok())
            .expect("missing offer deadline");
        assert!((1..=120).contains(&seconds));
        assert!(rows[end + 1] == "Press a to allow this turn. Esc cancels.");
        assert!(
            rows[end + 2..].iter().all(String::is_empty),
            "overlay on command disclosure"
        );
    }
}
