//! One isolated terminal and one in-memory service for a single request.
use super::super::{request_received, respond_ok};
use quip_runtime::RuntimePaths;
use quip_types::{BranchId, SessionId, secret_use::Reference};
use rustix::termios::{tcgetwinsize, tcsetwinsize};
use std::fs::File;
use std::io::{ErrorKind, Write};
use std::os::fd::AsFd;
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::sync::oneshot;

mod family;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Choice {
    Allow,
    Decline,
    Paste,
    Resize,
    Mixed,
    Format,
    Down,
    Up,
    Withdrawn,
}

impl Choice {
    fn family(self) -> bool {
        matches!(self, Self::Down | Self::Up | Self::Withdrawn)
    }
}

pub(super) async fn run(
    paths: RuntimePaths,
    root: SessionId,
    branch: BranchId,
    choice: Choice,
    permission: oneshot::Receiver<()>,
) -> Result<(), crate::TuiError> {
    let (stream, mut peer) = tokio::io::duplex(32 * 1024);
    let client = Box::pin(crate::app::run_review(paths, root, branch, stream));
    let service = async move {
        if matches!(choice, Choice::Down | Choice::Up) {
            // Offering alone must leave the service connection untouched.
            let mut first = [0];
            tokio::select! {
                biased;
                result = permission => result.expect("missing use confirmation"),
                _ = peer.read(&mut first) => panic!("service contacted or closed before use approval"),
            }
        } else if !matches!(choice, Choice::Allow | Choice::Mixed) {
            // Even a TLS handshake would reveal that a use was attempted.
            assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
            return;
        }
        let mut service = request_received(peer).await;
        respond_ok(&mut service).await;
        // A finished client can close without sending its own TLS alert.
        match service.read(&mut [0]).await {
            Ok(0) => {}
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => {}
            _ => panic!("extra service data after the single read"),
        }
    };
    let (result, ()) = tokio::join!(client, service);
    result
}

const REQUEST: &str = "Check the latest workflow run.";
const TITLE: &str = "Quip | Approve one use of a secret";
const RESIZED_WIDTH: u16 = 72;

// The public prefix and both labels can wrap in the 100-column PTY.
// Each paste projects two adjacent references with no trailing text.
const DRAFT: &[u8] =
    b"\x1b[200~tag:secret```synthetic-value\nsynthetic-value```secret`synthetic-value`\x1b[201~";
const PUBLIC: &str = "tag:";

struct Pair {
    first: Reference,
    second: Reference,
}

impl Pair {
    fn from_editor(line: &str) -> Self {
        let labels = line.strip_prefix(PUBLIC).expect("missing public prefix");
        let (first, second) = labels.split_at(labels.find("}}").expect("missing first label") + 2);
        let first = Reference::try_from(first.to_owned()).unwrap();
        let second = Reference::try_from(second.to_owned()).unwrap();
        assert!(first != second, "duplicate labels");
        Self { first, second }
    }

    fn check_selection(&self, banner: &str, editor: &str, second: bool) {
        let (shown, other) = if second {
            (&self.second, &self.first)
        } else {
            (&self.first, &self.second)
        };
        assert!(banner.contains(shown.label()) && !banner.contains(other.label()));
        assert!(banner.contains("F5 next") && banner.contains("F6 review"));
        assert!(editor == format!("{PUBLIC}{}{}", self.first.label(), self.second.label()));
    }
}

// The upper rule starts with two strokes and the progress spinner.
// Rejoin wrapped banner words without including the editor's labels.
pub(super) fn editor_rows(rows: &[String]) -> Option<std::ops::Range<usize>> {
    let bottom = rows.iter().rposition(|row| row.starts_with("────"))?;
    let top = rows[..bottom]
        .iter()
        .rposition(|row| row.starts_with("──"))?;
    (top + 1 < bottom).then_some(top + 1..bottom)
}

pub(super) fn banner(rows: &[String], height: usize) -> Option<String> {
    let top = editor_rows(rows)?.start - 1;
    Some(
        rows[top.saturating_sub(height)..top]
            .iter()
            .map(|line| line.trim())
            .collect::<Vec<_>>()
            .join(" "),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Buffered,
    EraseBuffered,
    OptIn,
    Ready,
    Reserve,
    Reserved,
    Agent,
    Down,
    Up,
    Offer,
    OfferApproval,
    Use,
    UseApproval,
    Complete,
    Typed,
    Request,
    Mask,
    Label,
    Choose,
    First,
    Second,
    Approval,
    Discard,
    Reply,
    Erase,
    Clear,
    Exit,
}

pub(super) struct Driver {
    root: SessionId,
    choice: Choice,
    step: Step,
    label: Option<Reference>,
    pair: Option<Pair>,
    family: family::State,
    challenge: Option<String>,
    sent: usize,
    advanced: Instant,
    cues: String,
}

impl Driver {
    pub(super) fn new(root: SessionId, choice: Choice, approved: oneshot::Sender<()>) -> Self {
        Self {
            root,
            choice,
            step: if choice == Choice::Decline {
                Step::Buffered
            } else {
                Step::OptIn
            },
            label: None,
            pair: None,
            family: family::State::new(approved),
            challenge: None,
            sent: 0,
            advanced: Instant::now(),
            cues: String::new(),
        }
    }

    pub(super) fn finished(&self) {
        assert_eq!(
            self.step,
            Step::Exit,
            "incomplete {:?} journey",
            self.choice
        );
    }

    pub(super) fn stalled(&self) -> ! {
        panic!(
            "stalled {:?} step={:?} sent={} {}",
            self.choice, self.step, self.sent, self.cues
        );
    }

    /// Return the new screen width when the driver resizes the PTY.
    pub(super) async fn observe(
        &mut self,
        rows: &[String],
        master: &mut File,
        control: &std::os::fd::OwnedFd,
    ) -> Option<u16> {
        assert_eq!(rows.len(), 20);
        let visible = |cue: &str| rows.iter().any(|r| r.contains(cue));
        let discarded = visible("Secret input discarded");
        if discarded {
            assert!(matches!(
                self.choice,
                Choice::Paste | Choice::Resize | Choice::Format
            ));
            assert!(matches!(self.step, Step::Discard | Step::Reply));
        }
        if self.choice == Choice::Decline {
            assert!(!visible("/secret ******") && !visible("{{SECRET_ID=") && !visible(TITLE));
        }
        if self.choice == Choice::Format {
            assert!(!visible(TITLE) && !visible(" and Enter to allow."));
        }
        if self.step == Step::Choose {
            assert!(
                !visible("F6 review"),
                "review offered before choosing a value"
            );
        }
        // Rejoin the projected labels between the two rules. A transcript
        // line containing the same text cannot advance the typing check.
        let draft = editor_rows(rows).map(|range| {
            rows[range]
                .iter()
                .map(|row| super::editor_text(row))
                .collect::<String>()
        });
        let editor = draft.as_deref();
        // Keep only fixed cue flags for timeouts, never row or wire data.
        self.cues = format!(
            "request={} ready={} unavailable={} review={} label={} discard={discarded} \
             waiting={} completed={} f6={} f7={} repository={} editor_match={} \
             editor_empty={} editor_label={} mask={} checking={} choose={} first={} second={} public={}",
            visible("Secret requested"),
            visible("Secrets ready"),
            visible("unavailable"),
            visible(TITLE),
            visible("{{SECRET_ID="),
            visible("Waiting") || visible("waiting"),
            visible("Review complete."),
            visible("F6 review"),
            visible("F7 decline"),
            visible("fixture/checks"),
            editor == Some(REQUEST),
            editor == Some(""),
            editor.is_some_and(|line| line.starts_with("{{SECRET_ID=")),
            visible("/secret ******"),
            visible("Checking secret request"),
            visible("F5 choose"),
            visible("Value 1/2"),
            visible("Value 2/2"),
            editor.is_some_and(|line| line.starts_with(PUBLIC)),
        );
        // Redraws alone must not extend the deadline.
        if self.advanced.elapsed() >= Duration::from_secs(8) {
            self.stalled();
        }
        if matches!(
            self.step,
            Step::Buffered | Step::EraseBuffered | Step::OptIn
        ) {
            assert!(!visible("Secrets ready") && !visible("Connecting to secret review"));
            if !banner(rows, 1)?.contains(
                "F10 enable secret review for the next prompt only. Each use needs approval.",
            ) {
                return None;
            }
            // A real foreground reader must ignore F10 in a burst and
            // preserve ordinary typing. Only a later fresh press works.
            let (step, input): (_, &[u8]) = match (self.step, editor) {
                (Step::Buffered, Some("")) => (Step::EraseBuffered, b"\x1b[21~x"),
                (Step::EraseBuffered, Some("x")) => (Step::OptIn, b"\x7f"),
                (Step::OptIn, Some("")) => (Step::Ready, b"\x1b[21;1:1~"),
                _ => return None,
            };
            master.write_all(input).unwrap();
            self.step = step;
            self.advanced = Instant::now();
            return None;
        }
        if self.step == Step::Ready && visible("Secrets ready") {
            assert!(visible("for your next prompt only") && visible("F7 cancel"));
        }
        if self.choice.family() {
            return self.family_frame(rows, editor, master, control).await;
        }
        let (step, input): (_, &[u8]) = match self.step {
            Step::Ready if visible("Secrets ready") => (Step::Typed, REQUEST.as_bytes()),
            Step::Typed if editor == Some(REQUEST) => (Step::Request, b"\r"),
            Step::Request
                if visible("Secret requested")
                    && visible("fixture/checks")
                    && visible("F7 decline") =>
            {
                match self.choice {
                    Choice::Decline => (Step::Reply, b"\x1b[18~"),
                    Choice::Mixed | Choice::Format => (Step::Choose, DRAFT),
                    _ => (Step::Mask, b"/secret synthetic-value"),
                }
            }
            Step::Choose => {
                let banner = banner(rows, 2)?;
                if !banner.contains("F5 choose") {
                    return None;
                }
                assert!(banner.contains("F7 decline") && !banner.contains("F6 review"));
                self.pair = Some(Pair::from_editor(editor?));
                (Step::First, b"\x1b[15~")
            }
            Step::First | Step::Second => {
                let banner = banner(rows, 2)?;
                let second = self.step == Step::Second;
                if !banner.contains(if second { "Value 2/2" } else { "Value 1/2" }) {
                    return None;
                }
                let pair = self.pair.as_ref().unwrap();
                pair.check_selection(&banner, editor?, second);
                if second {
                    self.label = Some(pair.second.clone());
                    (Step::Approval, b"\x1b[17~")
                } else if self.choice == Choice::Format {
                    (Step::Discard, b"\x1b[17~")
                } else {
                    (Step::Second, b"\x1b[15~")
                }
            }
            Step::Mask if editor.is_some_and(|line| line.contains("/secret ******")) => {
                (Step::Label, b"\r")
            }
            Step::Label if visible("F6 review") => {
                let label = editor.filter(|s| s.starts_with("{{SECRET_ID="))?;
                self.label = Some(Reference::try_from(label.to_owned()).unwrap());
                (Step::Approval, b"\x1b[17~")
            }
            Step::Approval if rows[0] == TITLE => return self.answer(rows, master),
            Step::Discard if discarded && visible("Ctrl+G") => {
                if self.choice == Choice::Resize {
                    let rule = "─".repeat(usize::from(RESIZED_WIDTH));
                    assert!(
                        rows.windows(3)
                            .any(|w| { w[0] == rule && w[1].contains("Ctrl+G") && w[2] == rule })
                    );
                    assert!(!visible(TITLE) && !visible("Keys 6/6"));
                }
                (Step::Reply, b"\x07")
            }
            Step::Reply if !discarded && self.pair.is_some() && visible("Review complete.") => {
                let pair = self.pair.as_ref()?;
                let kept = if self.choice == Choice::Mixed {
                    &pair.first
                } else {
                    &pair.second
                };
                assert!(
                    editor?.strip_prefix(PUBLIC) == Some(kept.label()),
                    "wrong remaining draft"
                );
                // End then one Backspace must remove exactly the surviving
                // binding, including when the first one was discarded.
                (Step::Erase, b"\x1b[F\x7f")
            }
            Step::Erase if editor == Some(PUBLIC) => (Step::Clear, b"\x7f\x7f\x7f\x7f"),
            Step::Clear if editor == Some("") => (Step::Exit, b"\x04"),
            Step::Reply if !discarded && editor == Some("") && visible("Review complete.") => {
                (Step::Exit, b"\x04")
            }
            _ => return None,
        };
        master.write_all(input).unwrap();
        self.advanced = Instant::now();
        self.step = step;
        None
    }

    fn answer(&mut self, rows: &[String], master: &mut File) -> Option<u16> {
        let (owner, recipient) = self.actors();
        let offer = self.step == Step::OfferApproval;
        let (title, recipient_role, disclosure, result) = if offer {
            (
                family::OFFER,
                "Offer to",
                "No credential will be sent now.",
                "Use at api.github.com requires a second approval.",
            )
        } else {
            (
                TITLE,
                "Requested by",
                "api.github.com will receive this credential once.",
                "The chat receives only the run status.",
            )
        };
        let expected = [
            title.to_owned(),
            self.label.as_ref().unwrap().label().to_owned(),
            format!("Secret owner {owner}"),
            format!("{recipient_role} {recipient}"),
            "Read the most recent GitHub Actions run".to_owned(),
            "Repository fixture/checks".to_owned(),
            disclosure.to_owned(),
            result.to_owned(),
        ];
        assert!(rows[..8] == expected, "incomplete or changed review");
        let seconds = rows[8]
            .strip_prefix("Approval expires within ")
            .and_then(|s| s.strip_suffix(" s."))
            .and_then(|s| s.parse::<u64>().ok())
            .expect("missing review deadline");
        assert!((1..=120).contains(&seconds));
        let challenge = rows[9]
            .strip_prefix("Type ")
            .and_then(|line| line.strip_suffix(" and Enter to allow. Esc cancels."))
            .expect("missing approval challenge");
        if self.step == Step::UseApproval {
            self.family.check_fresh(challenge);
        }
        assert!(
            challenge.len() == 6
                && challenge
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        );
        assert!(
            self.challenge
                .get_or_insert_with(|| challenge.to_owned())
                .as_str()
                == challenge
        );

        let mut extra = rows[10..].iter().filter(|line| !line.is_empty());
        let progress = extra.next().map_or(0, |line| {
            line.strip_prefix("Keys ")
                .and_then(|s| s.strip_suffix("/6"))
                .and_then(|s| s.parse::<usize>().ok())
                .expect("unexpected approval progress")
        });
        assert!(extra.next().is_none(), "overlay in approval view");
        // An unrelated redraw can repeat the previous progress count.
        // Require a visible acknowledgement before the next press.
        if progress != self.sent {
            assert_eq!(self.sent.checked_sub(1), Some(progress));
            return None;
        }
        self.advanced = Instant::now();
        if self.choice == Choice::Paste {
            let paste = format!("\x1b[200~{challenge}\r\x1b[201~");
            master.write_all(paste.as_bytes()).unwrap();
            self.step = Step::Discard;
            return None;
        }
        assert!(
            matches!(self.choice, Choice::Allow | Choice::Resize | Choice::Mixed)
                || matches!(self.step, Step::OfferApproval | Step::UseApproval)
        );
        if self.choice == Choice::Resize && progress == challenge.len() {
            // All six presses have been acknowledged. Resize alone must
            // cancel the approval while it is waiting for the final Enter.
            let fd = master.as_fd();
            let mut size = tcgetwinsize(fd).unwrap();
            assert_eq!((size.ws_col, size.ws_row), (100, 20));
            size.ws_col = RESIZED_WIDTH;
            self.step = Step::Discard;
            tcsetwinsize(fd, size).unwrap();
            return Some(size.ws_col);
        }
        let key = challenge
            .as_bytes()
            .get(self.sent)
            .copied()
            .unwrap_or(b'\r');
        master
            .write_all(format!("\x1b[{key};1:1u").as_bytes())
            .unwrap();
        if key == b'\r' {
            if self.choice.family() {
                self.family_entered();
            } else {
                self.step = Step::Reply;
            }
        } else {
            self.sent += 1;
        }
        None
    }
}
