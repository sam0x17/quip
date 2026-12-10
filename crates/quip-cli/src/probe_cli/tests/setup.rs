//! Setup's probe after activation and its pin offer.

use super::unpin::{Removal, context_pin, installed};
use super::*;
use crate::capacity_view::{
    Parts, Pins,
    tests::{mac_target, receipt, view},
};
use crate::probe_cli::setup::{
    SetupCapacity, SetupProbe, measure_after_setup, offer_unpin, setup_offer,
};

fn unmeasured() -> CapacityView {
    view(mac_target(true), ReceiptLookup::Missing, Parts::default())
}

fn measured() -> CapacityView {
    let target = mac_target(true);
    let lookup = ReceiptLookup::Matched(receipt(&target, 589_824));
    view(target, lookup, Parts::default())
}

struct Setup {
    capacity: SetupCapacity,
    lines: Vec<String>,
    sent: Vec<CapacityCommand>,
    connected: bool,
}

/// Run setup's capacity step for `view` against `replies`, with `presses`
/// interrupts and output in `mode`.
async fn after_activation(
    view: Option<&CapacityView>,
    inhibited: bool,
    choice: SetupProbe,
    replies: Vec<std::result::Result<CapacityStatus, Refused>>,
    presses: u32,
) -> Setup {
    let sent = Arc::new(Mutex::new(Vec::new()));
    let connected = Arc::new(Mutex::new(false));
    let buffer = Buffer::default();
    let mut output = Output::to(Mode::Lines, Box::new(buffer.clone()));
    let daemon = Daemon {
        replies: replies.into(),
        sent: sent.clone(),
    };
    let capacity = measure_after_setup(
        || {
            *connected.lock().unwrap() = true;
            async move { Ok(daemon) }
        },
        view,
        inhibited,
        choice,
        &mut output,
        FakeClock::default(),
        Presses(presses),
    )
    .await
    .unwrap();
    let sent = sent.lock().unwrap().clone();
    let connected = *connected.lock().unwrap();
    Setup {
        capacity,
        lines: buffer.lines(),
        sent,
        connected,
    }
}

fn setup_start() -> CapacityCommand {
    CapacityCommand::Start(CapacityProbeRequest {
        scope: CapacityScope::Full,
        start: CapacityStart::Idle,
        dry_run: false,
        wait_seconds: None,
        include_offload: false,
        trigger: CapacityTrigger::Setup,
    })
}

/// Without a measurement setup starts a full probe once the engine is idle,
/// marked as setup's, and follows it to the applied ceiling.
#[tokio::test]
async fn setup_probes_after_activation_and_follows_the_run() {
    let unmeasured = unmeasured();
    let replies = vec![
        Ok(status(None)),
        Ok(status(Some(run(CapacityPhase::Pending, None)))),
        Ok(ended(CapacityPhase::Applied, "validated 589,824 tokens")),
    ];
    let setup = after_activation(Some(&unmeasured), false, SetupProbe::default(), replies, 0).await;
    assert_eq!(setup.capacity, SetupCapacity::Ended);
    assert_eq!(
        setup.sent,
        [
            CapacityCommand::Status,
            setup_start(),
            CapacityCommand::Status
        ]
    );
    assert!(
        setup
            .lines
            .iter()
            .any(|line| line.starts_with("probe: Context ceiling: 589,824 tokens")),
        "{:?}",
        setup.lines
    );
    assert!(
        !setup.lines.iter().any(|line| line.contains("Quip keeps")),
        "{:?}",
        setup.lines
    );
}

/// An identical rerun finds the measurement and sends nothing, so the daemon
/// setup kept keeps running unchanged; `--reprobe` measures anyway.
#[tokio::test]
async fn a_matching_measurement_runs_no_probe_unless_reprobe_asks() {
    let measured = measured();
    let setup =
        after_activation(Some(&measured), false, SetupProbe::default(), Vec::new(), 0).await;
    assert_eq!(setup.capacity, SetupCapacity::Measured);
    assert!(!setup.connected);
    assert!(setup.sent.is_empty());
    assert_eq!(
        setup.lines,
        [
            "Context: 589,824 tokens (measured 2026-12-09, probe v1). Run `quip probe` to measure again."
        ]
    );

    let replies = vec![
        Ok(status(None)),
        Ok(status(Some(run(CapacityPhase::Pending, None)))),
        Ok(ended(CapacityPhase::Applied, "validated 589,824 tokens")),
    ];
    let reprobe = SetupProbe {
        reprobe: true,
        ..SetupProbe::default()
    };
    let setup = after_activation(Some(&measured), false, reprobe, replies, 0).await;
    assert_eq!(setup.capacity, SetupCapacity::Ended);
    assert_eq!(setup.sent[1], setup_start());
}

/// `--skip-probe` reaches no daemon and says which limit applies until a
/// probe runs.
#[tokio::test]
async fn skip_probe_names_the_conservative_limit_and_the_command() {
    let unmeasured = unmeasured();
    let skip = SetupProbe {
        skip: true,
        ..SetupProbe::default()
    };
    let setup = after_activation(Some(&unmeasured), false, skip, Vec::new(), 0).await;
    assert_eq!(setup.capacity, SetupCapacity::Skipped);
    assert!(!setup.connected);
    assert_eq!(
        setup.lines,
        [
            "Skipped the capacity probe. Quip uses 262,144 tokens (conservative default; not \
             measured) until this hardware is measured; run `quip probe` to measure it."
        ]
    );
}

/// With the engine stopped by `quip engine stop`, setup starts no probe;
/// its last line says how to start the engine and measure.
#[tokio::test]
async fn an_inhibited_engine_gets_no_probe() {
    let unmeasured = unmeasured();
    let setup = after_activation(
        Some(&unmeasured),
        true,
        SetupProbe::default(),
        Vec::new(),
        0,
    )
    .await;
    assert_eq!(setup.capacity, SetupCapacity::Inhibited);
    assert!(!setup.connected);
    assert!(setup.lines.is_empty(), "{:?}", setup.lines);
}

/// Ctrl-C cancels the probe alone: setup ends normally with the
/// conservative limit and the command that measures later.
#[tokio::test]
async fn ctrl_c_cancels_only_the_probe_and_keeps_the_fallback() {
    let unmeasured = unmeasured();
    let replies = vec![
        Ok(status(None)),
        Ok(status(Some(run(CapacityPhase::Pending, None)))),
        Ok(status(Some(run(CapacityPhase::Restoring, None)))),
        Ok(ended(CapacityPhase::Cancelled, "cancelled")),
    ];
    let setup = after_activation(Some(&unmeasured), false, SetupProbe::default(), replies, 1).await;
    assert_eq!(setup.capacity, SetupCapacity::Ended);
    assert_eq!(
        setup.sent[2..],
        [CapacityCommand::Cancel, CapacityCommand::Status]
    );
    assert_eq!(
        setup.lines[setup.lines.len() - 2..],
        [
            "probe: The probe was cancelled: cancelled.",
            "Quip keeps 262,144 tokens (conservative automatic limit; not measured on this host) \
             until this hardware is measured; run `quip probe` to measure it."
        ]
    );
}

/// A probe the daemon refuses, or a daemon setup cannot reach, leaves
/// setup successful with the command to run later.
#[tokio::test]
async fn a_refused_probe_leaves_setup_successful() {
    let unmeasured = unmeasured();
    let replies = vec![
        Ok(status(None)),
        Err(Refused {
            code: ErrorCode::Conflict,
            message: "the engine is not managed".into(),
        }),
    ];
    let setup = after_activation(Some(&unmeasured), false, SetupProbe::default(), replies, 0).await;
    assert_eq!(setup.capacity, SetupCapacity::NotRun);
    assert_eq!(
        setup.lines,
        [
            "The capacity probe did not run: the engine is not managed. Quip uses 262,144 \
             tokens (conservative default; not measured) until this hardware is measured; run \
             `quip probe` to measure it."
        ]
    );
}

fn llama_view(lookup: ReceiptLookup) -> CapacityView {
    let mut target = mac_target(true);
    target.profile.backend = "llama.cpp".into();
    view(target, lookup, Parts::default())
}

fn matched(tokens: u64) -> ReceiptLookup {
    ReceiptLookup::Matched(receipt(&mac_target(true), tokens))
}

/// Setup offers only once a measurement applies: an earlier setup's
/// llama.cpp context, and a Mac's `instances = 1` when more are recommended.
#[test]
fn setup_offers_historical_pins_once_a_measurement_applies() {
    let lines = |pins: Vec<HistoricalPin>| -> Vec<String> {
        pins.into_iter().map(|pin| pin.line).collect()
    };
    assert_eq!(
        lines(setup_offer(
            &llama(Some(32_768)),
            &llama_view(matched(184_320))
        )),
        ["context_tokens = 32768"]
    );
    assert_eq!(
        lines(setup_offer(
            &llama(Some(184_320)),
            &llama_view(matched(184_320))
        )),
        ["context_tokens = 184320"]
    );
    assert!(setup_offer(&llama(Some(32_768)), &llama_view(ReceiptLookup::Missing)).is_empty());
    assert!(setup_offer(&llama(Some(65_536)), &llama_view(matched(184_320))).is_empty());

    let mac = |recommended| {
        let mut view = measured();
        view.pins = Pins {
            instances: Some(1),
            ..Pins::default()
        };
        view.recommended_instances = recommended;
        view
    };
    assert!(setup_offer(&omlx(Some(1)), &mac(Some(1))).is_empty());
    assert!(setup_offer(&omlx(Some(1)), &mac(None)).is_empty());
    assert_eq!(
        lines(setup_offer(&omlx(Some(1)), &mac(Some(2)))),
        ["instances = 1"]
    );
}

/// Setup's offer: without a terminal it prints the command; at one, a yes
/// removes the pins through the settings transaction.
#[tokio::test]
async fn setup_offers_unpin_at_a_terminal_and_prints_the_command_otherwise() {
    let (_root, paths) = installed(llama(Some(32_768)));
    let pins = historical_pins(&llama(Some(32_768)), &ReceiptLookup::Missing);
    let offer = |terminal: bool, answer: bool| {
        let paths = paths.clone();
        let pins = pins.clone();
        async move {
            let mut out = Buffer::default();
            let mut removal = Removal {
                busy: 0,
                applied: Vec::new(),
            };
            offer_unpin(
                &paths,
                &pins,
                &mut out,
                terminal,
                &mut |_: &str| Ok(answer),
                &mut removal,
                &mut FakeClock::default(),
            )
            .await
            .unwrap();
            (out.lines(), removal.applied)
        }
    };
    let (out, applied) = offer(false, true).await;
    assert!(applied.is_empty());
    assert_eq!(
        out,
        [
            "Your settings keep values an earlier setup wrote, so the measurement cannot choose \
             them:",
            "  context_tokens = 32768 (an earlier setup's default)",
            "Run `quip probe --unpin` to remove them.",
        ]
    );
    let (out, applied) = offer(true, false).await;
    assert!(applied.is_empty());
    assert_eq!(
        out.last().unwrap(),
        "Kept. Run `quip probe --unpin` to remove them later."
    );
    let (out, applied) = offer(true, true).await;
    assert_eq!(applied.len(), 1);
    assert_eq!(context_pin(&applied[0]), None);
    assert_eq!(
        out.last().unwrap(),
        "Removed. The daemon applied the settings; run `quip probe` to measure."
    );
}
