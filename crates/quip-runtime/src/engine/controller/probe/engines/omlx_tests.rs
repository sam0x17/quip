//! Exercise the controller's ownership of real probe generations and fixture children.
#![cfg(all(target_os = "macos", target_arch = "aarch64"))]

use super::*;
use crate::{
    capacity::elastic::{KvCache, rows_check::Rows},
    engine::omlx::{ManagedOmlxPlan, tests::mock_python},
    settings::ManagedOmlxSettings,
};
use fs2::FileExt;
use std::{fs, io, os::unix::fs::DirBuilderExt, path::PathBuf, time::Duration};
use tokio::time::timeout;

fn fixture(
    root: &Path,
    rows: Option<Rows>,
    python: impl FnOnce(&Path) -> PathBuf,
) -> (OmlxProbeEngines, EngineSpec) {
    let private = |name: &str| {
        let path = root.join(name);
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        path.canonicalize().unwrap()
    };
    let paths = RuntimePaths::new(private("state"), private("config")).unwrap();
    let managed = ManagedOmlxSettings::new(python(&private("mock python")));
    let plan = EnginePlan::Omlx(ManagedOmlxPlan::fixture(managed, &paths.config, 128 << 30));
    let run_id = "mac-start";
    let spec = plan
        .unbound_execution()
        .unwrap()
        .probe_recall_spec(seed(run_id), None);
    let engines = OmlxProbeEngines {
        rows,
        plan: Arc::new(plan),
        paths,
        run_id: run_id.into(),
        spec,
        active: None,
    };
    let request = EngineSpec {
        mac_rows: rows.map(|r| r.count),
        context_tokens: rows.map_or(262_144, |r| r.window),
        instances: 1,
        ple_ssd_offload: false,
        partial_offload: false,
        kv_cache: KvCache::F16,
    };
    (engines, request)
}

fn directory(engines: &OmlxProbeEngines) -> PathBuf {
    engines.paths.state.join("managed-omlx/probe-mac-start")
}

fn assert_pending(engines: &OmlxProbeEngines, identity: &ProbeEngine) {
    assert!(engines.has_pending_engine());
    assert_eq!(engines.pending_identity().as_ref(), Some(identity));
    assert_eq!(identity.generation, directory(engines));
    assert!(identity.generation.is_dir());
    let lock = fs::File::open(engines.paths.state.join("managed-omlx/engine.lock")).unwrap();
    assert_eq!(
        lock.try_lock_exclusive().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

async fn assert_released(engines: &OmlxProbeEngines) {
    assert!(!engines.has_pending_engine());
    assert_eq!(engines.pending_identity(), None);
    // Check removal first. Taking the production lease again also prunes stale probes.
    assert!(!directory(engines).try_exists().unwrap());
    let EnginePlan::Omlx(plan) = &*engines.plan else {
        unreachable!()
    };
    let next = plan.begin_probe(&engines.paths, "next").await.unwrap();
    next.finish().unwrap();
}

#[tokio::test]
async fn failed_ordinary_and_fixed_row_launches_release_the_omlx_lease_before_stop() {
    for rows in [None, Some(Rows::new(2, 65_536).unwrap())] {
        let root = tempfile::tempdir().unwrap();
        let (mut engines, request) = fixture(root.path(), rows, |dir| {
            let python = dir.join("python");
            // Force a launch error after staging under the production lease.
            fs::write(&python, b"").unwrap();
            python
        });
        let Err(OracleError::Backend(error)) = engines.start(request).await else {
            panic!("the non-executable fixture should fail before spawn");
        };
        assert!(
            error.contains("oMLX Python is not an executable file"),
            "{error}"
        );
        assert_released(&engines).await;
    }
}

#[tokio::test]
async fn an_omlx_child_can_be_stopped_before_waiting_for_readiness() {
    let root = tempfile::tempdir().unwrap();
    let (mut engines, request) = fixture(root.path(), None, mock_python);
    let started = engines.start(request).await.unwrap();
    let identity = started.identity.unwrap();
    assert_eq!(started.processes.engine, Some(identity.pid));
    assert_pending(&engines, &identity);
    assert!(engines.checked_stop().await);
    assert_released(&engines).await;
}

#[tokio::test]
async fn an_omlx_exit_before_readiness_keeps_the_identity_and_lease_until_checked_stop() {
    let root = tempfile::tempdir().unwrap();
    let rows = Rows::new(2, 65_536).unwrap();
    let (mut engines, request) = fixture(root.path(), Some(rows), |dir| {
        let python = dir.join("python");
        // This child cannot open a listener before the test simulates a crash.
        crate::test_support::write_executable(&python, "#!/bin/sh\nkill -STOP $$\nexit 1\n");
        python
    });
    let started = timeout(Duration::from_secs(10), engines.start(request))
        .await
        .expect("spawn must return before the listener is ready")
        .unwrap();
    let identity = started.identity.unwrap();
    assert_eq!(started.processes.engine, Some(identity.pid));
    assert_pending(&engines, &identity);
    // The controller retains the unreaped child. Its PID cannot be reused.
    let child = rustix::process::Pid::from_raw(i32::try_from(identity.pid).unwrap()).unwrap();
    rustix::process::kill_process(child, rustix::process::Signal::KILL).unwrap();
    let error = timeout(Duration::from_secs(10), engines.wait_ready())
        .await
        .expect("the child exited without opening a listener")
        .unwrap_err();
    assert!(
        error.to_string().contains("exited while starting"),
        "{error}"
    );
    assert_pending(&engines, &identity);
    assert!(engines.start(request).await.is_err());
    assert_pending(&engines, &identity);
    assert!(engines.checked_stop().await);
    assert_released(&engines).await;
}
