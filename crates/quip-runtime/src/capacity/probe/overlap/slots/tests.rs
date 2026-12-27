use super::*;
use serde_json::{Value, json};

const WORKER: (u32, u64) = (41, 123);
const WINDOW: u64 = 262_144;

fn burst() -> Monitor {
    Monitor::new(2, WINDOW, WORKER).unwrap()
}

fn active(counts: &[u64]) -> Value {
    Value::Array(
        counts
            .iter()
            .enumerate()
            .map(|(slot, count)| {
                json!({
                    "id": slot, "n_ctx": WINDOW, "is_processing": true, "id_task": slot + 80,
                    "next_token": [{"n_decoded": count, "prob": 0.0}],
                    "params": {"seed": -1, "stop": ["end"]},
                })
            })
            .collect(),
    )
}

fn sample(monitor: &mut Monitor, rows: &Value) {
    monitor
        .observe(WORKER, rows.to_string().as_bytes(), None)
        .unwrap();
}

fn timed(monitor: &mut Monitor, rows: &Value, at: Instant) {
    monitor
        .observe(WORKER, rows.to_string().as_bytes(), Some(at))
        .unwrap();
}

fn reject(monitor: &mut Monitor, worker: (u32, u64), bytes: &[u8]) {
    let error = monitor.observe(worker, bytes, None).unwrap_err();
    assert_eq!(monitor.joint(), None);
    assert_eq!(monitor.elapsed(), None);
    assert!(!monitor.first_decoding());
    let valid = active(&[501, 502]);
    assert_eq!(
        monitor.observe(WORKER, valid.to_string().as_bytes(), None),
        Err(error)
    );
    assert_eq!(monitor.joint(), None);
    assert!(!monitor.first_decoding());
}

#[test]
fn joint_decode_timing_follows_the_strongest_unbroken_counter_interval() {
    let origin = Instant::now();
    let at = |s| origin + Duration::from_secs(s);
    for missing in [false, true] {
        let mut m = burst();
        timed(&mut m, &active(&[2, 0]), at(0));
        timed(&mut m, &active(&[10, 5]), at(10));
        timed(&mut m, &active(&[270, 273]), at(13));
        assert_eq!(m.elapsed(), Some(Duration::from_secs(3)));
        timed(&mut m, &active(&[290, 275]), at(14));
        // Either a stalled counter or a missing one breaks the interval.
        let mut split = active(&[300, 275]);
        if missing {
            split[1]["next_token"] = json!([]);
        }
        timed(&mut m, &split, at(23));
        let base = if missing { 280 } else { 275 };
        timed(&mut m, &active(&[320, base]), at(24));
        timed(&mut m, &active(&[580, 550]), at(25));
        // The new overlap has fewer tokens, so its faster clock must
        // not change the rate for the first interval.
        assert_eq!(m.joint(), Some(vec![280, 270]));
        assert_eq!(m.elapsed(), Some(Duration::from_secs(4)));
        timed(&mut m, &active(&[620, base + 290]), at(32));
        assert_eq!(m.joint(), Some(vec![300, 290]));
        assert_eq!(m.elapsed(), Some(Duration::from_secs(8)));
        reject(
            &mut m,
            (41, 124),
            active(&[700, 700]).to_string().as_bytes(),
        );
    }
}

#[test]
fn missing_or_nonmonotonic_times_preserve_counts_without_reporting_a_rate() {
    let origin = Instant::now();
    let at = |s| origin + Duration::from_secs(s);
    for time in [None, Some(at(0)), Some(at(2))] {
        let mut m = burst();
        timed(&mut m, &active(&[1, 1]), at(1));
        timed(&mut m, &active(&[270, 270]), at(2));
        assert_eq!(m.elapsed(), Some(Duration::from_secs(1)));
        m.observe(WORKER, active(&[300, 300]).to_string().as_bytes(), time)
            .unwrap();
        timed(&mut m, &active(&[500, 500]), at(4));
        assert_eq!(m.joint(), Some(vec![499, 499]));
        assert_eq!(m.elapsed(), None);
    }
}

#[test]
fn constructor_checks_bounds() {
    for slots in [0, 1, 17] {
        assert!(Monitor::new(slots, WINDOW, WORKER).is_none());
    }
    for window in [OUTPUT, quip_types::FULL_CONTEXT_TOKENS + 1] {
        assert!(Monitor::new(2, window, WORKER).is_none());
    }
    for worker in [(0, 123), (41, 0)] {
        assert!(Monitor::new(2, WINDOW, worker).is_none());
    }
    assert!(Monitor::new(16, quip_types::FULL_CONTEXT_TOKENS, WORKER).is_some());
}

#[test]
fn counts_only_after_every_slot_joins_and_preserves_proof_on_completion() {
    let mut m = Monitor::new(3, WINDOW, WORKER).unwrap();
    let mut waiting = active(&[0, 0, 0]);
    waiting[2]["is_processing"] = json!(false);
    waiting[2]["id_task"] = json!(-1);
    waiting[2]["next_token"] = Value::Null;
    sample(&mut m, &waiting);
    assert!(!m.first_decoding());
    sample(&mut m, &active(&[120, 5, 0]));
    assert!(m.first_decoding());
    sample(&mut m, &active(&[140, 30, 1]));
    sample(&mut m, &active(&[409, 299, 256]));
    assert_eq!(m.joint(), None);
    sample(&mut m, &active(&[410, 300, 257]));
    assert_eq!(m.joint(), Some(vec![270, 270, 256]));
    sample(&mut m, &active(&[OUTPUT, 380, 301]));
    assert!(!m.first_decoding());
    for row in waiting.as_array_mut().unwrap() {
        row["is_processing"] = json!(false);
    }
    sample(&mut m, &waiting);
    assert_eq!(m.joint(), Some(vec![OUTPUT - 140, 350, 300]));
}

#[test]
fn gaps_restart_the_interval_and_never_sum_progress_across_intervals() {
    for next in [
        None,
        Some(json!([])),
        Some(json!([{}])),
        Some(json!([{"n_decoded": null}])),
    ] {
        let mut m = burst();
        sample(&mut m, &active(&[1, 1]));
        sample(&mut m, &active(&[200, 200]));
        let mut gap = active(&[201, 201]);
        if let Some(token) = next {
            gap[0]["next_token"] = token;
        } else {
            gap[0].as_object_mut().unwrap().remove("next_token");
        }
        sample(&mut m, &gap);
        assert!(!m.first_decoding());
        sample(&mut m, &active(&[251, 251]));
        sample(&mut m, &active(&[450, 450]));
        assert_eq!(m.joint(), None);
        sample(&mut m, &active(&[507, 507]));
        assert_eq!(m.joint(), Some(vec![256, 256]));
    }
}

#[test]
fn alternating_bursts_do_not_count_as_joint_decode() {
    let mut m = burst();
    for counts in [[1, 1], [300, 1], [300, 300], [555, 555]] {
        sample(&mut m, &active(&counts));
        assert_eq!(m.joint(), None);
    }
    sample(&mut m, &active(&[556, 556]));
    assert_eq!(m.joint(), Some(vec![256, 256]));
    sample(&mut m, &active(&[556, 610]));
    assert_eq!(m.joint(), Some(vec![256, 256]));
}

#[test]
fn sequential_tasks_and_a_paused_slot_do_not_qualify() {
    let mut m = burst();
    let mut first = active(&[1, 1]);
    first[1]["is_processing"] = json!(false);
    sample(&mut m, &first);
    sample(&mut m, &active(&[500, 1]));
    sample(&mut m, &active(&[500, 500]));
    let mut last = active(&[OUTPUT, OUTPUT]);
    last[0]["is_processing"] = json!(false);
    sample(&mut m, &last);
    assert_eq!(m.joint(), None);
    reject(
        &mut m,
        WORKER,
        active(&[OUTPUT, OUTPUT]).to_string().as_bytes(),
    );
}

#[test]
fn worker_and_task_changes_revoke_proof() {
    let qualified = || {
        let mut m = burst();
        sample(&mut m, &active(&[1, 2]));
        sample(&mut m, &active(&[300, 301]));
        assert!(m.joint().is_some());
        m
    };
    for worker in [(42, 123), (41, 124)] {
        reject(
            &mut qualified(),
            worker,
            active(&[310, 315]).to_string().as_bytes(),
        );
    }
    for (left, right) in [(80, 80), (81, 80), (82, 81)] {
        let mut changed = active(&[310, 315]);
        changed[0]["id_task"] = json!(left);
        changed[1]["id_task"] = json!(right);
        reject(&mut qualified(), WORKER, changed.to_string().as_bytes());
    }
    let mut gap = active(&[301, 305]);
    gap[0]["next_token"] = json!([]);
    let mut m = qualified();
    sample(&mut m, &gap);
    reject(&mut m, WORKER, active(&[299, 305]).to_string().as_bytes());
}

#[test]
fn invalid_types_shapes_and_duplicate_fields_are_rejected() {
    let bytes = active(&[1, 2]).to_string();
    for (field, value) in [
        ("id", json!(1)),
        ("id", json!(false)),
        ("n_ctx", json!(WINDOW - 1)),
        ("id_task", json!(81)),
        ("id_task", Value::Null),
        ("id_task", json!(-1)),
        ("is_processing", json!("false")),
        ("is_processing", json!(-1)),
        ("is_processing", json!(0.0)),
        ("next_token", Value::Null),
        ("next_token", json!([{}, {}])),
        ("next_token", json!([[]])),
        ("next_token", json!([{"n_decoded": OUTPUT+1}])),
        ("next_token", json!([{"n_decoded": -1}])),
        ("next_token", json!([{"n_decoded": 0.5}])),
        ("next_token", json!([{"n_decoded": true}])),
    ] {
        let mut rows = active(&[1, 2]);
        rows[0][field] = value;
        reject(&mut burst(), WORKER, rows.to_string().as_bytes());
    }
    for key in [
        "id",
        "n_ctx",
        "is_processing",
        "id_task",
        "next_token",
        "n_decoded",
    ] {
        let name = format!(r#""{key}":"#);
        let duplicate = bytes.replacen(&name, &format!("{name}null,{name}"), 1);
        reject(&mut burst(), WORKER, duplicate.as_bytes());
    }
    let mut reversed = active(&[1, 2]);
    reversed.as_array_mut().unwrap().reverse();
    for rows in [reversed, active(&[1]), active(&[1, 2, 3]), json!({})] {
        reject(&mut burst(), WORKER, rows.to_string().as_bytes());
    }
    let mut oversized = bytes.into_bytes();
    oversized.resize(4 * 1024 * 1024 + 1, b' ');
    reject(&mut burst(), WORKER, &oversized);
}
