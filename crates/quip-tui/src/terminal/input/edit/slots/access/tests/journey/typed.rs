//! Each native submission needs a fresh decision on the original PTY,
//! including a plain first prompt and later reuse with no new bodies.
use super::super::super::{
    submission::{Screen, read_edit},
    transport::{Attached, Draft, Observer},
};
use super::*;
use crate::terminal::foreground::{Focus, Native};
use crate::{
    app::ConsentSurface,
    terminal::{input::Reading, model::Screen as Display},
};
use crate::{editor::Editor, keymap::Keymap, network::ReviewBinding, terminal::input::Field};
use crossterm::event::Event;
use quip_types::RunState;
use rustix::stdio::{dup2_stdin, dup2_stdout};
use std::{os::fd::OwnedFd, sync::atomic::Ordering};
use tokio::sync::mpsc::UnboundedReceiver;

struct Console<'a> {
    writer: &'a OwnedFd,
    tty: &'a OwnedFd,
    bytes: UnboundedReceiver<Vec<u8>>,
}

impl Console<'_> {
    // The raw PTY carries no NUL in either frame. Delimit the exact
    // output of each synchronous draw before injecting a decision.
    async fn frame(&mut self, display: &mut Display, mode: &[u8]) -> Vec<String> {
        assert_eq!(write(self.tty, &[0]).unwrap(), 1);
        let mut wire = Vec::new();
        timeout(Duration::from_secs(3), async {
            while wire.last() != Some(&0) {
                wire.extend(self.bytes.recv().await.expect("terminal drain stopped"));
                assert!(wire.len() < 64 * 1024);
            }
        })
        .await
        .unwrap();
        wire.pop();
        interactive::public_output(&wire);
        assert!(wire.windows(mode.len()).any(|w| w == mode));
        assert!(wire.windows(4).any(|w| w == b"\x1b[2J"));
        let styling =
            regex::bytes::Regex::new(r"\x1b\[(?:\?25[hl]|[0-9:;]*m|[<>][0-9]+u)").unwrap();
        display.feed(&styling.replace_all(&wire, &b""[..]));
        display.feed(b"\x1b[21;1H");
        let rows = display.text();
        interactive::public_output(rows.concat().as_bytes());
        rows
    }
}

fn generation_screen(rows: &[String], root: SessionId, branch: BranchId) {
    // Compare the actual screen independently of the renderer. No labels,
    // draft or previous approval can stand in for this disclosure.
    let expected = [
        "Allow command access for this turn?".to_owned(),
        format!("Chat {root}"),
        format!("Branch {branch}"),
        "Revision 0".to_owned(),
        "Arbitrary commands can receive secrets on standard input.".to_owned(),
        "Programs may save them, send them elsewhere or change external systems.".to_owned(),
        "This includes any values still available on this connection.".to_owned(),
        "Commands can create and use new secrets during this turn.".to_owned(),
    ];
    assert_eq!(rows.len(), 20);
    assert!(rows.starts_with(&expected), "missing generation disclosure");
    let seconds = rows[8]
        .strip_prefix("Offer expires within ")
        .and_then(|s| s.strip_suffix(" s."))
        .and_then(|s| s.parse::<u64>().ok())
        .expect("missing offer deadline");
    assert!((1..=120).contains(&seconds));
    assert!(rows[9] == "Press a to allow this turn. Esc cancels.");
    assert!(
        rows[10..].iter().all(String::is_empty),
        "unexpected overlay"
    );
}

async fn submit<'a>(
    console: &mut Console<'_>,
    screen: Screen<'_>,
    socket: Attached<'a>,
    observer: &mut Client,
    draft: Draft<'_>,
    labels: &[String],
) -> Attached<'a> {
    let editor = draft.editor;
    let branch = draft.branch;
    let run = draft.run;
    let count = draft.field.labels().len();
    let mut surface = ConsentSurface::new(console.tty).unwrap();
    let mut expected = Vec::new();
    let prompt = socket
        .present(Observer::Direct(observer), screen, draft, |rows| {
            surface.draw(rows, 100, 20)?;
            expected = rows.to_vec();
            Ok(())
        })
        .await
        .unwrap();
    let mut display = Display::new(100, 21);
    let actual = console.frame(&mut display, b"\x1b[>9u").await;
    assert!(actual.starts_with(&expected));
    assert!(actual[expected.len()..].iter().all(String::is_empty));
    assert!(
        actual
            .iter()
            .any(|row| row.starts_with("Arbitrary commands"))
    );
    assert!(
        actual
            .iter()
            .any(|row| row.starts_with("Programs may save"))
    );
    if labels.is_empty() {
        assert_eq!(count, 0);
        generation_screen(&actual, branch.session_id, branch.id);
    } else {
        assert!(actual.iter().any(|row| row
            == if count == 0 {
                "Previously submitted IDs"
            } else {
                "New IDs"
            }));
        for label in labels {
            assert_eq!(actual.iter().filter(|r| *r == label).count(), 1);
        }
    }
    let text = actual.concat();
    for forbidden in ["fenced-row-", "Use both again", "Use ✦"] {
        assert!(!text.contains(forbidden));
    }
    press(console.writer, b'a');
    let (mut socket, batch, response) = prompt
        .submit(editor)
        .await
        .expect("native turn outcome unconfirmed");
    surface.close().unwrap();
    let cleared = console.frame(&mut display, b"\x1b[<1u").await;
    assert!(cleared.iter().all(String::is_empty));
    assert_eq!(batch.run, run);
    assert_eq!((batch.root, batch.branch), (branch.session_id, branch.id));
    assert_eq!(batch.revision, branch.context_revision);
    assert_eq!(batch.entries.len(), count);
    let ServerResult::Command(receipt) = response else {
        panic!("missing native submission receipt");
    };
    assert_eq!(receipt.command_id, batch.command);
    assert!(
        matches!(receipt.result, CommandResult::Run(run) if run.id == batch.run
        && run.branch_id == batch.branch && run.session_id == batch.root && run.epoch == 1)
    );
    let mut declined = false;
    loop {
        sleep(Duration::from_millis(25)).await;
        if labels.is_empty() && !declined {
            declined = socket
                .decline_generated_use(quip_types::secret_use::Actor {
                    session: batch.root,
                    root: batch.root,
                    parent: None,
                    assignment: 0,
                    branch: batch.branch,
                    lease: quip_types::RunLease {
                        run_id: batch.run,
                        epoch: 1,
                    },
                })
                .await;
        }
        let ServerResult::Run(current) = observer
            .request(ClientAction::GetRun { run_id: batch.run })
            .await
            .unwrap()
        else {
            panic!("missing native turn");
        };
        match current.state {
            RunState::Completed => {
                assert_eq!(declined, labels.is_empty(), "missing child use decision");
                return socket;
            }
            RunState::Running | RunState::Waiting => {}
            _ => panic!("native turn did not complete"),
        }
    }
}

pub(super) async fn exercise(
    paths: &RuntimePaths,
    observer: &mut Client,
    binding: ReviewBinding,
    run: RunId,
    generate: bool,
) {
    let saved = interactive::Pipes::save();
    let (writer, tty) = foreground();
    dup2_stdin(&tty).unwrap();
    dup2_stdout(&tty).unwrap();
    let (bytes, done, drain) = interactive::capture(&writer);
    let mut console = Console {
        writer: &writer,
        tty: &tty,
        bytes,
    };
    let mut input = Input::new(&tty).unwrap();
    let mut focus = Focus::default();
    let mut editor = Editor::new();
    assert!(!focus.refresh_display(&input).await);
    assert_eq!(write(&writer, b"\x1b[I").unwrap(), 3);
    let keys = Keymap::test_bindings(&[]);
    let event = timeout(Duration::from_secs(3), input.next(1, true, &editor, &keys))
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(event, Reading::Event(Event::FocusGained)));
    focus.gained();
    assert!(focus.refresh_display(&input).await);
    let socket = Native::new(&mut focus, &mut input, &binding.cancelled)
        .unwrap()
        .run(Terminal::attach_socket(paths, &binding))
        .await
        .unwrap()
        .unwrap();

    let mut field = Field::default();
    let labels = if generate {
        // First submission on a fresh attachment. No prior guard, typed
        // value or filter-only entry may seed the generated-secret test.
        editor.set_text(PROMPT).unwrap();
        assert!(Reference::occurrences(editor.text()).unwrap().is_empty());
        assert!(!crate::terminal::markers::marked(editor.text()));
        input.displayed(1, true, &editor, &keys).unwrap();
        Vec::new()
    } else {
        let paste = "\x1b[200~Use ✦ secret`synthetic-value` and secret```fenced-row-a\nfenced-row-b\n```.\x1b[201~";
        assert_eq!(write(&writer, paste.as_bytes()).unwrap(), paste.len());
        read_edit(&mut input, &mut field, &mut editor, now() + REVIEW_TIME)
            .await
            .unwrap();
        let labels = field.labels();
        let [first, second] = labels.as_slice() else {
            panic!("missing bound references")
        };
        assert!(editor.text() == format!("Use ✦ {first} and {second}."));
        labels
    };
    let mut socket = submit(
        &mut console,
        Screen::new(&mut input, &mut focus, &tty, view(100, 20)),
        socket,
        observer,
        Draft {
            branch: &binding.branch,
            run,
            field,
            editor: &editor,
        },
        &labels,
    )
    .await;

    if !generate {
        // A filter-only ID in the next draft cannot become a submitted value.
        let other = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
        let mut native = Native::new(&mut focus, &mut input, &binding.cancelled).unwrap();
        socket = socket
            .protect(&mut native, &other, b"X-Reflected")
            .await
            .unwrap();
        let ServerResult::Branch(current) = observer
            .request(ClientAction::GetBranch {
                branch_id: binding.branch.id,
            })
            .await
            .unwrap()
        else {
            panic!("missing branch after first turn");
        };
        editor
            .set_text(&format!("Use both again. Filter only {}.", other.label()))
            .unwrap();
        input
            .displayed(1, true, &editor, &Keymap::test_bindings(&[]))
            .unwrap();
        socket = submit(
            &mut console,
            Screen::new(&mut input, &mut focus, &tty, view(100, 20)),
            socket,
            observer,
            Draft {
                branch: &current,
                run: RunId::new(),
                field: Field::default(),
                editor: &editor,
            },
            &labels,
        )
        .await;
    }
    assert!(!binding.cancelled.is_cancelled());
    drop(socket);
    drop(saved);
    done.store(true, Ordering::Release);
    drain.join().unwrap();
    assert!(console.bytes.recv().await.is_none());
}
