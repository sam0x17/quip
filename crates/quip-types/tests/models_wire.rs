use quip_types::{
    models::{older_build_state, older_pause_state, older_service_state},
    *,
};
use serde_json::json;

fn round_trip<T>(value: &T, wire: serde_json::Value)
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    assert_eq!(serde_json::to_value(value).unwrap(), wire);
    assert_eq!(&serde_json::from_value::<T>(wire).unwrap(), value);
}

const JOB: &str = "01938a3e-9a4b-7cc0-8000-0000000000aa";
const COMMAND: &str = "01938a3e-9a4b-7cc0-8000-0000000000bb";

fn job_id() -> ModelJobId {
    JOB.parse().unwrap()
}

#[test]
fn a_removal_preview_names_the_verified_directory_and_defaults_to_no_location() {
    let mut wire = json!({"type": "removal_preview", "data": {
        "model": "qwen4-standard", "location": "/Local Models/qwen4-standard",
        "removable_bytes": 100, "kept_files": [], "owned": true, "revision": "reviewed"
    }});
    let reply = ModelReply::RemovalPreview(Box::new(models::RemovalPreview {
        model: "qwen4-standard".into(),
        location: "/Local Models/qwen4-standard".into(),
        removable_bytes: 100,
        kept_files: vec![],
        owned: true,
        revision: "reviewed".into(),
    }));
    round_trip(&reply, wire.clone());
    assert!(
        wire["data"]
            .as_object_mut()
            .unwrap()
            .remove("location")
            .is_some()
    );
    let ModelReply::RemovalPreview(older) = serde_json::from_value(wire).unwrap() else {
        panic!("expected a removal preview");
    };
    assert!(older.location.as_os_str().is_empty());
}

#[test]
fn model_commands_have_stable_wire_forms() {
    round_trip(
        &ModelCommand::Jobs {
            since_revision: None,
        },
        json!({"type": "jobs", "data": {}}),
    );
    round_trip(
        &ModelCommand::Jobs {
            since_revision: Some(7),
        },
        json!({"type": "jobs", "data": {"since_revision": 7}}),
    );
    round_trip(
        &ModelCommand::Job { job: job_id() },
        json!({"type": "job", "data": {"job": JOB}}),
    );
    round_trip(
        &ModelCommand::InstallOrigin(ModelInstallRequest {
            command_id: COMMAND.parse().unwrap(),
            model: "qwen4-standard".into(),
        }),
        json!({"type": "install_origin", "data": {"command_id": COMMAND, "model": "qwen4-standard"}}),
    );
    round_trip(
        &ModelCommand::Cancel { job: job_id() },
        json!({"type": "cancel", "data": {"job": JOB}}),
    );
    // Pausing came later inside the same family: a daemon from before it
    // cannot read these and refuses them unread, which clients show as
    // `older_pause_state`.
    round_trip(
        &ModelCommand::Pause { job: job_id() },
        json!({"type": "pause", "data": {"job": JOB}}),
    );
    round_trip(
        &ModelCommand::Resume { job: job_id() },
        json!({"type": "resume", "data": {"job": JOB}}),
    );
    round_trip(
        &ModelCommand::Install(ModelInstallRequest {
            command_id: COMMAND.parse().unwrap(),
            model: "qwen4-standard".into(),
        }),
        json!({"type": "install", "data": {"command_id": COMMAND, "model": "qwen4-standard"}}),
    );
    round_trip(
        &ModelCommand::RetryInstall {
            request: ModelInstallRequest {
                command_id: COMMAND.parse().unwrap(),
                model: "qwen4-standard".into(),
            },
            job: job_id(),
            destination: "/Local Models/qwen4-standard".into(),
        },
        json!({"type": "retry_install", "data": {
            "request": {"command_id": COMMAND, "model": "qwen4-standard"}, "job": JOB,
            "destination": "/Local Models/qwen4-standard"
        }}),
    );
    assert!(
        serde_json::from_value::<ModelCommand>(json!({"type": "retry_install", "data": {
            "request": {"command_id": COMMAND, "model": "qwen4-standard"}, "job": JOB
        }}))
        .is_err()
    );
    // The family is a client action tagged by name like any other, and no
    // handshake gates it: a newer client sends it at the protocol version
    // it shares with the daemon, and a daemon from before it cannot read
    // the action and answers `invalid_request`.
    let action = serde_json::to_value(ClientAction::Models(Box::new(ModelCommand::Jobs {
        since_revision: None,
    })))
    .unwrap();
    assert_eq!(
        action,
        json!({"type": "models", "data": {"type": "jobs", "data": {}}})
    );
}

fn downloading() -> ModelJob {
    ModelJob {
        id: job_id(),
        model: "qwen4-standard".into(),
        name: "Qwen4 35B A3B Standard".into(),
        phase: ModelJobPhase::Downloading,
        message: "Downloading Qwen4 35B A3B Standard from Hugging Face.".into(),
        next_step: None,
        failure: None,
        progress: ModelJobProgress {
            total_bytes: 62_100_000_000,
            present_bytes: 12_300_000_000,
            verified_bytes: 10_000_000_000,
            total_files: 12,
            verified_files: 2,
            bytes_per_second: 85_200_000,
            eta_seconds: Some(590),
        },
        destination: Some("/models/qwen4-standard".into()),
        created_at: 1_796_774_400_000,
        updated_at: 1_796_774_460_000,
    }
}

#[test]
fn model_replies_have_stable_wire_forms() {
    let job = downloading();
    round_trip(
        &ModelReply::Job(Box::new(job.clone())),
        json!({"type": "job", "data": {
            "id": JOB,
            "model": "qwen4-standard",
            "name": "Qwen4 35B A3B Standard",
            "phase": "downloading",
            "message": "Downloading Qwen4 35B A3B Standard from Hugging Face.",
            "progress": {
                "total_bytes": 62_100_000_000_u64,
                "present_bytes": 12_300_000_000_u64,
                "verified_bytes": 10_000_000_000_u64,
                "total_files": 12,
                "verified_files": 2,
                "bytes_per_second": 85_200_000,
                "eta_seconds": 590,
            },
            "destination": "/models/qwen4-standard",
            "created_at": 1_796_774_400_000_u64,
            "updated_at": 1_796_774_460_000_u64,
        }}),
    );
    round_trip(
        &ModelReply::Unchanged { revision: 9 },
        json!({"type": "unchanged", "data": {"revision": 9}}),
    );
    let needs_terminal = ModelJob {
        phase: ModelJobPhase::NeedsTerminal,
        message: "Hugging Face refused access to this model (HTTP 403 from huggingface.co). \
                  The Quip service downloads models from Hugging Face only."
            .into(),
        next_step: Some(
            "Download in this terminal with quip model download qwen4-standard.".into(),
        ),
        failure: Some(ModelJobFailure {
            kind: ModelFailureKind::Source,
            resumable: true,
            needed_bytes: None,
            free_bytes: None,
        }),
        ..job
    };
    let wire = serde_json::to_value(ModelReply::Jobs(ModelJobList {
        revision: 3,
        jobs: vec![needs_terminal.clone()],
    }))
    .unwrap();
    assert_eq!(wire["data"]["jobs"][0]["phase"], "needs_terminal");
    assert_eq!(
        wire["data"]["jobs"][0]["failure"],
        json!({"kind": "source", "resumable": true})
    );
    let disk = ModelJobFailure {
        kind: ModelFailureKind::DiskSpace,
        resumable: true,
        needed_bytes: Some(64 << 30),
        free_bytes: Some(10 << 30),
    };
    round_trip(
        &disk,
        json!({"kind": "disk_space", "resumable": true, "needed_bytes": 64_u64 << 30, "free_bytes": 10_u64 << 30}),
    );
}

/// What a later daemon may add decodes here: unknown phases and failures as
/// `Unknown`, missing progress as zeros.
#[test]
fn a_later_daemons_jobs_decode() {
    let job: ModelJob = serde_json::from_value(json!({
        "id": JOB,
        "model": "qwen5-huge",
        "name": "Qwen5",
        "phase": "unpacking",
        "message": "Unpacking.",
        "failure": {"kind": "quota"},
        "created_at": 1,
        "updated_at": 2,
    }))
    .unwrap();
    assert_eq!(job.phase, ModelJobPhase::Unknown);
    assert!(!job.phase.is_finished());
    assert_eq!(job.failure.unwrap().kind, ModelFailureKind::Unknown);
    assert_eq!(job.progress, ModelJobProgress::default());
    let list: ModelJobList = serde_json::from_value(json!({"revision": 4})).unwrap();
    assert!(list.jobs.is_empty());
}

#[test]
fn every_phase_has_its_wire_name_and_the_finished_ones_are_marked() {
    for (phase, finished) in [
        (ModelJobPhase::Queued, false),
        (ModelJobPhase::Checking, false),
        (ModelJobPhase::Downloading, false),
        (ModelJobPhase::Verifying, false),
        (ModelJobPhase::Installed, true),
        (ModelJobPhase::Failed, true),
        (ModelJobPhase::Cancelled, true),
        (ModelJobPhase::NeedsTerminal, true),
        (ModelJobPhase::Paused, false),
    ] {
        assert_eq!(serde_json::to_value(phase).unwrap(), json!(phase.as_str()));
        assert_eq!(phase.is_finished(), finished, "{phase:?}");
    }
}

#[test]
fn progress_reads_as_one_line() {
    let job = downloading();
    assert_eq!(
        job.progress_line(),
        "12.3 GB of 62.1 GB · 85.2 MB/s · ETA 9m 50s"
    );
    let verifying = ModelJob {
        phase: ModelJobPhase::Verifying,
        ..job.clone()
    };
    assert_eq!(
        verifying.progress_line(),
        "10.0 GB of 62.1 GB verified · 85.2 MB/s · ETA 9m 50s"
    );
    let queued = ModelJob {
        phase: ModelJobPhase::Queued,
        ..job
    };
    assert_eq!(queued.progress_line(), "12.3 GB of 62.1 GB");
    // A paused job has no rate or ETA, and lists name it with how far it
    // is.
    let paused = ModelJob {
        phase: ModelJobPhase::Paused,
        ..queued.clone()
    };
    assert_eq!(paused.progress_line(), "12.3 GB of 62.1 GB");
    assert_eq!(paused.short_state(), "paused 19%");
    assert_eq!(queued.short_state(), "queued");
    assert_eq!(downloading().short_state(), "downloading 19%");
    assert_eq!(verifying.short_state(), "verifying 16%");
    let empty = ModelJob {
        progress: ModelJobProgress::default(),
        ..paused
    };
    assert_eq!(empty.percent(), 0);
    let state = older_pause_state();
    assert!(
        state.contains("older than pausing model installs"),
        "{state}"
    );
    assert!(state.contains("quip restart"), "{state}");
    assert!(state.contains("quip model cancel JOB"), "{state}");
    let state = older_service_state(Some("qwen4-standard"));
    assert!(state.contains("older than model installs"), "{state}");
    assert!(state.contains("quip restart"), "{state}");
    assert!(
        state.contains("quip model download qwen4-standard"),
        "{state}"
    );
    // A protocol mismatch says only that the build is older: such a
    // service may install models.
    let state = older_build_state(None);
    assert!(state.contains("older than this quip"), "{state}");
    assert!(!state.contains("model installs"), "{state}");
    assert!(state.contains("quip model download ID"), "{state}");
}
