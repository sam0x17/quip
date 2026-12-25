//! Two separate authorizations in one real foreground client.
use super::*;

pub(super) const OFFER: &str = "Quip | Offer a secret to one agent";
const PREFIX: &str = "Check this workflow run with ";
const PASTE: &[u8] = b"\x1b[200~Check this workflow run with secret`synthetic-value`.\x1b[201~";
const F5: &[u8] = b"\x1b[15~";
const F6: &[u8] = b"\x1b[17~";

pub(super) struct State {
    child: Option<(SessionId, u64)>,
    offer_challenge: Option<String>,
    approved: Option<oneshot::Sender<()>>,
    removed: bool,
    completed: bool,
}

impl State {
    pub(super) fn new(approved: oneshot::Sender<()>) -> Self {
        Self {
            child: None,
            offer_challenge: None,
            approved: Some(approved),
            removed: false,
            completed: false,
        }
    }

    pub(super) fn check_fresh(&self, challenge: &str) {
        assert!(
            self.offer_challenge
                .as_deref()
                .is_some_and(|old| old != challenge),
            "use must have its own challenge"
        );
    }

    fn check_pair(&mut self, banner: &str, root: SessionId, label: &Reference) {
        assert!(banner.contains(label.label()), "missing reserved label");
        // The direction also contains "Parent" or "Child". Only an
        // exact full ID makes an identity row.
        let (_, rest) = banner
            .split_once(&format!("Parent {root}"))
            .expect("missing parent ID");
        assert!(rest.starts_with(' '));
        let mut words = rest.split_whitespace();
        assert!(words.by_ref().any(|word| word == "Child"));
        let id = words.next().expect("missing child ID");
        let child = id
            .parse::<SessionId>()
            .unwrap_or_else(|_| panic!("invalid child ID"));
        assert!(child != root && id == child.to_string());
        assert!(words.by_ref().any(|word| word == "Assignment"));
        let assignment = words
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|n| *n != 0)
            .expect("invalid assignment");
        assert!(
            *self.child.get_or_insert((child, assignment)) == (child, assignment),
            "agent changed during selection"
        );
    }
}

fn label(editor: &str) -> Reference {
    let value = editor
        .strip_prefix(PREFIX)
        .and_then(|s| s.strip_suffix('.'))
        .expect("unexpected public draft");
    Reference::try_from(value.to_owned()).unwrap()
}

impl Driver {
    pub(super) fn actors(&self) -> (SessionId, SessionId) {
        if !self.choice.family() {
            return (self.root, self.root);
        }
        let (child, _) = self.family.child.expect("missing selected child");
        if self.choice == Choice::Down {
            (self.root, child)
        } else {
            (child, self.root)
        }
    }

    pub(super) async fn family_frame(
        &mut self,
        rows: &[String],
        editor: Option<&str>,
        master: &mut File,
        control: &std::os::fd::OwnedFd,
    ) -> Option<u16> {
        let banner = banner(rows, 5).unwrap_or_default();
        let cue = |s: &str| banner.contains(s);
        let visible = |s: &str| rows.iter().any(|row| row.contains(s));
        let withdrawn = self.choice == Choice::Withdrawn;
        if withdrawn {
            assert!(
                !visible(TITLE) && !cue("Review use"),
                "withdrawn use was offered"
            );
        }
        if self.step == Step::Complete {
            assert!(
                !cue("Review use") && !cue("Review offer"),
                "unexpected repeat request"
            );
            self.family.removed |= visible("Shared secret removed") || cue("Shared secret removed");
            self.family.completed |= visible("Family review complete.");
        }
        self.cues.push_str(&format!(
            " reserve={} reserved={} agent={} down={} up={} publish={} offer={} use={} \
             removed={} complete={}",
            cue("F8 reserve"),
            cue("Secret reserved"),
            cue("F5 choose agent"),
            cue("Parent to child"),
            cue("Child to parent"),
            cue("F6 publish"),
            cue("Review offer"),
            cue("Review use"),
            self.family.removed,
            self.family.completed
        ));
        let (next, input): (_, &[u8]) = match self.step {
            Step::Ready if visible("Secrets ready") => (Step::Reserve, PASTE),
            Step::Reserve if cue("F8 reserve") => {
                self.label = Some(label(editor?));
                (Step::Reserved, b"\x1b[19~")
            }
            Step::Reserved if cue("Secret reserved") || visible("Secret reserved") => {
                assert!(
                    self.label.as_ref() == Some(&label(editor?)),
                    "reserved draft changed"
                );
                (Step::Agent, b"\r")
            }
            Step::Agent if cue("F5 choose agent") && editor == Some("") => (Step::Down, F5),
            Step::Down | Step::Up if cue("F6 publish") => {
                let down = self.step == Step::Down;
                if !cue(if down {
                    "Parent to child"
                } else {
                    "Child to parent"
                }) {
                    return None;
                }
                self.family
                    .check_pair(&banner, self.root, self.label.as_ref().unwrap());
                if down && self.choice != Choice::Down {
                    (Step::Up, F5)
                } else {
                    (Step::Offer, F6)
                }
            }
            Step::Offer if cue("Review offer") && cue("F6 review") => (Step::OfferApproval, F6),
            Step::OfferApproval if rows[0] == OFFER => return self.answer(rows, master),
            Step::Use if cue("Review use") && cue("F6 review") => (Step::UseApproval, F6),
            Step::UseApproval if rows[0] == TITLE => return self.answer(rows, master),
            Step::Complete
                if self.family.completed
                    && (!withdrawn || self.family.removed)
                    && visible(if withdrawn {
                        "Secrets ready"
                    } else {
                        "Secret review finished."
                    })
                    && editor == Some("") =>
            {
                // Only the daemon fixture can see that child completion
                // mail and any follow-up generation have both settled.
                // Wait on the original pipe, separate from terminal input.
                let mut events =
                    tokio::net::unix::pipe::Receiver::from_owned_fd(control.try_clone().unwrap())
                        .unwrap();
                assert_eq!(events.read_u8().await.unwrap(), b'.');
                (Step::Exit, b"\x04")
            }
            _ => return None,
        };
        master.write_all(input).unwrap();
        self.step = next;
        self.advanced = Instant::now();
        None
    }

    pub(super) fn family_entered(&mut self) {
        self.step = match self.step {
            Step::OfferApproval => {
                self.family.offer_challenge = self.challenge.take();
                self.sent = 0;
                if self.choice == Choice::Withdrawn {
                    Step::Complete
                } else {
                    Step::Use
                }
            }
            Step::UseApproval => {
                self.family.approved.take().unwrap().send(()).unwrap();
                Step::Complete
            }
            _ => unreachable!(),
        };
    }
}
