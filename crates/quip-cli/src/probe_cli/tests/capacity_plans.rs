//! Exercise the CLI with an isolated list of measurements and a scripted daemon.

use super::*;
use crate::probe_cli::plans;
use quip_runtime::capacity::MacPlans;

fn measured() -> MacPlans {
    MacPlans {
        model: "model".into(),
        stamp: SettingsStamp {
            revision: 42,
            digest: "stamp".into(),
        },
        saved: None,
        automatic: 524_288,
        fixed: Some((2, 65_536)),
    }
}

fn request(args: &[&str], plans: MacPlans) -> Result<CapacityCommand> {
    let argv = ["quip", "capacity", "use"]
        .into_iter()
        .chain(args.iter().copied());
    let Some(crate::Action::Capacity {
        command: plans::Command::Use(args),
    }) = crate::Arguments::try_parse_from(argv)?.command
    else {
        panic!("expected capacity use");
    };
    args.request(plans)
}

#[test]
fn listing_distinguishes_saved_from_verified_without_exposing_the_stamp() {
    assert!(matches!(
        crate::Arguments::try_parse_from(["quip", "capacity", "plans", "--json"])
            .unwrap()
            .command,
        Some(crate::Action::Capacity {
            command: plans::Command::Plans { json: true }
        })
    ));
    let mut available = measured();
    available.saved = Some((4, 32_768));
    let text = plans::listing(&available, false);
    assert!(text.contains("saved 4x32768 (no matching measurement)"));
    assert!(text.contains("automatic  524,288 tokens"));
    assert!(text.contains("2x65536  2 concurrent requests, 65,536 tokens each"));
    let json = plans::listing(&available, true);
    assert!(!json.contains("stamp"));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&json).unwrap(),
        serde_json::json!({
            "model": "model",
            "saved": "4x32768",
            "saved_verified": false,
            "plans": [
                {"id": "automatic", "window_tokens": 524288},
                {"id": "2x65536", "sequences": 2, "window_tokens": 65536},
            ],
        })
    );
    available.fixed = None;
    assert!(plans::listing(&available, false).contains("No fixed plan"));
    assert!(request(&["2x65536"], available).is_err());
}

#[test]
fn exact_selection_binds_the_settings_model_and_wait_policy() {
    assert_eq!(
        request(&["2x65536"], measured()).unwrap(),
        CapacityCommand::ApplyPlan {
            revision: 42,
            digest: "stamp".into(),
            model: "model".into(),
            rows: Some((2, 65_536)),
            start: CapacityStart::TurnBoundary,
            wait_seconds: None,
        }
    );
    let mut stale = measured();
    stale.saved = Some((4, 32_768));
    assert_eq!(
        request(
            &["automatic", "--wait", "2m", "--at-request-boundary"],
            stale
        )
        .unwrap(),
        CapacityCommand::ApplyPlan {
            revision: 42,
            digest: "stamp".into(),
            model: "model".into(),
            rows: None,
            start: CapacityStart::RequestBoundary,
            wait_seconds: Some(120),
        }
    );
    for args in [
        &[][..],
        &["automatic"],
        &["auto"],
        &["2x065536"],
        &["02x65536"],
        &["4x65536"],
        &["2x131072"],
        &["2x65536", "--wait", "0"],
        &["2x65536", "--wait", "61m"],
        &["2x65536", "--probe"],
    ] {
        assert!(request(args, measured()).is_err(), "{args:?}");
    }
}

async fn apply(
    replies: Vec<std::result::Result<CapacityStatus, Refused>>,
    presses: u32,
) -> Followed<Result<()>> {
    let mut client = Daemon {
        replies: replies.into(),
        sent: Default::default(),
    };
    let buffer = Buffer::default();
    let result = plans::apply(
        request(&["2x65536"], measured()).unwrap(),
        &mut client,
        &mut Output::to(Mode::Lines, Box::new(buffer.clone())),
        FakeClock::default(),
        Presses(presses),
    )
    .await;
    assert!(client.replies.is_empty());
    let sent = client.sent.lock().unwrap().clone();
    Followed {
        result,
        lines: buffer.lines(),
        sent,
    }
}

#[tokio::test]
async fn changes_follow_only_the_acknowledged_run() {
    let accepted = || Ok(status(Some(run(CapacityPhase::Pending, None))));
    let change = request(&["2x65536"], measured()).unwrap();
    let applied = apply(
        vec![accepted(), Ok(ended(CapacityPhase::Applied, "done"))],
        0,
    )
    .await;
    applied.result.unwrap();
    assert_eq!(applied.sent, [change.clone(), CapacityCommand::Status]);
    assert!(applied.lines[0].contains("Changing capacity plan to 2x65536"));
    assert!(applied.lines.last().unwrap().ends_with("Applied 2x65536."));
    let mut stopped = ended(CapacityPhase::Applied, "saved");
    stopped.run.as_mut().unwrap().applies_at_next_start = true;
    let saved = apply(vec![Ok(stopped)], 0).await;
    saved.result.unwrap();
    assert!(saved.lines.last().unwrap().contains("Saved 2x65536"));
    assert!(saved.lines.last().unwrap().contains("quip engine start"));
    let mut other = ended(CapacityPhase::Applied, "another change");
    other.run.as_mut().unwrap().run_id = "r2".into();
    assert!(apply(vec![accepted(), Ok(other)], 0).await.result.is_err());
    for code in [
        ErrorCode::Busy,
        ErrorCode::InvalidRequest,
        ErrorCode::Conflict,
    ] {
        let refused = apply(
            vec![Err(Refused {
                code,
                message: "refused".into(),
            })],
            0,
        )
        .await;
        assert!(refused.result.is_err());
        assert_eq!(refused.sent.as_slice(), std::slice::from_ref(&change));
    }
}

#[tokio::test]
async fn interrupt_targets_the_change_and_only_applied_counts_as_success() {
    let pending = || Ok(status(Some(run(CapacityPhase::Pending, None))));
    let cancelled = apply(
        vec![
            pending(),
            pending(),
            Ok(ended(CapacityPhase::Cancelled, "cancelled")),
        ],
        1,
    )
    .await;
    assert_eq!(
        cancelled.sent,
        [
            request(&["2x65536"], measured()).unwrap(),
            CapacityCommand::CancelObserved {
                run_id: "r1".into()
            },
            CapacityCommand::Status,
        ]
    );
    for (result, code) in [
        (cancelled.result, 4),
        (
            apply(vec![Ok(ended(CapacityPhase::Deferred, "busy"))], 0)
                .await
                .result,
            3,
        ),
        (
            apply(vec![Ok(ended(CapacityPhase::Proposed, "proposal"))], 0)
                .await
                .result,
            1,
        ),
    ] {
        assert_eq!(
            result.unwrap_err().downcast_ref::<ProbeExit>().unwrap().0,
            code
        );
    }
}
