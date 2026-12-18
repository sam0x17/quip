//! A probe measurement a test scripts: a real probe engine process, which
//! leads its own process group and holds the engine lease in the run's
//! probe directory, and a result the test chooses once it lets the
//! measurement finish.

use super::{
    super::{EnginePlan, IDLE_POLL},
    engines::engine_identity,
};
use crate::{
    RuntimePaths,
    capacity::{
        ProbeAlternative, ProbeConditions, ProbeStep, ProbeStepKind, ProbeStepOutcome,
        probe::{MeasureContext, Measured, Measurement, ProbeResult, ProbeTrigger, StepProgress},
    },
};
use std::{
    process::Stdio,
    sync::{Arc, Mutex},
};
use tokio::sync::watch;

/// The service updater needs a refusal it can abort on this exact ticket.
#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "aarch64")))]
pub(super) async fn refuse_update_during_transition(
    paths: &RuntimePaths,
    client: &mut crate::Client,
) {
    use crate::lifecycle::{abort_shutdown, lifecycle_status, prepare_shutdown};
    use quip_types::{ShutdownPhase, ShutdownTicket};
    use std::fs;

    let service = paths.config.join("service");
    fs::create_dir_all(&service).unwrap();
    fs::write(service.join("update.json"), "{}").unwrap();
    let ticket = ShutdownTicket::new(&lifecycle_status(client).await.unwrap(), false);
    let refused = prepare_shutdown(client, &ticket).await.unwrap();
    assert!(refused.admission_open);
    let operation = refused.operation.unwrap();
    assert_eq!(operation.ticket, ticket);
    assert_eq!(operation.phase, ShutdownPhase::Refused);
    let aborted = abort_shutdown(client, &ticket).await.unwrap();
    assert!(aborted.admission_open);
    let operation = aborted.operation.unwrap();
    assert_eq!(operation.ticket, ticket);
    assert_eq!(operation.phase, ShutdownPhase::Aborted);
}

/// What a scripted measurement reports when it is let finish.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ScriptedResult {
    pub context_tokens: u64,
    pub instances: u32,
}

/// A test's control of the daemon's probe measurements.
pub(crate) struct ScriptedProbe {
    result: Mutex<Option<ScriptedResult>>,
    /// The ceiling a run that includes PLE SSD offload validates for it at
    /// the run's count, as a Mac probe with `--include-offload` does.
    offload: Mutex<Option<u64>>,
    release: watch::Sender<bool>,
    engine: watch::Sender<Option<u32>>,
    /// Hold production's relaunch while set, so a test can stop the daemon
    /// in `Applying`.
    hold_launch: watch::Sender<bool>,
    launching: watch::Sender<bool>,
    /// Keep a cancelled measurement and its probe engine running while
    /// set, as an engine that takes long to stop does.
    hold_cancel: watch::Sender<bool>,
    /// What started the last measurement, which decides whether a cold
    /// page cache refuses it.
    trigger: Mutex<Option<ProbeTrigger>>,
}

/// Shared between a test and the daemon it runs.
pub(crate) type ProbeScript = ScriptedProbe;

#[cfg_attr(
    not(all(target_os = "macos", target_arch = "aarch64")),
    allow(dead_code, reason = "the daemon's probe tests run on Apple silicon")
)]
impl ScriptedProbe {
    /// A script whose measurement reports `result`, or fails without one.
    pub fn new(result: Option<ScriptedResult>) -> Arc<Self> {
        Arc::new(Self {
            result: Mutex::new(result),
            offload: Mutex::new(None),
            release: watch::channel(false).0,
            engine: watch::channel(None).0,
            hold_launch: watch::channel(false).0,
            launching: watch::channel(false).0,
            hold_cancel: watch::channel(false).0,
            trigger: Mutex::new(None),
        })
    }

    /// What started the last measurement, once one has run.
    pub fn trigger(&self) -> Option<ProbeTrigger> {
        *self.trigger.lock().unwrap()
    }

    pub fn set_result(&self, result: Option<ScriptedResult>) {
        *self.result.lock().unwrap() = result;
    }

    /// Validate PLE SSD offload at `tokens` beside the result in runs that
    /// include it.
    pub fn validate_offload(&self, tokens: u64) {
        *self.offload.lock().unwrap() = Some(tokens);
    }

    /// Let measurements finish, now and from now on.
    pub fn release(&self) {
        self.release.send_replace(true);
    }

    /// The probe engine of the measurement that runs, once one does.
    pub async fn measuring(&self) -> u32 {
        let mut engine = self.engine.subscribe();
        let pid = *engine.wait_for(Option::is_some).await.unwrap();
        pid.unwrap()
    }

    /// The probe engine that runs, if any.
    pub fn engine(&self) -> Option<u32> {
        *self.engine.borrow()
    }

    /// Hold production relaunches until [`Self::let_launch`].
    pub fn hold_launch(&self) {
        self.hold_launch.send_replace(true);
    }

    pub fn let_launch(&self) {
        self.hold_launch.send_replace(false);
    }

    /// Resolves once a relaunch waits in [`Self::hold_launch`].
    pub async fn launch_held(&self) {
        let _ = self.launching.subscribe().wait_for(|held| *held).await;
    }

    /// Hold cancelled measurements until [`Self::let_cancel`].
    pub fn hold_cancel(&self) {
        self.hold_cancel.send_replace(true);
    }

    pub fn let_cancel(&self) {
        self.hold_cancel.send_replace(false);
    }

    /// Wait here while the test holds relaunches.
    pub(in crate::engine) async fn before_launch(&self) {
        if !*self.hold_launch.borrow() {
            return;
        }
        self.launching.send_replace(true);
        let _ = self.hold_launch.subscribe().wait_for(|held| !*held).await;
        self.launching.send_replace(false);
    }
}

/// A measurement that starts one probe engine and waits for its script.
pub(in crate::engine) struct ScriptedMeasurement {
    plan: Arc<EnginePlan>,
    paths: RuntimePaths,
    script: Arc<ProbeScript>,
    include_offload: bool,
}

impl ScriptedMeasurement {
    pub fn new(
        plan: Arc<EnginePlan>,
        paths: &RuntimePaths,
        script: Arc<ProbeScript>,
        include_offload: bool,
    ) -> Self {
        Self {
            plan,
            paths: paths.clone(),
            script,
            include_offload,
        }
    }
}

impl Measurement for ScriptedMeasurement {
    async fn measure(&mut self, cx: &mut MeasureContext<'_>) -> Measured {
        *self.script.trigger.lock().unwrap() = Some(cx.trigger);
        let probe = match &*self.plan {
            EnginePlan::Omlx(plan) => plan.begin_probe(&self.paths, cx.run_id).await,
            EnginePlan::Llama(plan) => plan.begin_probe(&self.paths, cx.run_id).await,
        };
        let probe = match probe {
            Ok(probe) => probe,
            Err(error) => return Measured::Failed(error.to_string()),
        };
        // Like a real probe engine, it inherits the lease and outlives a
        // daemon that dies without stopping it.
        let lease = match probe.lease() {
            Ok(lease) => lease,
            Err(error) => return Measured::Failed(error.to_string()),
        };
        let child = quip_types::spawning::exclusive(|| {
            tokio::process::Command::new("/bin/sleep")
                .arg("600")
                .process_group(0)
                .stdin(Stdio::from(lease))
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
        });
        let mut child = match child {
            Ok(child) => child,
            Err(error) => return Measured::Failed(error.to_string()),
        };
        let pid = child.id().expect("running probe engine");
        // `ps` must see the new process before its identity is read.
        let mut identity = None;
        for _ in 0..50 {
            identity = engine_identity(pid, probe.directory());
            if identity.is_some() {
                break;
            }
            tokio::time::sleep(IDLE_POLL / 10).await;
        }
        if let Err(error) = cx.recorder.engine(identity) {
            return Measured::Failed(error.to_string());
        }
        cx.recorder.progress(StepProgress {
            step: 1,
            steps: 2,
            detail: "scripted measurement".into(),
            eta: None,
            estimate: None,
            notice: None,
        });
        self.script.engine.send_replace(Some(pid));
        let mut release = self.script.release.subscribe();
        let cancelled = tokio::select! {
            () = cx.cancel.cancelled() => true,
            _ = release.wait_for(|released| *released) => false,
        };
        if cancelled {
            let _ = self
                .script
                .hold_cancel
                .subscribe()
                .wait_for(|held| !*held)
                .await;
        }
        if let Some(group) = rustix::process::Pid::from_raw(pid as i32) {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
        }
        let _ = child.wait().await;
        self.script.engine.send_replace(None);
        if let Err(error) = probe.finish() {
            return Measured::Failed(error.to_string());
        }
        if cancelled {
            return Measured::Cancelled;
        }
        let result = *self.script.result.lock().unwrap();
        let offload = self
            .include_offload
            .then(|| *self.script.offload.lock().unwrap())
            .flatten();
        match result {
            Some(result) => Measured::Result(Box::new(probe_result(result, offload))),
            None => Measured::Failed("the scripted measurement failed".into()),
        }
    }
}

fn probe_result(result: ScriptedResult, offload: Option<u64>) -> ProbeResult {
    // Offload validated at the run's count, as a Mac probe records it.
    let alternatives = offload
        .map(|tokens| ProbeAlternative {
            instances: Some(result.instances),
            ple_ssd_offload: Some(true),
            quantization: None,
            available: true,
            measured: true,
            context_tokens: Some(tokens),
            reason: None,
            resident_bytes: Some(39_664_628_204),
        })
        .into_iter()
        .collect();
    ProbeResult {
        context_tokens: result.context_tokens,
        output_tokens: 32_768,
        instances: result.instances,
        recommended_instances: result.instances,
        ple_ssd_offload: false,
        quantization: None,
        validated: true,
        limited_by: "the memory budget B".into(),
        reasons: Vec::new(),
        alternatives,
        quantizations: Vec::new(),
        steps: vec![ProbeStep::new(
            ProbeStepKind::Validate,
            ProbeStepOutcome::Passed,
        )],
        conditions: ProbeConditions::default(),
        memory_model: None,
        vram_model: None,
        method_label: "scripted".into(),
        method_summary: format!("validated {}", result.context_tokens),
        split: None,
    }
}
