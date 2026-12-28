//! B2s measures a separate turn so neither the markers nor the screen
//! predicates affect the streaming keystroke cases. The backend and the
//! terminal reader stamp writes and arrivals on the same monotonic clock.

use super::{
    Bench, Case, Collected, PREDICATE_TIMEOUT, Recorder, SETUP_TIMEOUT,
    attach::{Failure, SETTLE_LIMIT, SETTLE_QUIET, detach, fail},
    keys, millis,
};
use crate::{
    fake_backend::{DEFAULT_RATE_TOK_S, Response},
    screen,
};
use quip_test_support::pty::Predicate;
use serde_json::json;
use std::time::Instant;

struct Marker {
    delta: usize,
    glyph: char,
}

/// Each marker is one CJK Extension A character absent from the fixtures.
/// It and a space occupy one four-byte delta. Six ordinary deltas between
/// markers give a 70 ms interval at 100 tokens/s, sampling different phases
/// of both preview publication and polling. Let the stream continue for
/// another second so the last marker can appear before the final commit.
fn answer(samples: usize) -> (Response, Vec<Marker>) {
    let mut response = Response::new();
    let mut markers = Vec::with_capacity(samples);
    for index in 0..samples {
        let glyph = char::from_u32(0x3400 + index as u32).expect("a CJK marker");
        markers.push(Marker {
            delta: response.deltas(),
            glyph,
        });
        response = response.with_text(&format!("{glyph} abc abc abc abc abc abc "));
    }
    let tail = "abc ".repeat(DEFAULT_RATE_TOK_S as usize);
    (response.with_text(&tail), markers)
}

pub(super) fn run(bench: &Bench, case: &Case, recorder: &Recorder) -> Collected {
    let mut collected = Collected::new("ms");
    if let Err(failure) = session(bench, case, recorder, &mut collected) {
        fail(recorder, case, "setup", failure, &mut collected);
    }
    collected
}

fn session(
    bench: &Bench,
    case: &Case,
    recorder: &Recorder,
    collected: &mut Collected,
) -> Result<(), Failure> {
    let target = bench.target.to_string();
    let mut terminal = bench.terminal(&["resume", &target], case.size, case.mode, None)?;
    terminal.wait_for(screen::attached(&bench.marker), PREDICATE_TIMEOUT)?;
    terminal.quiet(SETTLE_QUIET, SETTLE_LIMIT)?;
    let (response, markers) = answer(case.samples);
    let expected = response.deltas();
    // Arm every predicate before the prompt. A single PTY chunk often
    // satisfies several at once, each with its own backend write time.
    let pending: Vec<_> = markers
        .iter()
        .map(|marker| terminal.expect(Predicate::contains(marker.glyph)))
        .collect();
    bench.script([response]);
    let run = keys::prompt(bench, &terminal)?
        .ok_or_else(|| Failure::new("no run after the prompt", Some(terminal.contents())))?;
    let completion = bench
        .block_on(bench.backend().first_completion(SETUP_TIMEOUT))
        .map_err(|message| Failure::new(message, Some(terminal.contents())))?;
    let Some(end) = completion
        .last_byte
        .filter(|_| completion.status == 200 && completion.deltas.len() == expected)
    else {
        return Err(Failure::new(
            format!(
                "incomplete reply (status {}, {} of {expected} deltas)",
                completion.status,
                completion.deltas.len()
            ),
            Some(terminal.contents()),
        ));
    };
    let mut streamed = 0;
    for (index, (marker, watch)) in markers.iter().zip(pending).enumerate() {
        let sample = index + 1;
        let written = completion.deltas[marker.delta];
        let deadline = written + PREDICATE_TIMEOUT;
        let result = watch
            .wait(deadline.saturating_duration_since(Instant::now()))
            .map_err(Failure::from)
            .and_then(|seen| {
                latency(written, seen)
                    .map(|ms| (seen, ms))
                    .map_err(|message| Failure::new(message, Some(terminal.contents())))
            });
        let (seen, ms) = match result {
            Ok((seen, ms)) => (Some(seen), ms),
            Err(failure) => {
                fail(recorder, case, &sample.to_string(), failure, collected);
                (None, f64::INFINITY)
            }
        };
        if seen.is_some_and(|at| at < end) {
            streamed += 1;
        }
        collected.samples.push(ms);
        collected.rows.push(json!({
            "sample": sample,
            "delta": marker.delta + 1,
            "written_ms": millis(completion.received, written),
            "visible_ms": seen.map(|at| millis(completion.received, at)),
            "before_reply_end": seen.map(|at| at < end),
            "ms": ms,
        }));
    }
    collected
        .extra
        .push(crate::report::Measurement::from_samples(
            "stream.glyphs_before_end",
            "count",
            &[streamed as f64],
            None,
        ));
    recorder.keep(&case.id, "end", || terminal.contents());
    if let Err(failure) = detach(&mut terminal, false) {
        fail(recorder, case, "detach", failure, collected);
    }
    keys::finish_turn(bench, case, run, collected);
    Ok(())
}

/// A watch already satisfied when awaited can still have arrived too late.
/// Never turn a stale glyph into a zero-latency observation.
fn latency(written: Instant, seen: Instant) -> Result<f64, &'static str> {
    let elapsed = seen
        .checked_duration_since(written)
        .ok_or("glyph already visible before its delta was written")?;
    if elapsed > PREDICATE_TIMEOUT {
        return Err("glyph arrived after the predicate timeout");
    }
    Ok(elapsed.as_secs_f64() * 1e3)
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_test_support::pty::vt100;
    use std::{collections::HashSet, num::NonZeroU16, time::Duration};

    #[test]
    fn the_script_marks_distinct_deltas_with_one_glyph_each() {
        let (response, markers) = answer(100);
        let events = response.events();
        let mut glyphs = HashSet::new();
        assert_eq!(markers.len(), 100);
        for (index, marker) in markers.iter().enumerate() {
            assert!(glyphs.insert(marker.glyph));
            assert_eq!(marker.delta, 7 * index);
            assert_eq!(
                events[marker.delta],
                quip_test_support::sse::text(&format!("{} ", marker.glyph))
            );
        }
        assert_eq!(response.deltas(), 700 + DEFAULT_RATE_TOK_S as usize);
    }

    #[test]
    fn a_partial_character_waits_for_the_chunk_that_draws_it() {
        let (_, markers) = answer(3);
        let watches = markers
            .iter()
            .map(|marker| Predicate::contains(marker.glyph))
            .collect::<Vec<_>>();
        let mut terminal =
            vt100::Parser::new(NonZeroU16::new(2).unwrap(), NonZeroU16::new(20).unwrap(), 0);
        let text = format!("{} {}", markers[0].glyph, markers[1].glyph);
        terminal.process(&text.as_bytes()[..2]);
        assert!(watches.iter().all(|watch| !watch.holds(terminal.screen())));
        terminal.process(&text.as_bytes()[2..]);
        assert!(watches[0].holds(terminal.screen()));
        assert!(watches[1].holds(terminal.screen()));
        assert!(!watches[2].holds(terminal.screen()));
    }

    #[test]
    fn coalesced_glyphs_keep_their_own_write_times_and_deadlines() {
        let first = Instant::now();
        let second = first + Duration::from_millis(70);
        let seen = first + Duration::from_millis(150);
        assert_eq!(latency(first, seen), Ok(150.0));
        assert_eq!(latency(second, seen), Ok(80.0));
        assert!(latency(second, first).is_err());
        let deadline = first + PREDICATE_TIMEOUT;
        assert!(latency(first, deadline + Duration::from_millis(1)).is_err());
        assert!(latency(second, deadline + Duration::from_millis(1)).is_ok());
    }
}
