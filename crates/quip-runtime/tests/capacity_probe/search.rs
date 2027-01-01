//! The Mac search through the probe controller against the fake oMLX
//! server: the oMLX oracle sizes and sends every prompt, the fake's memory
//! guard refuses what it estimates too large, and a sampler reads the
//! footprint the admitted requests imply.

use crate::{
    fake_omlx::{FakeOmlx, GIB, GuardPoint, RowCase, RowCheck, Script, TextDeltas},
    recall::{oracle, spec},
};
use quip_runtime::{
    capacity::{
        CapacityProfile, CapacityReceipt, CapacityTarget, HostFact, InstancePolicy, ProbePhase,
        ProbeStepKind, ProbeStepOutcome, ReceiptLookup, fingerprint,
        host::mac::ProcessFootprint,
        plan::QWEN4_MAC_INSTANCE_ESTIMATE,
        probe::{
            Clock, EngineSpec, MacMeasurement, MacProbeInputs, MacSample, ManualClock, OracleError,
            ProbeCancel, ProbeController, ProbeEngines, ProbeHost, ProbeMode, ProbeOutcome,
            ProbeRequest, ProbeSampler, ProbeTrigger, ProductionError, RecallSession, Sampler,
            StartedEngine, Watched,
            contract::MAC_SWAP_GROWTH_BYTES,
            mac_probe_budget,
            sample::Neighbor,
            search::{step_down, step_up},
        },
        read_receipt, read_report,
    },
    engine::omlx::OmlxOracle,
};
use std::{path::Path, sync::Arc, time::Duration};

const MIB: u64 = 1 << 20;
const MEMORY: u64 = 128 * GIB;
/// Exceed this host's usable budget while keeping the reading physically
/// possible. A peak many times larger than RAM predicts no retry at all.
const OVERRUN: u64 = 96 * GIB;
const UNLOADED: u64 = 256 * MIB;
/// The engine's real cost per prompt token, which the calibrations
/// measure.
const BYTES_PER_TOKEN: u64 = 64 * 1024;
const MODEL_LIMIT: u64 = 1_048_576;

/// Probe oMLX engines that are the fake server: a stop unloads its model.
struct Engines {
    server: FakeOmlx,
    rows: Option<(u8, u64)>,
    row_case: Option<RowCase>,
}

impl ProbeEngines for Engines {
    type Session = RecallSession<OmlxOracle>;

    fn planned_rows(&self) -> Option<(u8, u64)> {
        self.rows
    }

    fn row_client(&self) -> Option<(OmlxOracle, quip_runtime::capacity::probe::RecallSpec)> {
        use quip_runtime::capacity::probe::{
            SIZING_WINDOW_TOKENS, search::VALIDATION_MARGIN_TOKENS,
        };
        // Arm after warmup. The first short row identifies the mixed
        // batch regardless of dispatch or completion order.
        self.server.with(|s| {
            s.row_check = Some(RowCheck {
                case: self.row_case,
                ..Default::default()
            });
            if let Some(RowCase::Reply(window, shape)) = self.row_case {
                let target = window - VALIDATION_MARGIN_TOKENS;
                s.next_reply = Some((target - SIZING_WINDOW_TOKENS..=target, shape));
            }
        });
        Some((oracle(&self.server), spec(false)))
    }

    async fn start(
        &mut self,
        start: EngineSpec,
    ) -> Result<StartedEngine<RecallSession<OmlxOracle>>, OracleError> {
        let mut client = oracle(&self.server);
        if let Some(rows) = start.mac_rows {
            assert_eq!(self.rows, Some((rows, start.context_tokens)));
            client = client.with_row_guard(96 * GIB);
            self.server.with(|s| {
                s.rows = rows;
                // The second process can have its own dynamic guard ceiling.
                let mut ceiling = Some(86 * GIB);
                match self.row_case {
                    Some(RowCase::Guard(limit)) => ceiling = limit,
                    Some(RowCase::GuardOnce(point, nth, limit)) => {
                        s.guard_once = Some((point, nth, limit));
                    }
                    _ => {}
                }
                s.reported_ceiling = Some(serde_json::json!(ceiling));
            });
        }
        Ok(StartedEngine {
            session: RecallSession::new(client, spec(false)),
            identity: None,
            processes: Watched {
                engine: Some(std::process::id()),
                worker: None,
            },
        })
    }

    async fn stop(&mut self) {
        self.server.with(|script| script.loaded = false);
    }
}

#[derive(Clone, Copy, Debug)]
enum Warmup {
    MissingBaseline,
    MissingFinalFootprint,
    Swap(u64),
    Neighbor,
}

/// The host at 85% free with a footprint of the fake's resident memory
/// plus 64 KiB for each token of an admitted request, which the first
/// sample after it catches.
struct Footprints {
    server: FakeOmlx,
    clock: Arc<ManualClock>,
    seen: usize,
    lifetime: u64,
    /// Requests above this many tokens use more than any budget.
    runaway_above: Option<u64>,
    per_token_above_calibration: u64,
    warmup: Option<Warmup>,
}

impl Sampler for Footprints {
    type Sample = MacSample;

    fn interval(&self) -> Duration {
        // For these cases sample exactly the start and end of the dedicated
        // load. The step always takes a final reading when the request ends.
        if self.warmup.is_some() && self.server.with(|s| s.rows > 0 && s.row_check.is_none()) {
            return Duration::from_secs(3600);
        }
        Duration::from_millis(1)
    }

    fn sample(&mut self) -> MacSample {
        self.clock.advance(Duration::from_millis(250));
        let (loaded, resident, admitted, wrong_process) = self.server.with(|script| {
            (
                script.loaded,
                script.resident_bytes,
                script.admitted[self.seen.min(script.admitted.len())..].to_vec(),
                script
                    .row_check
                    .as_ref()
                    .is_some_and(|check| matches!(check.case, Some(RowCase::WrongProcess))),
            )
        });
        self.seen += admitted.len();
        let base = if loaded { resident } else { UNLOADED };
        let peak = admitted
            .iter()
            .map(|prompt| match self.runaway_above {
                Some(above) if *prompt > above => OVERRUN,
                _ if *prompt > 131_072 => resident + self.per_token_above_calibration * prompt,
                _ => resident + BYTES_PER_TOKEN * prompt,
            })
            .max()
            .unwrap_or(base);
        self.lifetime = self.lifetime.max(peak);
        let mut sample = MacSample {
            at: self.clock.now(),
            free_percent: Some(85),
            swap_used_bytes: Some(0),
            // Keep all row samples internally consistent even for the wrong PID.
            engine: Some(std::process::id() + u32::from(wrong_process)),
            footprint: Some(ProcessFootprint {
                current_bytes: peak,
                lifetime_max_bytes: Some(self.lifetime),
            }),
            neighbor: Neighbor::Absent,
        };
        if let Some(case) = self.warmup {
            // The ordinary engine tolerates a single missed swap reading.
            if self.seen == 1 && !admitted.is_empty() {
                sample.swap_used_bytes = None;
            }
            self.server.with(|s| {
                if s.rows == 0 {
                    return;
                }
                match (case, s.row_check.is_some()) {
                    (Warmup::MissingBaseline, false) if !loaded => sample.swap_used_bytes = None,
                    (Warmup::MissingFinalFootprint, false) if loaded => sample.footprint = None,
                    (Warmup::Swap(total), checking) if loaded => {
                        sample.swap_used_bytes = Some(if checking { total } else { total / 2 });
                    }
                    (Warmup::Neighbor, true) => {
                        sample.neighbor = Neighbor::Running {
                            loaded_models: 1,
                            loading_models: 0,
                            requests: 0,
                        };
                    }
                    _ => {}
                }
            });
        }
        sample
    }
}

impl ProbeSampler for Footprints {
    fn watch(&mut self, _: Watched) {
        // The row launch reuses the fake's PID, but a new engine has
        // its own lifetime peak, independent of the ordinary validation.
        self.lifetime = UNLOADED;
    }
}

#[derive(Default)]
struct Production {
    launches: u32,
    /// Dispatch is closed from the drain until it reopens.
    closed: bool,
}

impl ProbeHost for Production {
    async fn drained(&mut self) {
        self.closed = true;
    }

    async fn stop_production(&mut self) -> Result<(), ProductionError> {
        Ok(())
    }

    async fn launch_production(&mut self) -> Result<(), String> {
        self.launches += 1;
        Ok(())
    }

    async fn reopen(&mut self) {
        self.closed = false;
    }
}

fn target() -> CapacityTarget {
    let facts = [HostFact::new("os", "macos")];
    CapacityTarget {
        profile: CapacityProfile {
            host: fingerprint(&facts),
            backend: "omlx".into(),
            backend_revision: "0.8.5 0123456789abcdef preset:01234567".into(),
            model: "qwen4-abliterated".into(),
            weights: "fixture/qwen4@0123".into(),
            instances: 1,
            ple_ssd_offload: false,
        },
        configured: MODEL_LIMIT,
        model_limit: Some(MODEL_LIMIT),
        automatic: true,
        fallback: MODEL_LIMIT,
        instances: InstancePolicy::Automatic { max: 1 },
        allow_partial_offload: false,
        gpus: Default::default(),
    }
}

struct Probed {
    outcome: ProbeOutcome,
    admitted: Vec<u64>,
    row_check: Option<RowCheck>,
    peak_active_rows: u8,
    receipt: Option<CapacityReceipt>,
    validations: Vec<(Option<u64>, ProbeStepOutcome)>,
}

enum Check {
    Sizing(ProbeTrigger),
    Rows((u8, u64), Option<RowCase>),
    Warmup(Warmup),
}

/// Probe the fake server with 58 GiB resident and the guard's `limit`.
async fn probe(
    state: &Path,
    guard_bytes_per_token: u64,
    ceiling_bytes: u64,
    runaway_above: Option<u64>,
    per_token_above_calibration: u64,
    check: Check,
) -> Probed {
    let (trigger, rows, row_case, warmup) = match check {
        Check::Sizing(trigger) => (trigger, None, None, None),
        Check::Rows(rows, case) => (ProbeTrigger::Explicit, Some(rows), case, None),
        Check::Warmup(case) => (ProbeTrigger::Explicit, Some((2, 32_768)), None, Some(case)),
    };
    let server = FakeOmlx::start(Script {
        resident_bytes: 58 * GIB,
        guard_bytes_per_token,
        ceiling_bytes,
        margin_bytes: 3 * GIB,
        ..Script::default()
    })
    .await;
    let clock = Arc::new(ManualClock::at(Duration::from_secs(1)));
    let mut measurement = MacMeasurement::new(
        Engines {
            rows,
            row_case,
            server: server.clone(),
        },
        Footprints {
            server: server.clone(),
            clock: Arc::clone(&clock),
            seen: 0,
            lifetime: UNLOADED,
            runaway_above,
            per_token_above_calibration,
            warmup,
        },
        clock,
        MacProbeInputs {
            os_reserve_percent: 25,
            context_pin: None,
            memory_bytes: MEMORY,
            model_limit: MODEL_LIMIT,
            instances: InstancePolicy::Automatic { max: 1 },
            estimate: QWEN4_MAC_INSTANCE_ESTIMATE,
            include_offload: false,
        },
    );
    let mut controller = ProbeController::new(state, Production::default());
    let outcome = controller
        .run(
            ProbeRequest {
                run_id: quip_types::RunId::new().to_string(),
                trigger,
                mode: ProbeMode::Apply,
                wait: Duration::from_secs(5),
                target: target(),
                host_facts: vec![HostFact::new("os", "macos")],
                cancel: ProbeCancel::new(),
            },
            &mut measurement,
        )
        .await
        .unwrap();
    if let Some((n, _)) = rows
        && outcome.phase == ProbePhase::Applied
    {
        assert_eq!(server.with(|s| s.peak_active), n);
        assert!(server.with(|s| s.arrived_during_burst_store));
    }
    let row_check = server.with(|script| script.row_check.take());
    if rows.is_none() {
        assert!(row_check.is_none());
    }
    assert!(
        server.with(|s| s.next_reply.is_none()),
        "scripted reply was not sent"
    );
    assert!(
        server.with(|s| s.guard_once.is_none()),
        "scripted guard sample was never read: {row_case:?}"
    );
    assert_eq!(controller.host().launches, 1);
    assert!(!controller.host().closed);
    let receipt = match read_receipt(state, &target().profile) {
        ReceiptLookup::Matched(receipt) => Some(receipt),
        _ => None,
    };
    let validations = read_report(state, "omlx", "qwen4-abliterated")
        .unwrap()
        .map(|report| {
            report
                .steps
                .iter()
                .filter(|step| step.kind == ProbeStepKind::Validate)
                .map(|step| (step.context_tokens, step.outcome))
                .collect()
        })
        .unwrap_or_default();
    Probed {
        outcome,
        admitted: server.with(|script| script.admitted.clone()),
        row_check,
        peak_active_rows: server.with(|s| s.peak_active),
        receipt,
        validations,
    }
}

fn state() -> (tempfile::TempDir, std::path::PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let state = root.path().join("state with spaces");
    std::fs::create_dir(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();
    (root, state)
}

/// `(B - R) / s` rounded down to 4,096 tokens, with `R` 58 GiB.
fn predicted() -> u64 {
    let budget = mac_probe_budget(MEMORY, 85, UNLOADED).bytes;
    (budget - 58 * GIB) / BYTES_PER_TOKEN / 4_096 * 4_096
}

/// Every admitted request large enough to be a validation, as the context
/// it validated: a prompt 1,024 to 1,088 tokens under it.
fn validated(admitted: &[u64]) -> Vec<u64> {
    admitted
        .iter()
        .filter(|prompt| **prompt > 131_072)
        .map(|prompt| prompt.div_ceil(4_096) * 4_096)
        .collect()
}

#[tokio::test]
async fn a_guard_refusal_moves_the_validation_to_the_guards_own_ceiling() {
    let (_root, state) = state();
    // The guard estimates 80 KiB per token below a 96 GiB limit.
    let probed = probe(
        &state,
        80 * 1024,
        99 * GIB,
        None,
        BYTES_PER_TOKEN,
        Check::Sizing(ProbeTrigger::Automatic),
    )
    .await;
    assert_eq!(
        probed.outcome.phase,
        ProbePhase::Applied,
        "{:?}",
        probed.outcome
    );
    let first = predicted();
    assert_eq!(first, 581_632);
    // The guard's numbers, rounded to hundredths of a GiB in its message,
    // allow 0.97 x 38 GiB / 80 KiB, about 483,000 tokens.
    let derived = probed.validations[1].0.unwrap();
    assert!((475_136..=483_328).contains(&derived), "{derived}");
    assert_eq!(
        probed.validations,
        [
            (Some(first), ProbeStepOutcome::GuardRejected),
            (Some(derived), ProbeStepOutcome::Passed)
        ]
    );
    // Only the retry reached the model: the refused prompt never did.
    assert_eq!(validated(&probed.admitted), [derived]);
    let receipt = probed.receipt.unwrap();
    assert_eq!(receipt.context_tokens, derived);
    assert!(receipt.method.starts_with(&format!(
        "quip-probe v1 omlx resident k=1: validated {derived}"
    )));
}

#[tokio::test]
async fn a_contract_abort_steps_down_and_three_failures_keep_the_calibration() {
    let (_root, state) = state();
    // A guard that admits everything and a validation that runs away past
    // 550,000 tokens.
    let probed = probe(
        &state,
        1,
        1_000 * GIB,
        Some(550_000),
        BYTES_PER_TOKEN,
        Check::Sizing(ProbeTrigger::Automatic),
    )
    .await;
    assert_eq!(
        probed.outcome.phase,
        ProbePhase::Applied,
        "{:?}",
        probed.outcome
    );
    let budget = mac_probe_budget(MEMORY, 85, UNLOADED).bytes;
    let prompt = predicted() - quip_runtime::capacity::probe::search::VALIDATION_MARGIN_TOKENS;
    let lower = step_down(prompt * (budget - 58 * GIB) / (OVERRUN - 58 * GIB));
    assert!(lower < step_down(predicted()));
    assert_eq!(
        probed.validations,
        [
            (Some(predicted()), ProbeStepOutcome::ReserveShort),
            (Some(lower), ProbeStepOutcome::Passed)
        ]
    );
    assert_eq!(probed.receipt.unwrap().context_tokens, lower);

    // Everything above the calibrations runs away: three validations fail
    // and the 131,072-token calibration stands.
    let (_root, state) = self::state();
    let probed = probe(
        &state,
        1,
        1_000 * GIB,
        Some(131_072),
        BYTES_PER_TOKEN,
        Check::Sizing(ProbeTrigger::Automatic),
    )
    .await;
    assert_eq!(
        probed.outcome.phase,
        ProbePhase::Applied,
        "{:?}",
        probed.outcome
    );
    assert_eq!(probed.validations.len(), 3);
    assert!(
        probed
            .validations
            .iter()
            .all(|(_, outcome)| *outcome == ProbeStepOutcome::ReserveShort)
    );
    assert_eq!(probed.receipt.unwrap().context_tokens, 131_072);
}

#[tokio::test]
async fn explicit_sizing_closes_the_guard_gap_without_admitting_refused_prompts() {
    use ProbeStepOutcome::{GuardRejected, Passed};
    let (_root, state) = state();
    let probed = probe(
        &state,
        80 * 1024,
        99 * GIB,
        None,
        BYTES_PER_TOKEN,
        Check::Sizing(ProbeTrigger::Explicit),
    )
    .await;
    assert_eq!(probed.outcome.phase, ProbePhase::Applied);
    // 38 GiB available at 80 KiB per token. The conservative retry
    // fits, but the guard allows four more 4,096-token increments.
    assert_eq!(
        probed.validations,
        [
            (Some(predicted()), GuardRejected),
            (Some(479_232), Passed),
            (Some(528_384), GuardRejected),
            (Some(503_808), GuardRejected),
            (Some(491_520), Passed),
            (Some(495_616), Passed),
            (Some(499_712), GuardRejected),
        ]
    );
    assert_eq!(validated(&probed.admitted), [479_232, 491_520, 495_616]);
    assert_eq!(probed.receipt.unwrap().context_tokens, 495_616);
}

#[tokio::test]
async fn explicit_sizing_keeps_the_largest_pass_below_a_real_reserve_miss() {
    use ProbeStepOutcome::{Passed, ReserveShort};
    let (_root, state) = state();
    let probed = probe(
        &state,
        1,
        1_000 * GIB,
        Some(550_000),
        BYTES_PER_TOKEN,
        Check::Sizing(ProbeTrigger::Explicit),
    )
    .await;
    assert_eq!(probed.outcome.phase, ProbePhase::Applied);
    assert_eq!(
        probed.validations.first(),
        Some(&(Some(predicted()), ReserveShort))
    );
    assert!(probed.validations.contains(&(Some(552_960), ReserveShort)));
    assert!(probed.validations.contains(&(Some(548_864), Passed)));
    assert_eq!(probed.receipt.unwrap().context_tokens, 548_864);

    // If every real validation fails, the calibration is the only pass.
    let (_root, state) = self::state();
    let probed = probe(
        &state,
        1,
        1_000 * GIB,
        Some(131_072),
        BYTES_PER_TOKEN,
        Check::Sizing(ProbeTrigger::Explicit),
    )
    .await;
    assert_eq!(probed.outcome.phase, ProbePhase::Applied);
    assert!((4..=12).contains(&probed.validations.len()));
    assert!(
        probed
            .validations
            .iter()
            .all(|(_, outcome)| *outcome == ReserveShort)
    );
    assert_eq!(probed.receipt.unwrap().context_tokens, 131_072);
}

#[tokio::test]
async fn a_pass_well_inside_the_budget_steps_up_once() {
    let (_root, state) = state();
    // Deep requests cost half what the calibrations measured.
    let probed = probe(
        &state,
        1,
        1_000 * GIB,
        None,
        BYTES_PER_TOKEN / 2,
        Check::Sizing(ProbeTrigger::Explicit),
    )
    .await;
    assert_eq!(
        probed.outcome.phase,
        ProbePhase::Applied,
        "{:?}",
        probed.outcome
    );
    let up = step_up(predicted());
    assert_eq!(
        probed.validations,
        [
            (Some(predicted()), ProbeStepOutcome::Passed),
            (Some(up), ProbeStepOutcome::Passed)
        ]
    );
    assert_eq!(probed.receipt.unwrap().context_tokens, up);
    assert_eq!(validated(&probed.admitted), [predicted(), up]);
}

#[tokio::test]
async fn a_pinned_rows_probe_checks_overlap_and_keeps_ordinary_capacity_separate() {
    use quip_runtime::{
        ExecutionSettings, ManagedOmlxSettings, Settings, capacity::elastic::CapacityPlanSettings,
    };
    let (_root, state) = state();
    let probed = probe(
        &state,
        1,
        1_000 * GIB,
        None,
        BYTES_PER_TOKEN,
        Check::Rows((2, 32_768), None),
    )
    .await;
    assert_eq!(
        probed.outcome.phase,
        ProbePhase::Applied,
        "{:?}",
        probed.outcome
    );
    let receipt = probed.receipt.unwrap();
    assert!(receipt.context_tokens > 32_768);
    let report = read_report(&state, "omlx", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    assert_eq!(report.steps.last().unwrap().kind, ProbeStepKind::Validate);
    assert_eq!(
        report.conditions.omlx_final_ceiling_bytes,
        Some(1_000 * GIB)
    );
    assert_eq!(report.schema_version, 2);
    assert_eq!(report.decision.parallel, 1);
    let rows = serde_json::to_value(report.rows.as_deref().unwrap()).unwrap();
    assert_eq!(rows["kind"], "fixed");
    assert_eq!(rows["output_tokens"], 4096);
    assert_eq!(rows["guard_bytes"], 86 * GIB);
    assert_eq!(rows["staged_bytes"], 96 * GIB);
    assert_eq!(
        rows["budget_bytes"],
        mac_probe_budget(MEMORY, 85, UNLOADED).bytes
    );
    assert!(rows["budget_bytes"].as_u64().unwrap() < 96 * GIB);
    assert_eq!(rows["resident_bytes"], 58 * GIB);
    assert_eq!(rows["base_digest"], receipt.digest());
    assert!(rows.get("mixed").is_none());
    for (key, len) in [
        ("half", 1),
        ("full", 2),
        ("after_burst", 1),
        ("sequential", 1),
    ] {
        let requests = rows[key]["requests"].as_array().unwrap();
        assert_eq!(requests.len(), len);
        for request in requests {
            assert_eq!(request["window"], 32_768);
            assert_eq!(request["counted"], request["confirmed"]);
            assert!(
                request
                    .as_object()
                    .unwrap()
                    .values()
                    .all(|v| v.is_boolean() || v.is_u64())
            );
        }
    }
    assert_eq!(receipt.profile, target().profile);
    let lookup = ReceiptLookup::Matched(receipt);
    let mut settings = Settings {
        execution: ExecutionSettings::ManagedOmlx(ManagedOmlxSettings::new("/bin/python".into())),
        ..Settings::default()
    };
    assert!(
        target()
            .mac_rows(&settings, &state, &state, &lookup)
            .is_none()
    );
    settings.capacity.plan = Some(CapacityPlanSettings::rows(2, 32_768));
    let (count, checked) = target()
        .mac_rows(&settings, &state, &state, &lookup)
        .unwrap()
        .unwrap();
    assert_eq!(count, 2);
    assert_eq!(checked.context_tokens, 32_768);
    assert!(checked.profile.backend_revision.contains(" plan:"));
    settings.capacity.plan = Some(CapacityPlanSettings::rows(4, 32_768));
    assert!(
        target()
            .mac_rows(&settings, &state, &state, &lookup)
            .unwrap()
            .is_err()
    );
}

fn saved_rows(state: &Path) -> Vec<u8> {
    let mut records = std::fs::read_dir(state.join("capacity"))
        .unwrap()
        .map(Result::unwrap)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("rows-"));
    let bytes = std::fs::read(records.next().unwrap().path()).unwrap();
    assert!(records.next().is_none());
    bytes
}

#[tokio::test]
async fn a_failed_rows_write_preserves_the_previous_receipt_and_row_check() {
    failed_rows_write("settings.write.before_rename", false).await;
}

#[tokio::test]
async fn a_sync_failure_after_rows_rename_keeps_the_previous_check_active() {
    failed_rows_write("settings.write.after_rename", true).await;
}

async fn failed_rows_write(point: &'static str, renamed: bool) {
    use quip_types::fault::{Action, Errno, FaultPlan};
    let (_root, state) = state();
    let check = || {
        probe(
            &state,
            1,
            1_000 * GIB,
            None,
            BYTES_PER_TOKEN,
            Check::Rows((2, 32_768), None),
        )
    };
    let good = check().await;
    assert_eq!(good.outcome.phase, ProbePhase::Applied);
    let before = saved_rows(&state);
    let failure = FaultPlan::new()
        .at(
            &format!("{point}/rows-omlx-qwen4-abliterated-1.json"),
            Action::Error(Errno::Eio),
        )
        .scoped(state.join("capacity"))
        .install();
    let failed = check().await;
    assert_eq!(failure.hits(point), 1);
    assert_eq!(failed.outcome.phase, ProbePhase::Failed);
    assert!(failed.outcome.receipt.is_none());
    assert_eq!(failed.receipt, good.receipt);
    let slot = |index| state.join(format!("capacity/rows-omlx-qwen4-abliterated-{index}.json"));
    assert_eq!(std::fs::read(slot(0)).unwrap(), before);
    assert_eq!(slot(1).try_exists().unwrap(), renamed);
    let journal = quip_runtime::capacity::read_probe_run(&state)
        .unwrap()
        .unwrap();
    assert_eq!(journal.phase, ProbePhase::Failed);
    assert_eq!(journal.previous_receipt, good.receipt);
}

#[tokio::test]
async fn a_rows_recheck_requires_the_sampled_process_and_one_matching_model() {
    let (_root, state) = state();
    let probe = |case| {
        probe(
            &state,
            1,
            1_000 * GIB,
            None,
            BYTES_PER_TOKEN,
            Check::Rows((2, 32_768), case),
        )
    };
    let good = probe(None).await;
    assert_eq!(
        good.outcome.phase,
        ProbePhase::Applied,
        "{:?}",
        good.outcome
    );
    assert_eq!(good.row_check.unwrap().inventory_at, [0, 5]);
    let before = saved_rows(&state);

    for limit in [None, Some(0), Some(96 * GIB + 1)] {
        let failed = probe(Some(RowCase::Guard(limit))).await;
        assert_eq!(failed.outcome.phase, ProbePhase::Failed, "{limit:?}");
        assert!(failed.outcome.detail.unwrap().contains("memory guard"));
        assert!(failed.row_check.is_none());
        assert_eq!(failed.receipt, good.receipt);
        assert_eq!(saved_rows(&state), before);
    }

    // Two rows give one half-batch request, two full-batch requests
    // and two immediate refills. Only the end checks read the alias list.
    for (case, sent, inventory) in [
        (RowCase::WrongProcess, 0, vec![]),
        (RowCase::ReplacedAlias, 0, vec![0]),
        (RowCase::ChangedDiscovery, 1, vec![0]),
        (RowCase::ExtraAlias, 5, vec![0, 5]),
        (RowCase::DuplicateAlias, 5, vec![0, 5]),
    ] {
        let failed = probe(Some(case)).await;
        assert_eq!(
            failed.outcome.phase,
            ProbePhase::Failed,
            "{case:?} {:?}",
            failed.outcome
        );
        let check = failed.row_check.unwrap();
        assert_eq!(check.chats, sent, "{case:?}");
        assert_eq!(check.inventory_at, inventory, "{case:?}");
        assert_eq!(check.token_counts == 0, sent == 0, "{case:?}");
        assert_eq!(failed.receipt, good.receipt, "{case:?}");
        assert_eq!(saved_rows(&state), before, "{case:?}");
    }
}

async fn check_rows_inventory(case: fn(usize) -> RowCase) {
    let (_root, state) = state();
    let at = |read| {
        probe(
            &state,
            1,
            1_000 * GIB,
            None,
            BYTES_PER_TOKEN,
            Check::Rows((2, 32_768), Some(case(read))),
        )
    };
    // Two status reads around each model list, with five replies between
    // them. At the fourth read another row in the full batch may be busy.
    let good = at(4).await;
    assert_eq!(
        good.outcome.phase,
        ProbePhase::Applied,
        "{:?}",
        good.outcome
    );
    assert_eq!(good.row_check.unwrap().status_reads, 9);
    let before = saved_rows(&state);

    for (read, sent, inventory) in [
        (1, 0, vec![]),
        (2, 0, vec![0]),
        (8, 5, vec![0]),
        (9, 5, vec![0, 5]),
    ] {
        let failed = at(read).await;
        assert_eq!(failed.outcome.phase, ProbePhase::Failed, "read {read}");
        let check = failed.row_check.unwrap();
        assert_eq!(check.status_reads, read);
        assert_eq!(check.inventory_at, inventory);
        assert_eq!(check.chats, sent);
        assert_eq!(check.token_counts == 0, sent == 0);
        assert_eq!(failed.receipt, good.receipt);
        assert_eq!(saved_rows(&state), before);
    }
}

#[tokio::test]
async fn rows_inventory_rejects_active_requests_around_either_model_list() {
    check_rows_inventory(RowCase::ActiveAt).await;
}

#[tokio::test]
async fn rows_inventory_rejects_queued_requests_around_either_model_list() {
    check_rows_inventory(RowCase::QueuedAt).await;
}

async fn check_rows_warmup(case: Warmup) {
    let (_root, state) = state();
    let probe = |case| {
        probe(
            &state,
            1,
            1_000 * GIB,
            None,
            BYTES_PER_TOKEN,
            Check::Warmup(case),
        )
    };

    // Half the permitted growth during load and half at prompt sizing.
    // The ordinary load also had its one missing reading.
    let good = probe(Warmup::Swap(MAC_SWAP_GROWTH_BYTES)).await;
    assert_eq!(
        good.outcome.phase,
        ProbePhase::Applied,
        "{:?}",
        good.outcome
    );
    assert_eq!(good.row_check.unwrap().inventory_at, [0, 5]);
    let before = saved_rows(&state);
    let failed = probe(case).await;
    assert_eq!(
        failed.outcome.phase,
        ProbePhase::Failed,
        "{case:?} {:?}",
        failed.outcome
    );
    // The ordinary search can reuse calibrations between runs. Count only
    // the dedicated engine's activity to check whether its warmup ran.
    assert_eq!(
        failed.peak_active_rows,
        u8::from(!matches!(case, Warmup::MissingBaseline)),
        "only a valid initial sample can start the row warmup ({case:?})"
    );
    match case {
        Warmup::MissingBaseline | Warmup::MissingFinalFootprint => {
            let detail = failed.outcome.detail.unwrap();
            assert!(detail.contains("during model loading"), "{detail}");
            assert!(!detail.contains("in a row"), "{detail}");
            assert!(failed.row_check.is_none(), "load advanced to prompt sizing");
        }
        Warmup::Swap(_) | Warmup::Neighbor => {
            let check = failed.row_check.unwrap();
            assert!(check.inventory_at.is_empty());
            assert_eq!((check.token_counts, check.chats), (0, 0));
        }
    }
    assert_eq!(failed.receipt, good.receipt);
    assert_eq!(saved_rows(&state), before);
}

#[tokio::test]
async fn rows_warmup_requires_a_complete_baseline_before_dispatch() {
    check_rows_warmup(Warmup::MissingBaseline).await;
}

#[tokio::test]
async fn rows_warmup_rejects_a_missing_final_footprint() {
    check_rows_warmup(Warmup::MissingFinalFootprint).await;
}

#[tokio::test]
async fn rows_warmup_counts_swap_growth_through_prompt_sizing() {
    check_rows_warmup(Warmup::Swap(MAC_SWAP_GROWTH_BYTES + 1)).await;
}

#[tokio::test]
async fn rows_warmup_detects_a_neighbor_loaded_just_before_prompt_sizing() {
    check_rows_warmup(Warmup::Neighbor).await;
}

#[tokio::test]
async fn rows_guard_follows_both_health_samples_through_the_last_inventory() {
    use GuardPoint::{LastInventory, Load, Reply};
    let (_root, state) = state();
    let probe = |point, nth, limit| {
        probe(
            &state,
            1,
            1_000 * GIB,
            None,
            BYTES_PER_TOKEN,
            Check::Rows((2, 32_768), Some(RowCase::GuardOnce(point, nth, limit))),
        )
    };

    // The first half-batch reply sees 70 GiB once, then 86 GiB again.
    // The ordinary launch's higher peak and guard belong to another engine.
    let good = probe(Reply(1), 1, Some(70 * GIB)).await;
    assert_eq!(
        good.outcome.phase,
        ProbePhase::Applied,
        "{:?}",
        good.outcome
    );
    assert_eq!(good.row_check.unwrap().inventory_at, [0, 5]);
    let report = read_report(&state, "omlx", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    assert_eq!(
        report.conditions.omlx_final_ceiling_bytes,
        Some(1_000 * GIB)
    );
    assert_eq!(report.decision.parallel, 1);
    let rows = serde_json::to_value(report.rows.as_deref().unwrap()).unwrap();
    assert_eq!(rows["guard_bytes"], 70 * GIB);
    assert_eq!(rows["staged_bytes"], 96 * GIB);
    assert_eq!(
        rows["budget_bytes"],
        mac_probe_budget(MEMORY, 85, UNLOADED).bytes
    );
    let before = saved_rows(&state);

    // One bad reading must stop the next batch. A ceiling of 59 GiB
    // still covers 58 GiB resident, but misses the nearly 60 GiB peak.
    for (point, nth, limit, sent) in [
        // Two status checks around the warmup, then the load reading.
        (Load, 1, None, 0),
        (Load, 2, Some(96 * GIB + 1), 0),
        (Load, 3, Some(0), 0),
        (Load, 4, None, 0),
        (Load, 5, Some(96 * GIB + 1), 0),
        (Reply(1), 1, None, 1),
        (Reply(1), 2, Some(0), 1),
        (Reply(1), 1, Some(96 * GIB + 1), 1),
        (Reply(1), 2, Some(59 * GIB), 1),
        (LastInventory, 2, Some(59 * GIB), 5),
    ] {
        let failed = probe(point, nth, limit).await;
        assert_eq!(
            failed.outcome.phase,
            ProbePhase::Failed,
            "{point:?} sample {nth} {limit:?} {:?}",
            failed.outcome
        );
        if matches!(point, Load) {
            assert!(failed.outcome.detail.unwrap().contains("memory guard"));
            assert!(failed.row_check.is_none());
        } else {
            let check = failed.row_check.unwrap();
            assert_eq!(check.chats, sent, "{point:?} sample {nth} {limit:?}");
            if matches!(point, LastInventory) {
                assert_eq!(check.inventory_at, [0, 5]);
            }
        }
        assert_eq!(failed.receipt, good.receipt);
        assert_eq!(saved_rows(&state), before);
    }
}

#[tokio::test]
async fn a_wide_fixed_launch_checks_one_long_request_among_shorter_requests() {
    use quip_runtime::{
        ExecutionSettings, ManagedOmlxSettings, Settings,
        capacity::{
            elastic::CapacityPlanSettings,
            probe::{SIZING_WINDOW_TOKENS, search::VALIDATION_MARGIN_TOKENS},
        },
    };
    const LONG: u64 = 131_072;
    const SHORT: u64 = 65_536;
    let (_root, state) = state();
    let probe = |reply| {
        probe(
            &state,
            1,
            1_000 * GIB,
            None,
            BYTES_PER_TOKEN,
            Check::Rows((3, LONG), reply),
        )
    };
    let mut settings = Settings {
        execution: ExecutionSettings::ManagedOmlx(ManagedOmlxSettings::new("/bin/python".into())),
        ..Settings::default()
    };
    settings.capacity.plan = Some(CapacityPlanSettings::rows(3, LONG));
    let resolve = || {
        let lookup = read_receipt(&state, &target().profile);
        target()
            .mac_rows(&settings, &state, &state, &lookup)
            .unwrap()
            .unwrap()
    };
    // The mixed batch follows the immediate and sequential full-size
    // checks. Its three requests can arrive in any order.
    let check_batch = |admitted: &[u64]| {
        let mut last = admitted[admitted.len() - 5..].to_vec();
        last[2..].sort_unstable();
        for (&tokens, window) in last.iter().zip([LONG, LONG, SHORT, SHORT, LONG]) {
            let target = window - VALIDATION_MARGIN_TOKENS;
            assert!((target - SIZING_WINDOW_TOKENS..=target).contains(&tokens));
        }
        last
    };
    let applied = probe(None).await;
    assert_eq!(
        applied.outcome.phase,
        ProbePhase::Applied,
        "{:?}",
        applied.outcome
    );
    let sent = check_batch(&applied.admitted);
    assert_eq!(applied.row_check.unwrap().inventory_at, [0, 9]);
    let report = read_report(&state, "omlx", "qwen4-abliterated")
        .unwrap()
        .unwrap();
    let persisted = serde_json::to_value(&report).unwrap();
    let mut mixed = persisted["rows"]["mixed"]["requests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["window"].as_u64().unwrap(),
                r["confirmed"].as_u64().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    mixed.sort_unstable();
    assert_eq!(mixed, [(SHORT, sent[2]), (SHORT, sent[3]), (LONG, sent[4])]);
    let rows = &persisted["rows"];
    let guard = rows["guard_bytes"].as_u64().unwrap();
    let budget = rows["budget_bytes"].as_u64().unwrap();
    assert!(guard < budget);
    for (field, wrong) in [
        ("/schema_version", serde_json::json!(1)),
        ("/rows/resident_bytes", serde_json::json!(guard + 1)),
        ("/rows/mixed/peak_bytes", serde_json::json!(guard + 1)),
        ("/rows/full/peak_bytes", serde_json::json!(guard + 1)),
        ("/rows/output_tokens", serde_json::json!(4096)),
        ("/rows/half/requests/0/sent_ns", serde_json::json!(u64::MAX)),
        ("/run_id", serde_json::json!("other-run")),
        ("/profile/weights", serde_json::json!("other@revision")),
        ("/rows/guard_bytes", serde_json::json!(96 * GIB + 1)),
        ("/rows/full/requests/0/recalled", serde_json::json!(false)),
        (
            "/rows/after_burst/requests/0/elapsed_ns",
            serde_json::json!(0),
        ),
        ("/rows/mixed/requests/0/window", serde_json::json!(1)),
        ("/rows/mixed/requests/0/confirmed", serde_json::json!(1)),
        ("/rows/mixed/requests/0/generated", serde_json::json!(0)),
        (
            "/rows/mixed/requests/0/sent_ns",
            serde_json::json!(u64::MAX),
        ),
        ("/rows/store_ns_per_token", serde_json::json!(0)),
    ] {
        let mut invalid = persisted.clone();
        *invalid.pointer_mut(field).unwrap() = wrong;
        let invalid = serde_json::from_value(invalid).unwrap();
        assert!(
            quip_runtime::capacity::write_report(&state, &invalid).is_err(),
            "{field}"
        );
    }
    assert_eq!(
        read_report(&state, "omlx", "qwen4-abliterated").unwrap(),
        Some(report)
    );
    let checked = resolve();
    assert_eq!((checked.0, checked.1.context_tokens), (3, LONG));
    let before = saved_rows(&state);
    let record: serde_json::Value = serde_json::from_slice(&before).unwrap();
    assert_eq!(record["schema_version"], 2);
    let mut prompts = record["check"]["mixed"]["prompts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["window"].as_u64().unwrap(), p["tokens"].as_u64().unwrap()))
        .collect::<Vec<_>>();
    prompts.sort_unstable();
    assert_eq!(
        prompts,
        [(SHORT, sent[2]), (SHORT, sent[3]), (LONG, sent[4])]
    );

    // Only the final batch has a short request. A single text delta
    // there cannot prove overlap, even after every fixed check passed.
    let failed = probe(Some(RowCase::Reply(SHORT, TextDeltas::One))).await;
    check_batch(&failed.admitted);
    assert_eq!(
        failed.outcome.phase,
        ProbePhase::Failed,
        "{:?}",
        failed.outcome
    );
    assert!(
        failed
            .outcome
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("overlapping replies"))
    );
    assert_eq!(failed.receipt, applied.receipt);
    assert_eq!(saved_rows(&state), before);
    assert_eq!(resolve(), checked);
}

#[tokio::test]
async fn one_combined_delta_cannot_prove_row_overlap() {
    use quip_runtime::capacity::probe::{SIZING_WINDOW_TOKENS, search::VALIDATION_MARGIN_TOKENS};
    const WINDOW: u64 = 32_768;
    let target = WINDOW - VALIDATION_MARGIN_TOKENS;

    // At N = 2 the first batch has one row. A second model event from
    // the same delta used to count as the end of its decode interval.
    for (shape, expected) in [
        (TextDeltas::Two, ProbePhase::Applied),
        (TextDeltas::One, ProbePhase::Failed),
    ] {
        let (_root, state) = state();
        let probed = probe(
            &state,
            1,
            1_000 * GIB,
            None,
            BYTES_PER_TOKEN,
            Check::Rows((2, WINDOW), Some(RowCase::Reply(WINDOW, shape))),
        )
        .await;
        assert_eq!(
            probed.outcome.phase, expected,
            "{shape:?} {:?}",
            probed.outcome
        );
        let checked = probed
            .admitted
            .iter()
            .copied()
            .filter(|n| (target - SIZING_WINDOW_TOKENS..=target).contains(n))
            .count();
        match shape {
            TextDeltas::Two => {
                assert_eq!(checked, 5);
                assert!(probed.receipt.is_some());
            }
            TextDeltas::One => {
                assert_eq!(checked, 1, "stop after the first batch");
                assert!(
                    probed
                        .outcome
                        .detail
                        .as_deref()
                        .is_some_and(|detail| detail.contains("overlapping replies"))
                );
                assert!(probed.receipt.is_none());
            }
        }
    }
}
