//! Drive the real fullscreen client only in the daemon's one-test child.
use crate::terminal::model::Screen;
use quip_runtime::RuntimePaths;
use quip_types::{BranchId, SessionId, secret_use::Reference};
use rustix::{
    fs::{FileType, OFlags, fcntl_getfl, fcntl_setfl, fstat},
    io::{Errno, read},
    stdio::{dup2_stdin, dup2_stdout},
    termios::{tcgetwinsize, tcsetwinsize},
};
use std::{
    fs::File,
    io::{self, Write},
    os::fd::{AsFd, OwnedFd},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};
use tokio::{sync::mpsc, time::timeout};

mod native;
mod review;

const MAX_OUTPUT: usize = 4 * 1024 * 1024;
const BEGIN: &[u8] = b"\x1b[?2026h";
const END: &[u8] = b"\x1b[?2026l";

pub(super) struct Pipes {
    input: OwnedFd,
    output: OwnedFd,
}

impl Pipes {
    pub(super) fn save() -> Self {
        fn copy(pipe: impl AsFd) -> OwnedFd {
            assert_eq!(
                FileType::from_raw_mode(fstat(&pipe).unwrap().st_mode),
                FileType::Fifo
            );
            pipe.as_fd().try_clone_to_owned().unwrap()
        }
        io::stdout().flush().unwrap();
        Self {
            input: copy(io::stdin()),
            output: copy(io::stdout()),
        }
    }
}

impl Drop for Pipes {
    fn drop(&mut self) {
        let flush = io::stdout().flush();
        let input = dup2_stdin(&self.input);
        let output = dup2_stdout(&self.output);
        if !thread::panicking() {
            flush.unwrap();
            input.unwrap();
            output.unwrap();
        }
    }
}

pub(super) fn capture(
    master: &OwnedFd,
) -> (
    mpsc::UnboundedReceiver<Vec<u8>>,
    Arc<AtomicBool>,
    thread::JoinHandle<()>,
) {
    // A synchronous fullscreen write can fill the PTY on the test's
    // single runtime thread. Drain it independently through final restore.
    let (send, receive) = mpsc::unbounded_channel();
    let reader = master.try_clone().unwrap();
    // On Darwin a hung-up PTY master can block forever instead of
    // reporting EOF. After the client restores its output pipe, read
    // everything it already wrote before closing the capture channel.
    fcntl_setfl(&reader, fcntl_getfl(&reader).unwrap() | OFlags::NONBLOCK).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let closed = done.clone();
    let drain = thread::spawn(move || {
        let mut buffer = [0; 8192];
        let mut remaining = MAX_OUTPUT;
        loop {
            let finished = closed.load(Ordering::Acquire);
            match read(&reader, &mut buffer) {
                Ok(0) | Err(Errno::IO) => break,
                Err(Errno::INTR) => continue,
                Err(Errno::AGAIN) if finished => break,
                Err(Errno::AGAIN) => thread::park_timeout(Duration::from_millis(4)),
                Err(error) => panic!("reading private terminal failed {error}"),
                Ok(count) if remaining > 0 => {
                    if send.send(buffer[..count].to_vec()).is_err() {
                        break;
                    }
                    remaining = remaining.saturating_sub(count);
                }
                Ok(_) => {}
            }
        }
    });
    (receive, done, drain)
}

pub(super) async fn exercise(paths: RuntimePaths, root: SessionId, branch: BranchId) {
    let case = std::env::var("QUIP_TEST_REVIEW_CASE");
    let editor = match case.as_deref() {
        Ok("native-editor") => Some(native::Case::Typed),
        Ok("native-generated-reuse") => Some(native::Case::Generated),
        Ok("native-ask-reuse") => Some(native::Case::Ask),
        Ok("native-loan-down") => Some(native::Case::LoanDown),
        Ok("native-loan-up") => Some(native::Case::LoanUp),
        Ok("native-send-down") => Some(native::Case::SendDown),
        Ok("native-send-up") => Some(native::Case::SendUp),
        _ => None,
    };
    let choice = match case.as_deref() {
        Ok("interactive") => None,
        _ if editor.is_some() => None,
        Ok("live-allow") => Some(review::Choice::Allow),
        Ok("live-decline") => Some(review::Choice::Decline),
        Ok("live-paste") => Some(review::Choice::Paste),
        Ok("live-resize") => Some(review::Choice::Resize),
        Ok("live-mixed") => Some(review::Choice::Mixed),
        Ok("live-format") => Some(review::Choice::Format),
        Ok("family-down") => Some(review::Choice::Down),
        Ok("family-up") => Some(review::Choice::Up),
        Ok("family-withdrawn") => Some(review::Choice::Withdrawn),
        _ => panic!("expected an isolated terminal case"),
    };
    let saved = Pipes::save();
    let control = saved.input.try_clone().unwrap();
    let (master, tty) = super::foreground();
    dup2_stdin(&tty).unwrap();
    dup2_stdout(&tty).unwrap();
    drop(tty);

    let (receive, done, drain) = capture(&master);
    let (approved, permission) = tokio::sync::oneshot::channel();
    let client = async move {
        let result = match choice {
            Some(choice) => Box::pin(review::run(paths, root, branch, choice, permission)).await,
            None if editor.is_some() => Box::pin(crate::app::run_native(paths, root, branch)).await,
            None => Box::pin(crate::app::run_protected(paths, root)).await,
        };
        drop(saved);
        done.store(true, Ordering::Release);
        result.unwrap();
    };
    let mut review = choice.map(|choice| review::Driver::new(root, choice, approved));
    let mut native = editor.map(|case| native::Driver::new(root, branch, case));
    timeout(Duration::from_secs(25), async {
        tokio::join!(
            client,
            drive(
                File::from(master),
                receive,
                &mut review,
                &mut native,
                control
            )
        );
    })
    .await
    .unwrap_or_else(|_| {
        if let Some(review) = &review {
            review.stalled();
        }
        if let Some(native) = &native {
            native.stalled();
        }
        panic!("interactive terminal did not close")
    });
    drain.join().unwrap();
}

#[derive(Debug, PartialEq, Eq)]
enum Step {
    Attach,
    Typed,
    Reply,
    Prefix,
    Mask,
    ResizedMask,
    Label,
    Erased,
    Pasted,
    Cleared,
    Draining,
    Dismiss,
    Exit,
}

fn find(bytes: &[u8], needle: &[u8]) -> Option<usize> {
    bytes.windows(needle.len()).position(|w| w == needle)
}

pub(super) fn public_output(bytes: &[u8]) {
    for forbidden in [
        b"synthetic".as_slice(),
        b"tic-value",
        b"c3ludGhldGljLXZhbHVl",
        b"X-Reflected",
        b"Authorization: Bearer",
        b"\x1b]4;",
        b"\x1b]10;",
        b"\x1b]11;",
    ] {
        assert!(find(bytes, forbidden).is_none(), "unsafe terminal output");
    }
}

// The Q turns alongside an ordinary editor. The private mask and
// recovery field still take up the entire row.
fn editor_text(row: &str) -> &str {
    row.rsplit_once('│')
        .map_or(row, |(editor, _)| editor)
        .trim()
}

async fn drive(
    mut master: File,
    mut receive: mpsc::UnboundedReceiver<Vec<u8>>,
    review: &mut Option<review::Driver>,
    native: &mut Option<native::Driver>,
    control: OwnedFd,
) {
    // The test screen exposes rows above the cursor. Add one spare row
    // below the actual 100 x 20 PTY for inspecting the full viewport.
    let mut screen = Screen::new(100, 21);
    let narrow_rule = "─".repeat(72);
    let decoration = regex::bytes::Regex::new(r"\x1b\[(?:\?25[hl]|[0-9:;]*m|[<>][0-9]+u)").unwrap();
    let mut wire = Vec::new();
    let mut cursor = 0;
    let mut step = Step::Attach;
    let mut reported = false;
    let mut first = None;
    while let Some(bytes) = timeout(Duration::from_secs(8), receive.recv())
        .await
        .unwrap_or_else(|_| {
            if let Some(review) = review.as_ref() {
                review.stalled();
            }
            if let Some(native) = native.as_ref() {
                native.stalled();
            }
            panic!("terminal stalled during {step:?}")
        })
    {
        let overlap = wire.len().saturating_sub(40);
        wire.extend_from_slice(&bytes);
        assert!(wire.len() < MAX_OUTPUT, "excessive terminal output");
        public_output(&wire[overlap..]);
        if native.is_some() {
            native::masked(&wire[overlap..]);
        }
        while let Some(length) = find(&wire[cursor..], END) {
            let block = &wire[cursor..cursor + length];
            cursor += length + END.len();
            let Some(start) = find(block, BEGIN) else {
                continue;
            };
            if find(&block[..start], b"\x1b[2J").is_some() {
                screen.feed(b"\x1b[2J");
            }
            // Ratatui sends cell deltas. Replay them before looking for
            // text that may span writes, styles and multiple frames.
            let frame = decoration.replace_all(&block[start + BEGIN.len()..], &b""[..]);
            public_output(&frame);
            screen.feed(&frame);
            screen.feed(b"\x1b[21;1H");
            let rows = screen.text();
            let text = rows.concat();
            public_output(text.as_bytes());
            if native.is_some() {
                native::masked(&frame);
                native::masked(text.as_bytes());
            }
            if !reported {
                if native.is_some() {
                    assert!(!text.contains("Enter to review command access."));
                }
                assert!(
                    !text.contains("F10 enable secret review") && !text.contains("Secrets ready")
                );
                if text.contains("Review fixture") {
                    // The new reader cannot inherit focus from its PTY.
                    // Only a later, drained frame may arm the shortcut.
                    master.write_all(b"\x1b[I").unwrap();
                    reported = true;
                }
                continue;
            }
            if let Some(native) = native.as_mut() {
                native.observe(&rows, &mut master, block);
                continue;
            }
            if let Some(review) = review.as_mut() {
                if let Some(width) = review.observe(&rows, &mut master, &control).await {
                    // Require the resized frame to paint its own dismissal cue.
                    screen = Screen::new(width, 21);
                }
                continue;
            }
            assert!(
                !text.contains("Secret input discarded"),
                "discard during {step:?}"
            );
            // The single-line editor is above its bottom rule and footer.
            let editor = editor_text(&rows[16]);
            let (next, input): (_, &[u8]) = match step {
                Step::Attach if text.contains("Review fixture") => {
                    (Step::Typed, b"Ordinary request.")
                }
                Step::Typed if editor == "Ordinary request." => (Step::Reply, b"\r"),
                Step::Reply if text.contains("Loop ready.") => (Step::Prefix, b"/secr"),
                Step::Prefix if rows.iter().any(|row| editor_text(row) == "/secr") => {
                    (Step::Mask, b"et synthetic-value")
                }
                Step::Mask if editor.contains("/secret ******") => {
                    let mut size = tcgetwinsize(&master).unwrap();
                    assert_eq!((size.ws_col, size.ws_row), (100, 20));
                    assert_eq!(rows[17], "─".repeat(100));
                    size.ws_col = 72;
                    tcsetwinsize(&master, size).unwrap();
                    step = Step::ResizedMask;
                    continue;
                }
                Step::ResizedMask if rows[17] == narrow_rule => {
                    // Measure the rule before clipping to the narrower
                    // viewport. Replay this frame alone to prove the mask
                    // was drawn again after the window change.
                    let size = tcgetwinsize(&master).unwrap();
                    assert_eq!((size.ws_col, size.ws_row), (72, 20));
                    screen = Screen::new(72, 21);
                    screen.feed(&frame);
                    screen.feed(b"\x1b[21;1H");
                    let fresh = screen.text();
                    assert_eq!(fresh[15], rows[17]);
                    assert_eq!(fresh[17], rows[17]);
                    assert!(fresh[16].contains("/secret ******"));
                    (Step::Label, b"\r")
                }
                Step::Label if editor.starts_with("{{SECRET_ID=") => {
                    first = Some(Reference::try_from(editor.to_owned()).unwrap());
                    (Step::Erased, b"\x7f")
                }
                Step::Erased if editor.is_empty() => {
                    (Step::Pasted, b"\x1b[200~secret`synthetic-value`\x1b[201~")
                }
                Step::Pasted if editor.starts_with("{{SECRET_ID=") => {
                    let second = Reference::try_from(editor.to_owned()).unwrap();
                    assert_ne!(first.as_ref(), Some(&second));
                    (Step::Cleared, b"\x7f")
                }
                // Quit with an incomplete opener in the same read. The
                // embedded dismissal belongs to the paste, never the shell.
                Step::Cleared if editor.is_empty() => (Step::Draining, b"\x04\x1b[20"),
                Step::Draining if text.contains("Discarding pending input") => {
                    (Step::Dismiss, b"0~secret`synthetic-value`\x07\x1b[201~")
                }
                Step::Dismiss if text.contains("Ctrl+G to exit") => (Step::Exit, b"\x07"),
                _ => continue,
            };
            master.write_all(input).unwrap();
            step = next;
        }
    }
    if let Some(review) = review {
        review.finished();
    } else if let Some(native) = native {
        native.finished();
    } else {
        assert_eq!(step, Step::Exit);
    }
    assert!(find(&wire, b"\x1b[?1049h").is_some());
    assert!(find(&wire, b"\x1b[?1049l").is_some());
}
