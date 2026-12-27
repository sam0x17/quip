use super::*;
use crate::{fake_daemon, settings_tui::tests::probe_status};
use quip_runtime::SettingsStamp;
use quip_types::ProtocolError;

const FIXED: Option<(u8, u64)> = Some((2, 65_536));

fn measured() -> MacPlans {
    MacPlans {
        stamp: SettingsStamp {
            revision: 37,
            digest: "reviewed".into(),
        },
        model: "local".into(),
        automatic: 524_288,
        saved: None,
        fixed: FIXED,
    }
}

fn socket() -> (tempfile::TempDir, RuntimePaths) {
    let (root, paths) = fake_daemon::paths();
    std::fs::create_dir(&paths.config).unwrap();
    (root, paths)
}

#[tokio::test]
async fn a_change_uses_the_exact_plan_on_one_bound_connection_and_reports_when_it_applies() {
    for stopped in [false, true] {
        let (_root, paths) = socket();
        let identity = fake_daemon::identity(&paths, true);
        let daemon = fake_daemon::serve(&paths, move |action| match action {
            ClientAction::Lifecycle(_) => Ok(fake_daemon::lifecycle(identity.clone())),
            ClientAction::Capacity(command) => {
                let mut status = probe_status();
                status.probe_model = Some("local".into());
                if **command == CapacityCommand::Status {
                    let run = status.run.as_mut().unwrap();
                    run.phase = CapacityPhase::Applied;
                    run.applies_at_next_start = stopped;
                }
                Ok(ServerResult::Capacity(Box::new(status)))
            }
            ClientAction::GetDisplayProfile => Ok(ServerResult::DisplayProfile(None)),
            other => panic!("unexpected request {other:?}"),
        });
        let mut plans = measured();
        let rows = if stopped {
            plans.saved = FIXED;
            None
        } else {
            FIXED
        };
        let applied = change(&paths, plans, rows, &SaveControl::new().0)
            .await
            .unwrap();
        assert_eq!(
            applied.message.contains("next `quip engine start`"),
            stopped
        );
        assert_eq!(applied.message.starts_with("Applied"), !stopped);
        let asked = daemon.await.unwrap();
        let expected = CapacityCommand::ApplyPlan {
            revision: 37,
            digest: "reviewed".into(),
            model: "local".into(),
            rows,
            start: CapacityStart::TurnBoundary,
            wait_seconds: None,
        };
        assert!(matches!(&asked[..], [
            ClientAction::Lifecycle(_), ClientAction::Lifecycle(_),
            ClientAction::Capacity(change), ClientAction::Capacity(status),
            ClientAction::GetDisplayProfile
        ] if **change == expected && **status == CapacityCommand::Status));
    }
}

#[tokio::test]
async fn an_uncertain_or_refused_switch_never_retries_or_follows_another_run() {
    for case in ["busy", "old", "lost", "model", "replacement", "cancel"] {
        let (_root, paths) = socket();
        let identity = fake_daemon::identity(&paths, true);
        let (control, _progress) = SaveControl::new();
        let cancel = control.cancellation().clone();
        let daemon = fake_daemon::serve(&paths, move |action| match action {
            ClientAction::Lifecycle(_) => Ok(fake_daemon::lifecycle(identity.clone())),
            ClientAction::Capacity(command) => {
                let mut status = probe_status();
                status.probe_model = Some("local".into());
                let run = status.run.as_mut().unwrap();
                match command.as_ref() {
                    CapacityCommand::ApplyPlan { .. } => match case {
                        "busy" => return Err(ProtocolError::new(ErrorCode::Busy, "occupied")),
                        "old" => {
                            return Err(ProtocolError::new(
                                ErrorCode::InvalidRequest,
                                "older daemon",
                            ));
                        }
                        "lost" => return Ok(ServerResult::DisplayProfile(None)),
                        "model" => status.probe_model = Some("other".into()),
                        "cancel" => cancel.cancel(),
                        _ => {}
                    },
                    CapacityCommand::CancelRun { model, run_id } if case == "cancel" => {
                        assert_eq!(model, "local");
                        assert_eq!(run_id, "r9");
                        run.phase = CapacityPhase::Cancelled;
                    }
                    CapacityCommand::Status if case == "replacement" => {
                        run.run_id = "other".into();
                        run.phase = CapacityPhase::Applied;
                    }
                    other => panic!("unexpected capacity request {other:?}"),
                }
                Ok(ServerResult::Capacity(Box::new(status)))
            }
            other => panic!("unexpected request {other:?}"),
        });
        let error = change(&paths, measured(), FIXED, &control)
            .await
            .err()
            .unwrap();
        match case {
            "busy" => assert!(error.contains("occupied")),
            "old" => assert!(error.contains("up to date")),
            "cancel" => assert!(error.contains("cancelled")),
            _ => assert_eq!(error, UNKNOWN),
        }
        let asked = daemon.await.unwrap();
        let commands = asked
            .iter()
            .filter(|action| matches!(action, ClientAction::Capacity(_)))
            .count();
        assert_eq!(
            commands,
            if matches!(case, "replacement" | "cancel") {
                2
            } else {
                1
            }
        );
    }
}

#[tokio::test]
async fn a_remote_or_unmeasured_selection_stops_before_connecting() {
    let (_root, mut paths) = socket();
    let control = SaveControl::new().0;
    for rows in [None, Some((4, 131_072))] {
        assert_eq!(
            change(&paths, measured(), rows, &control)
                .await
                .err()
                .unwrap(),
            STALE
        );
    }
    paths.remote = true;
    assert_eq!(
        change(&paths, measured(), FIXED, &control)
            .await
            .err()
            .unwrap(),
        STALE
    );
}
