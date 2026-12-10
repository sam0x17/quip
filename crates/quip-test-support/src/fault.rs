//! Fault plans for Quip's fault points, and waits for the processes they stop.
//!
//! The plan types come from `quip_types::fault`. This package does not enable
//! `quip-types/fault-injection`: a crate whose tests inject faults enables it in
//! its own development dependencies, so no ordinary build of a product crate
//! contains fault points. Without it, [`FaultPlan::install`] and
//! [`FaultPlan::to_env`] panic rather than let a test pass without its fault.

use std::{
    fs, io,
    path::Path,
    time::{Duration, Instant},
};

pub use quip_types::fault::{
    Action, DEFAULT_EXIT_CODE, ENABLED, Errno, FAULTS_VARIABLE, FaultError, FaultGuard, FaultPlan,
    KNOWN_POINTS, MARKERS_VARIABLE, Role,
};

/// How often the waits below look for a marker.
const POLL: Duration = Duration::from_millis(5);

/// The PID of a process that reached `point` and paused or hung there, and
/// that [`wait_reached`] has not reported yet: `<markers>/<point>.<pid>.reached`
/// exists and `<point>.<pid>.reported` does not. With several, the lowest PID.
/// Reading does not report it.
pub fn reached(markers: &Path, point: &str) -> Option<u32> {
    let entries = match fs::read_dir(markers) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => panic!("cannot read fault markers in {markers:?}: {error}"),
    };
    let names: Vec<_> = entries
        .map(|entry| entry.expect("read a fault marker").file_name())
        .collect();
    let pids = |suffix: &str| -> Vec<u32> {
        names
            .iter()
            .filter_map(|name| {
                name.to_str()?
                    .strip_prefix(point)?
                    .strip_prefix('.')?
                    .strip_suffix(suffix)?
                    .parse()
                    .ok()
            })
            .collect()
    };
    let reported = pids(".reported");
    pids(".reached")
        .into_iter()
        .filter(|pid| !reported.contains(pid))
        .min()
}

/// Records that the process `pid` has been reported at `point`, so that no
/// later wait returns it, even if another of its threads recreates the marker
/// before it dies.
fn report(markers: &Path, point: &str, pid: u32) -> u32 {
    let path = markers.join(format!("{point}.{pid}.reported"));
    fs::write(&path, b"")
        .unwrap_or_else(|error| panic!("cannot record fault marker {path:?}: {error}"));
    pid
}

fn unreached(markers: &Path, point: &str, timeout: Duration) -> ! {
    let present: Vec<_> = fs::read_dir(markers)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok().map(|entry| entry.file_name()))
                .collect()
        })
        .unwrap_or_default();
    panic!(
        "no process reached fault point {point} within {timeout:?}; markers in {markers:?}: \
         {present:?}"
    )
}

/// Waits for a process that [`reached`] `point` and reports it, returning its
/// PID. Panics after `timeout`, listing the markers that do exist.
///
/// Each process is returned once per point. A marker outlives its process,
/// so a test that kills a paused daemon and starts another with the same
/// markers directory waits for the new one rather than finding the old one.
/// A process the test kills without waiting for it here leaves an unreported
/// marker that the next wait would return: give the next process a new
/// markers directory. A later process that happens to get a reported PID is
/// never reported, and the wait times out.
pub async fn wait_reached(markers: &Path, point: &str, timeout: Duration) -> u32 {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(pid) = reached(markers, point) {
            return report(markers, point, pid);
        }
        if Instant::now() >= deadline {
            unreached(markers, point, timeout);
        }
        tokio::time::sleep(POLL).await;
    }
}

/// [`wait_reached`] for a test without an asynchronous runtime.
pub fn wait_reached_blocking(markers: &Path, point: &str, timeout: Duration) -> u32 {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(pid) = reached(markers, point) {
            return report(markers, point, pid);
        }
        if Instant::now() >= deadline {
            unreached(markers, point, timeout);
        }
        std::thread::sleep(POLL);
    }
}
