//! Keystroke scenarios (B2, design 4.6.4).
//!
//! The harness tracks what the input should read after each key. A key's
//! latency runs from just before its write to the arrival of the output
//! after which the input reads that text with the cursor after it. Keys
//! follow each other in a closed loop with 20-80 ms of think time, so the
//! draw tick's phase is sampled evenly, or in bursts of 20 at 30 Hz. Lines
//! stay shorter than the input, so each check reads one row; typed text is
//! ASCII letters, digits and single spaces, and Backspace removes the last
//! character.

use super::{
    Bench, Case, Collected, Keys, PREDICATE_TIMEOUT, Recorder, SETUP_TIMEOUT,
    attach::{Failure, SETTLE_LIMIT, SETTLE_QUIET, close, detach, fail},
    millis,
};
use crate::{
    fake_backend::{DEFAULT_RATE_TOK_S, Response},
    screen,
    synth::SplitMix64,
};
use quip_test_support::pty::{
    Predicate, Terminal,
    keys::{self, Modifiers},
};
use quip_types::{RunId, RunState};
use serde_json::json;
use std::time::Duration;

const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
/// Think time between keys, in milliseconds.
const THINK_MS: (u64, u64) = (20, 80);
/// Keys per burst, and the time between them (30 Hz).
const BURST_KEYS: usize = 20;
const BURST_INTERVAL: Duration = Duration::from_millis(33);
/// Backspace odds per key, per mille, while the line is not at its limit.
const BACKSPACE_PER_MILLE: u32 = 150;
/// A case stops after this many timeouts; the input is no longer known.
const MAX_TIMEOUTS: usize = 5;
/// The bytes pasted before `large_draft`: 1 MiB of 64-byte lines.
const LARGE_DRAFT_BYTES: usize = 1 << 20;
/// How long a 1 MiB paste may take to show.
const PASTE_LIMIT: Duration = Duration::from_secs(60);
/// The prompt that starts a streaming turn.
const PROMPT: &str = "perf streaming turn";

/// Where typed text goes and how it is read back.
#[derive(Clone, Copy, Debug)]
enum Input {
    /// The editor, found between its rules on every check.
    Editor,
    /// A query whose text starts at a fixed cell.
    Anchored((u16, u16)),
}

impl Input {
    fn reads(self, text: &str) -> Predicate {
        match self {
            Input::Editor => screen::editor_text(text),
            Input::Anchored(anchor) => screen::input_text(anchor, text),
        }
    }

    fn starts(self, text: &str) -> Predicate {
        match self {
            Input::Editor => screen::editor_prefix(text),
            Input::Anchored(anchor) => {
                let (row, start) = anchor;
                let prefix = text.to_owned();
                let length = u16::try_from(text.len()).unwrap_or(u16::MAX);
                Predicate::new(
                    format!("the input at {row}:{start} starts {text:?}"),
                    move |s| {
                        quip_test_support::pty::row_text(s, row, start, length) == prefix.trim_end()
                            && screen::cursor_in(s, row..=row)
                                .is_some_and(|(_, col)| col >= start + length)
                    },
                )
            }
        }
    }
}

/// The text the input should read, and the next key's effect on it.
struct Draft {
    text: String,
    limit: usize,
    rng: SplitMix64,
    /// A query typed a character at a time and erased again, so each key
    /// narrows or widens real matches, instead of random text.
    query: Option<&'static str>,
    erasing: bool,
}

/// What the picker query types: part of the fixture chats' names.
const PICKER_QUERY: &str = "synthetic chat 1";
/// What the transcript search types: words the synthetic history uses.
const SEARCH_QUERY: &str = "context window";

impl Draft {
    fn new(limit: usize, rng: SplitMix64, query: Option<&'static str>) -> Self {
        Self {
            text: String::new(),
            limit,
            rng,
            query,
            erasing: false,
        }
    }

    /// The next key: for a query, its next character, then Backspace back
    /// to empty; otherwise Backspace at the limit or by chance, else a
    /// letter, digit or single space.
    fn next(&mut self, printable_only: bool) -> &'static [u8] {
        if let Some(query) = self.query {
            if self.text.is_empty() {
                self.erasing = false;
            } else if self.text.len() == query.len() {
                self.erasing = true;
            }
            if self.erasing {
                self.text.pop();
                return keys::BACKSPACE;
            }
            let index = self.text.len();
            self.text.push_str(&query[index..=index]);
            return &query.as_bytes()[index..=index];
        }
        let erase = !self.text.is_empty()
            && !printable_only
            && (self.text.len() >= self.limit || self.rng.chance(BACKSPACE_PER_MILLE));
        if erase {
            self.text.pop();
            return keys::BACKSPACE;
        }
        let space = !self.text.is_empty() && !self.text.ends_with(' ') && self.rng.chance(150);
        let index = if space {
            None
        } else {
            Some(self.rng.below(ALPHABET.len() as u64) as usize)
        };
        match index {
            None => {
                self.text.push(' ');
                b" "
            }
            Some(index) => {
                self.text.push(char::from(ALPHABET[index]));
                &ALPHABET[index..=index]
            }
        }
    }

    fn think(&mut self) -> Duration {
        Duration::from_millis(self.rng.range(THINK_MS.0, THINK_MS.1))
    }
}

/// The case's random stream, from its ID, so a rerun types the same keys.
fn rng(case: &Case) -> SplitMix64 {
    let seed = case
        .id
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
        });
    SplitMix64::new(seed)
}

/// About `seconds` of text at the backend's rate: four-byte tokens in
/// lines of 16.
fn text_for(seconds: f64) -> String {
    let tokens = (seconds * f64::from(DEFAULT_RATE_TOK_S)).ceil() as usize;
    (0..tokens.max(1))
        .map(|index| if index % 16 == 15 { "ok.\n" } else { "abc " })
        .collect()
}

/// The answers to a streaming turn that should last about `seconds`.
fn responses(keys: Keys, seconds: f64) -> Vec<Response> {
    match keys {
        Keys::StreamingTools => {
            let rounds = (seconds / 2.0).ceil().max(1.0) as usize;
            let mut responses: Vec<Response> = (1..=rounds)
                .map(|round| {
                    Response::text(&text_for(1.6)).with_tool_call(
                        &format!("call_perf_{round}"),
                        "bash",
                        &json!({"command": format!("echo perf-{round}")}),
                    )
                })
                .collect();
            responses.push(Response::text(&text_for(1.0)));
            responses
        }
        _ => vec![Response::text(&text_for(seconds))],
    }
}

pub(super) fn run(bench: &Bench, case: &Case, keys: Keys, recorder: &Recorder) -> Collected {
    let mut collected = Collected::new("ms");
    match session(bench, case, keys, recorder, &mut collected) {
        Ok(()) => {}
        Err(failure) => fail(recorder, case, "setup", failure, &mut collected),
    }
    collected
}

fn session(
    bench: &Bench,
    case: &Case,
    keys: Keys,
    recorder: &Recorder,
    collected: &mut Collected,
) -> Result<(), Failure> {
    let streaming = matches!(keys, Keys::StreamingText | Keys::StreamingTools);
    let picker = keys == Keys::PickerSearch;
    let target = bench.target.to_string();
    let args: Vec<&str> = if picker {
        vec!["resume"]
    } else {
        vec!["resume", &target]
    };
    let mut terminal = bench.terminal(&args, case.size, case.mode, None)?;
    let (ready, limit) = if picker {
        // The picker lists the chats before its query is typed into.
        (screen::picker_open(), SETUP_TIMEOUT)
    } else {
        (screen::attached(&bench.marker), PREDICATE_TIMEOUT)
    };
    if let Err(timeout) = terminal.wait_for(ready, limit) {
        close(terminal);
        return Err(timeout.into());
    }
    terminal.quiet(SETTLE_QUIET, SETTLE_LIMIT)?;

    let mut run = None;
    if streaming {
        run = start_turn(bench, &terminal, keys, case.samples)?;
    }
    let input = match keys {
        Keys::TranscriptSearch => {
            terminal.write(&keys::csi_u('f', Modifiers::CTRL_SHIFT))?;
            terminal.wait_for(
                Predicate::new("the search box is open", |s| {
                    screen::cursor_in(s, 1..=3).is_some()
                }),
                PREDICATE_TIMEOUT,
            )?;
            Input::Anchored(
                terminal
                    .screen(|s| screen::cursor_in(s, 1..=3))
                    .unwrap_or((2, 0)),
            )
        }
        Keys::PickerSearch => {
            let rows = case.size.rows;
            Input::Anchored(
                terminal
                    .screen(|s| screen::cursor_in(s, 0..=rows))
                    .ok_or_else(|| {
                        Failure::new(
                            "the picker shows no query cursor",
                            Some(terminal.contents()),
                        )
                    })?,
            )
        }
        Keys::LargeDraft => {
            paste(&terminal)?;
            Input::Editor
        }
        _ => Input::Editor,
    };
    let limit = match input {
        Input::Editor => editor_limit(case),
        Input::Anchored(_) => 16,
    };
    let query = match keys {
        Keys::PickerSearch => Some(PICKER_QUERY),
        Keys::TranscriptSearch => Some(SEARCH_QUERY),
        _ => None,
    };
    let mut draft = Draft::new(limit, rng(case), query);
    recorder.keep(&case.id, "start", || terminal.contents());
    if keys == Keys::Burst {
        bursts(&terminal, case, input, &mut draft, recorder, collected);
    } else {
        closed_loop(&terminal, case, input, &mut draft, recorder, collected);
    }
    recorder.keep(&case.id, "end", || terminal.contents());

    // Clear the input, close what the case opened and detach.
    let in_picker = picker;
    match keys {
        Keys::TranscriptSearch => {
            terminal.write(keys::ESCAPE)?;
            terminal.wait_for(
                Predicate::new("the search box is closed", |s| {
                    screen::cursor_in(s, 1..=3).is_none()
                }),
                PREDICATE_TIMEOUT,
            )?;
        }
        Keys::LargeDraft => {
            // One Ctrl-C clears the whole draft; a second would quit.
            terminal.write(&keys::ctrl('c'))?;
        }
        Keys::PickerSearch => {}
        _ => {
            terminal.write(keys::CTRL_U)?;
        }
    }
    if !in_picker {
        terminal.wait_for(screen::editor_empty(), PREDICATE_TIMEOUT)?;
    }
    detach(&mut terminal, in_picker)?;

    // A turn under the terminal continues after it detaches (the
    // existing contract), and must complete.
    if let Some(run) = run {
        finish_turn(bench, case, run, collected);
    } else if streaming {
        collected.problem(format!("{}: no run was active after the prompt", case.id));
    }
    Ok(())
}

/// The longest draft a case types into the editor: one row.
fn editor_limit(case: &Case) -> usize {
    60.min(usize::from(case.size.cols).saturating_sub(10))
        .max(8)
}

/// Scripts a turn that outlasts `samples` keys and sends its prompt from
/// the editor; returns its run once it works.
pub(super) fn start_turn(
    bench: &Bench,
    terminal: &Terminal,
    keys: Keys,
    samples: usize,
) -> Result<Option<RunId>, Failure> {
    // About 100 ms per key with its think time, and some margin, so the
    // turn outlasts the keys.
    let seconds = samples as f64 * 0.1 + 5.0;
    bench.script(responses(keys, seconds));
    prompt(bench, terminal)
}

/// Sends the prompt after the caller has queued the streaming reply.
pub(super) fn prompt(bench: &Bench, terminal: &Terminal) -> Result<Option<RunId>, Failure> {
    terminal.write(PROMPT.as_bytes())?;
    terminal.wait_for(screen::editor_text(PROMPT), PREDICATE_TIMEOUT)?;
    let working = terminal.expect(screen::working());
    terminal.write(keys::ENTER)?;
    working.wait(PREDICATE_TIMEOUT)?;
    terminal.wait_for(screen::editor_empty(), PREDICATE_TIMEOUT)?;
    Ok(bench
        .active_run(bench.target)
        .map_err(|error| Failure::new(format!("GetActiveRun: {error}"), None))?
        .map(|run| run.id))
}

/// Types `case.samples` keys into the editor in a closed loop, as
/// `keystroke.idle_full_window` does, then clears it with Ctrl-U.
pub(super) fn type_into_editor(
    terminal: &Terminal,
    case: &Case,
    recorder: &Recorder,
    collected: &mut Collected,
) -> Result<(), Failure> {
    let mut draft = Draft::new(editor_limit(case), rng(case), None);
    closed_loop(
        terminal,
        case,
        Input::Editor,
        &mut draft,
        recorder,
        collected,
    );
    terminal.write(keys::CTRL_U)?;
    terminal.wait_for(screen::editor_empty(), PREDICATE_TIMEOUT)?;
    Ok(())
}

/// Waits for the streaming turn to complete after the terminal detached.
pub(super) fn finish_turn(bench: &Bench, case: &Case, run: RunId, collected: &mut Collected) {
    let limit = Duration::from_secs(case.samples as u64 / 10 + 30);
    match bench.wait_run(run, limit) {
        Ok(run) if run.state == RunState::Completed => {}
        Ok(run) => collected.problem(format!(
            "{}: the turn did not complete after the terminal detached ({:?} after {} s)",
            case.id,
            run.state,
            limit.as_secs()
        )),
        Err(error) => collected.problem(format!("{}: GetRun: {error}", case.id)),
    }
    for problem in bench.backend().http().problems() {
        collected.problem(format!("{}: fake backend: {problem}", case.id));
    }
    if bench.scripted() > 0 {
        collected.problem(format!(
            "{}: the turn ended with {} scripted answers unused",
            case.id,
            bench.scripted()
        ));
    }
}

/// Pastes 1 MiB of lines and waits until the editor shows its empty last
/// line with the cursor on it.
fn paste(terminal: &Terminal) -> Result<(), Failure> {
    let line = format!("{}\n", "x".repeat(63));
    let text = line.repeat(LARGE_DRAFT_BYTES / line.len());
    let pasted = Predicate::new("the pasted draft ends the editor", |s| {
        let Some((first, last)) = screen::editor_rows(s) else {
            return false;
        };
        last > first
            && screen::editor_cursor(s).is_some_and(|(row, col)| row == last && col == 0)
            && screen::editor_line(s).is_some_and(|(line, _)| line.is_empty())
    });
    let shown = terminal.expect(pasted);
    terminal.write(&keys::bracketed_paste(&text))?;
    shown.wait(PASTE_LIMIT)?;
    terminal.quiet(SETTLE_QUIET, PASTE_LIMIT)?;
    Ok(())
}

/// Brings the input back to empty after a timeout; `false` when it did not.
fn resync(terminal: &Terminal, input: Input, draft: &mut Draft) -> bool {
    draft.text.clear();
    terminal.write(keys::CTRL_U).is_ok()
        && terminal
            .wait_for(input.reads(""), PREDICATE_TIMEOUT)
            .is_ok()
}

fn closed_loop(
    terminal: &Terminal,
    case: &Case,
    input: Input,
    draft: &mut Draft,
    recorder: &Recorder,
    collected: &mut Collected,
) {
    let mut timeouts = 0;
    for index in 0..case.samples {
        std::thread::sleep(draft.think());
        let key = draft.next(false);
        let expectation = terminal.expect(input.reads(&draft.text));
        let label = format!("{}", index + 1);
        let result = terminal
            .write(key)
            .map_err(Failure::from)
            .and_then(|t0| Ok(millis(t0, expectation.wait(PREDICATE_TIMEOUT)?)));
        match result {
            Ok(ms) => {
                collected.samples.push(ms);
                collected.rows.push(json!({"sample": index + 1, "ms": ms}));
            }
            Err(failure) => {
                collected.samples.push(f64::INFINITY);
                collected
                    .rows
                    .push(json!({"sample": index + 1, "ms": null}));
                fail(recorder, case, &label, failure, collected);
                timeouts += 1;
                if timeouts >= MAX_TIMEOUTS || !resync(terminal, input, draft) {
                    collected.problem(format!(
                        "{}: stopped after {} of {} keys",
                        case.id,
                        index + 1,
                        case.samples
                    ));
                    return;
                }
            }
        }
    }
}

/// Bursts of [`BURST_KEYS`] printable keys [`BURST_INTERVAL`] apart. Each
/// key waits for the first output that shows the draft through it, which
/// may also show later keys.
fn bursts(
    terminal: &Terminal,
    case: &Case,
    input: Input,
    draft: &mut Draft,
    recorder: &Recorder,
    collected: &mut Collected,
) {
    let mut taken = 0;
    let mut timeouts = 0;
    while taken < case.samples {
        std::thread::sleep(draft.think());
        if draft.text.len() + BURST_KEYS > draft.limit && !resync(terminal, input, draft) {
            collected.problem(format!("{}: the draft could not be cleared", case.id));
            return;
        }
        let count = BURST_KEYS.min(case.samples - taken);
        let mut pending = Vec::with_capacity(count);
        for _ in 0..count {
            let key = draft.next(true);
            let expectation = terminal.expect(input.starts(&draft.text));
            match terminal.write(key) {
                Ok(t0) => pending.push((t0, expectation)),
                Err(error) => {
                    fail(recorder, case, "burst", error.into(), collected);
                    return;
                }
            }
            std::thread::sleep(BURST_INTERVAL);
        }
        let mut failed = false;
        for (t0, expectation) in pending {
            taken += 1;
            match expectation.wait(PREDICATE_TIMEOUT) {
                Ok(t1) => {
                    let ms = millis(t0, t1);
                    collected.samples.push(ms);
                    collected.rows.push(json!({"sample": taken, "ms": ms}));
                }
                Err(timeout) => {
                    collected.samples.push(f64::INFINITY);
                    collected.rows.push(json!({"sample": taken, "ms": null}));
                    fail(
                        recorder,
                        case,
                        &taken.to_string(),
                        timeout.into(),
                        collected,
                    );
                    timeouts += 1;
                    failed = true;
                }
            }
        }
        if failed && (timeouts >= MAX_TIMEOUTS || !resync(terminal, input, draft)) {
            collected.problem(format!(
                "{}: stopped after {taken} of {} keys",
                case.id, case.samples
            ));
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drafts_stay_within_their_limit_and_repeat_for_a_case() {
        let case = Case::new(
            "keystroke.idle_full_window",
            super::super::Kind::Keys(Keys::Idle),
            0,
            500,
        );
        let mut draft = Draft::new(12, rng(&case), None);
        let mut typed = Vec::new();
        for _ in 0..500 {
            let key = draft.next(false);
            assert!(draft.text.len() <= 12);
            assert!(!draft.text.starts_with(' ') && !draft.text.contains("  "));
            typed.push(key.to_vec());
            let think = draft.think();
            assert!((20..=80).contains(&(think.as_millis() as u64)));
        }
        assert!(typed.iter().any(|key| key == keys::BACKSPACE));
        let mut again = Draft::new(12, rng(&case), None);
        let replay: Vec<Vec<u8>> = (0..500)
            .map(|_| {
                let key = again.next(false).to_vec();
                again.think();
                key
            })
            .collect();
        assert_eq!(replay, typed);
        let mut burst = Draft::new(12, rng(&case), None);
        assert!((0..40).all(|_| burst.next(true) != keys::BACKSPACE));
        // A query is typed through, then erased back to empty.
        let mut query = Draft::new(16, rng(&case), Some("ab c"));
        let texts: Vec<String> = (0..10)
            .map(|_| {
                query.next(false);
                query.text.clone()
            })
            .collect();
        assert_eq!(
            texts,
            ["a", "ab", "ab ", "ab c", "ab ", "ab", "a", "", "a", "ab"]
        );
    }

    #[test]
    fn streaming_answers_last_about_as_long_as_asked() {
        let text = text_for(2.0);
        assert_eq!(text.len(), 200 * 4);
        assert!(text.ends_with("abc ") || text.ends_with("ok.\n"));
        let [answer] = responses(Keys::StreamingText, 3.0).try_into().unwrap();
        assert_eq!(answer.deltas(), 300);
        let tools = responses(Keys::StreamingTools, 7.0);
        // Four tool rounds of about 2 s and a closing answer.
        assert_eq!(tools.len(), 5);
    }
}
