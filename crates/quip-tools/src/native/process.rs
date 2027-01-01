//! Process liveness by recorded identity.
//!
//! A daemon that restarts is no longer the parent of the commands it started,
//! so it cannot wait for them. It compares what it recorded at spawn, the
//! process start and boot identities, with what now runs under the PID.
//! Use [`ProcessInspector`] to describe interrupted operations. Detached
//! jobs have a separate policy for draining output from an unreaped child.

use quip_types::ProcessIdentity;
use rustix::process::{Pid, Signal, kill_process_group};
use std::io;

/// What runs under a recorded process identity now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Liveness {
    /// The recorded process is still running.
    Running,
    /// The recorded process exited.
    Exited,
    /// Another process now holds the PID.
    Reused,
    /// The host rebooted since the process was recorded.
    Rebooted,
    /// The process could not be inspected.
    Unknown(String),
}

/// Read-only evidence for an interrupted operation. A process ending does
/// not say whether it changed the checkout.
pub trait ProcessInspector: Send + Sync {
    /// The live identity, `None` if absent, or an error if inconclusive.
    fn identity(&self, pid: u32) -> io::Result<Option<ProcessIdentity>>;

    /// Distinguish a missing process after a reboot from an ordinary exit.
    fn boot_identity(&self) -> io::Result<String> {
        current_boot()
    }

    fn liveness(&self, recorded: &ProcessIdentity) -> Liveness {
        match self.identity(recorded.pid) {
            Ok(Some(now)) if now.boot_identity != recorded.boot_identity => Liveness::Rebooted,
            Ok(Some(now)) if now.start_identity != recorded.start_identity => Liveness::Reused,
            Ok(Some(_)) => Liveness::Running,
            Ok(None) => match self.boot_identity() {
                Ok(boot) if boot != recorded.boot_identity => Liveness::Rebooted,
                Ok(_) => Liveness::Exited,
                Err(error) => Liveness::Unknown(error.to_string()),
            },
            Err(error) => Liveness::Unknown(error.to_string()),
        }
    }
}

/// Inspects process metadata without signaling the process or its group.
#[cfg_attr(target_os = "macos", derive(Default))]
pub struct SystemInspector {
    #[cfg(target_os = "linux")]
    proc_root: std::path::PathBuf,
}

#[cfg(target_os = "linux")]
impl Default for SystemInspector {
    fn default() -> Self {
        Self::with_proc_root("/proc")
    }
}

#[cfg(target_os = "linux")]
impl SystemInspector {
    /// Read process and boot data from the same proc filesystem.
    pub fn with_proc_root(root: impl Into<std::path::PathBuf>) -> Self {
        Self {
            proc_root: root.into(),
        }
    }
}

impl SystemInspector {
    fn inspect(&self, pid: u32) -> io::Result<Probe> {
        let raw = valid_pid(pid).ok_or_else(|| io::Error::other("invalid process ID"))?;
        #[cfg(target_os = "linux")]
        let observed = linux_probe(raw, &self.proc_root)?;
        #[cfg(target_os = "macos")]
        let observed = inspect_macos(raw)?;
        // The process can disappear before its stat is read. If a PID
        // directory still exists, absence of the file is inconclusive.
        #[cfg(target_os = "linux")]
        if matches!(observed, Probe::Gone) && self.proc_root.join(pid.to_string()).try_exists()? {
            return Err(io::Error::other("process stat is unavailable"));
        }
        Ok(observed)
    }

    /// Only a definite exit can trigger the guard's cleanup. In particular,
    /// a failed BSDInfo lookup plus a successful signal zero on Darwin
    /// does not prove the command is a zombie.
    pub(super) fn job_ended(&self, job: &ProcessIdentity) -> bool {
        let ended = match self.inspect(job.pid) {
            Ok(Probe::Live(start)) => start != job.start_identity,
            Ok(Probe::Gone | Probe::Exited(_)) => true,
            _ => false,
        };
        ended
            && self
                .boot_identity()
                .is_ok_and(|boot| boot == job.boot_identity)
    }
}

impl ProcessInspector for SystemInspector {
    fn identity(&self, pid: u32) -> io::Result<Option<ProcessIdentity>> {
        match self.inspect(pid)? {
            Probe::Live(start_identity) => Ok(Some(ProcessIdentity {
                pid,
                start_identity,
                boot_identity: self.boot_identity()?,
                // A receipt need not name a process group leader.
                process_group: None,
            })),
            Probe::Gone => Ok(None),
            _ => Err(io::Error::other("process identity is unavailable")),
        }
    }

    #[cfg(target_os = "linux")]
    fn boot_identity(&self) -> io::Result<String> {
        linux_boot(&self.proc_root)
    }
}

/// The running host's boot identity, as process identities record it.
pub fn current_boot() -> io::Result<String> {
    platform_boot()
}

/// The identity of the live process `pid` with its own process group, or
/// `None` when no live process has that PID.
pub fn identity(pid: u32) -> io::Result<Option<ProcessIdentity>> {
    let Some(raw) = valid_pid(pid) else {
        return Ok(None);
    };
    match probe(raw)? {
        Probe::Live(start_identity) => Ok(Some(ProcessIdentity {
            pid,
            start_identity,
            boot_identity: current_boot()?,
            process_group: Some(pid),
        })),
        Probe::Exited(_) | Probe::Gone => Ok(None),
        #[cfg(target_os = "macos")]
        Probe::Zombie | Probe::Foreign => Ok(None),
    }
}

/// Whether a detached shell job still runs. Its output can be collected
/// when it exits, even before its parent reaps it.
pub fn liveness(recorded: &ProcessIdentity) -> Liveness {
    match current_boot() {
        Ok(boot) if boot != recorded.boot_identity => return Liveness::Rebooted,
        Ok(_) => {}
        Err(error) => return Liveness::Unknown(error.to_string()),
    }
    let Some(pid) = valid_pid(recorded.pid) else {
        return Liveness::Unknown("the recorded PID is invalid".into());
    };
    match probe(pid) {
        Ok(Probe::Live(start)) if start == recorded.start_identity => Liveness::Running,
        Ok(Probe::Live(_)) => Liveness::Reused,
        #[cfg(target_os = "macos")]
        Ok(Probe::Foreign) => Liveness::Reused,
        Ok(Probe::Exited(start)) if start != recorded.start_identity => Liveness::Reused,
        Ok(Probe::Exited(_) | Probe::Gone) => Liveness::Exited,
        #[cfg(target_os = "macos")]
        Ok(Probe::Zombie) => Liveness::Exited,
        Err(error) => Liveness::Unknown(error.to_string()),
    }
}

/// A detached job can still own the workspace after its shell exits. A
/// guarded job has a separate group leader, reaped by the guard only after
/// it has stopped the shell's descendants, including ones with no output.
/// Observe that reservation without extending our authority to signal it.
pub fn job_liveness(recorded: &ProcessIdentity) -> Liveness {
    let state = liveness(recorded);
    let Some(group) = recorded.process_group.filter(|&id| id != recorded.pid) else {
        return state;
    };
    if !matches!(state, Liveness::Exited | Liveness::Reused) {
        return state;
    }
    // The ordinary exit probe can include an inconclusive Darwin lookup.
    if state == Liveness::Exited && !SystemInspector::default().job_ended(recorded) {
        return Liveness::Unknown("waiting for the shell to exit".into());
    }
    let Some(leader) = valid_pid(group) else {
        return Liveness::Unknown("the recorded process group is invalid".into());
    };
    match process_group(leader) {
        Ok(current) if current != leader => state, // PID reused outside the group
        Err(rustix::io::Errno::SRCH) => state,
        Err(error) => Liveness::Unknown(error.to_string()),
        Ok(_) => match probe(leader) {
            Ok(Probe::Gone) => state,
            // A group ID can be recycled during an outage. The placeholder
            // is always started before the shell. Equal ticks prove nothing.
            Ok(Probe::Live(start) | Probe::Exited(start))
                if started_later(&start, &recorded.start_identity) =>
            {
                state
            }
            Err(error) => Liveness::Unknown(error.to_string()),
            _ => match super::shell::group_idle(leader) {
                Ok(true) => state,
                Ok(false) => Liveness::Running,
                Err(error) => Liveness::Unknown(error.to_string()),
            },
        },
    }
}

fn started_later(observed: &str, recorded: &str) -> bool {
    fn stamp(value: &str) -> Option<(u64, u64)> {
        #[cfg(target_os = "linux")]
        {
            Some((value.strip_prefix("linux-start-ticks:")?.parse().ok()?, 0))
        }
        #[cfg(target_os = "macos")]
        {
            let (seconds, micros) = value.strip_prefix("macos-start:")?.split_once(':')?;
            Some((seconds.parse().ok()?, micros.parse().ok()?))
        }
    }
    matches!((stamp(observed), stamp(recorded)), (Some(a), Some(b)) if a > b)
}

/// Signal the recorded process group only while the recorded command
/// still belongs to it. A detached command can outlive the separate
/// leader that reserved its group. Returns whether it signaled.
pub fn kill_group(recorded: &ProcessIdentity) -> io::Result<bool> {
    let group = recorded.process_group.unwrap_or(recorded.pid);
    let Some(group) = valid_pid(group) else {
        return Err(io::Error::other("the recorded process group is invalid"));
    };
    let Some(pid) = valid_pid(recorded.pid) else {
        return Err(io::Error::other("the recorded PID is invalid"));
    };
    if current_boot()? != recorded.boot_identity {
        return Ok(false);
    }
    let reserved = match probe(pid)? {
        Probe::Live(start) | Probe::Exited(start) => start == recorded.start_identity,
        Probe::Gone => false,
        #[cfg(target_os = "macos")]
        Probe::Zombie => pid == group,
        #[cfg(target_os = "macos")]
        Probe::Foreign => false,
    };
    if !reserved {
        return Ok(false);
    }
    if group != pid {
        // After a guarded job detaches, its original group is reserved
        // only while it has members. A command can leave that group.
        match process_group(pid) {
            Ok(current) if current == group => {}
            Ok(_) | Err(rustix::io::Errno::SRCH) => return Ok(false),
            Err(error) => return Err(error.into()),
        }
    }
    match kill_process_group(group, Signal::KILL) {
        Ok(()) => Ok(true),
        Err(rustix::io::Errno::SRCH) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// A Linux client can inherit a group whose leader is outside the PID
/// namespace. The kernel returns zero in that case, even for a live peer.
/// Keep the signed result until we can represent it as a positive ID.
#[cfg(target_os = "linux")]
pub(super) fn process_group(pid: Pid) -> rustix::io::Result<Pid> {
    use nix::unistd::{Pid as RawPid, getpgid};
    checked_group(getpgid(Some(RawPid::from_raw(pid.as_raw_pid()))))
}

#[cfg(target_os = "linux")]
fn checked_group(result: nix::Result<nix::unistd::Pid>) -> rustix::io::Result<Pid> {
    use rustix::io::Errno;
    let group = result.map_err(|err| match err {
        nix::errno::Errno::UnknownErrno => Errno::IO,
        _ => Errno::from_raw_os_error(err as i32),
    })?;
    // An unobservable group is inconclusive. Only ESRCH means the PID is gone.
    Pid::from_raw(group.as_raw().max(0)).ok_or(Errno::INVAL)
}

#[cfg(target_os = "macos")]
pub(super) fn process_group(pid: Pid) -> rustix::io::Result<Pid> {
    rustix::process::getpgid(Some(pid))
}

fn valid_pid(pid: u32) -> Option<Pid> {
    i32::try_from(pid).ok().and_then(Pid::from_raw)
}

/// What a PID names now.
enum Probe {
    /// A running process with this start identity.
    Live(String),
    /// An exited, unreaped process with this start identity.
    Exited(String),
    /// An exited, unreaped process whose start identity is unavailable:
    /// Darwin has no process information for one. Linux reads a zombie's
    /// start from its stat.
    #[cfg(target_os = "macos")]
    Zombie,
    /// A process another user owns, whose information Darwin withholds.
    /// Linux reads another user's stat as it does its own.
    #[cfg(target_os = "macos")]
    Foreign,
    /// No process.
    Gone,
}

#[cfg(target_os = "linux")]
fn probe(pid: Pid) -> io::Result<Probe> {
    linux_probe(pid, std::path::Path::new("/proc"))
}

#[cfg(target_os = "linux")]
fn linux_probe(pid: Pid, root: &std::path::Path) -> io::Result<Probe> {
    use std::io::Read;
    let file = match std::fs::File::open(root.join(pid.as_raw_nonzero().to_string()).join("stat")) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Probe::Gone),
        Err(error) => return Err(error),
    };
    let mut stat = Vec::new();
    match file.take(16_385).read_to_end(&mut stat) {
        Ok(_) => {}
        // The process was reaped between open and read.
        Err(error) if error.raw_os_error() == Some(rustix::io::Errno::SRCH.raw_os_error()) => {
            return Ok(Probe::Gone);
        }
        Err(error) => return Err(error),
    }
    if stat.len() > 16_384 {
        return Err(io::Error::other("process stat exceeds its limit"));
    }
    let stat = super::shell::parse_linux_stat(&stat)?;
    let start = linux_start(stat.start_ticks);
    // A zombie main thread can still have live worker threads.
    Ok(if stat.threads <= 1 && matches!(stat.state, b'Z' | b'X') {
        Probe::Exited(start)
    } else {
        Probe::Live(start)
    })
}

#[cfg(target_os = "linux")]
pub(super) fn linux_start(ticks: u64) -> String {
    format!("linux-start-ticks:{ticks}")
}

#[cfg(target_os = "linux")]
fn platform_boot() -> io::Result<String> {
    linux_boot(std::path::Path::new("/proc"))
}

#[cfg(target_os = "linux")]
fn linux_boot(root: &std::path::Path) -> io::Result<String> {
    use std::io::Read;
    let mut boot = String::new();
    std::fs::File::open(root.join("sys/kernel/random/boot_id"))?
        .take(129)
        .read_to_string(&mut boot)?;
    let boot = boot.trim();
    if boot.is_empty() || boot.len() > 128 {
        return Err(io::Error::other("boot identity is invalid"));
    }
    Ok(boot.into())
}

#[cfg(target_os = "macos")]
fn inspect_macos(pid: Pid) -> io::Result<Probe> {
    let raw = pid.as_raw_nonzero().get();
    match libproc::proc_pid::pidinfo::<libproc::bsd_info::BSDInfo>(raw, 0) {
        Ok(info) if info.pbi_uid != rustix::process::geteuid().as_raw() => {
            Err(io::ErrorKind::PermissionDenied.into())
        }
        Ok(info) if info.pbi_status == 5 => Ok(Probe::Exited(macos_start(
            info.pbi_start_tvsec,
            info.pbi_start_tvusec,
        ))),
        Ok(info) if info.pbi_start_tvsec == 0 => Ok(Probe::Zombie),
        Ok(info) => Ok(Probe::Live(macos_start(
            info.pbi_start_tvsec,
            info.pbi_start_tvusec,
        ))),
        Err(message) => {
            // libproc 0.15 returns a string containing the captured errno.
            // Never infer absence from a translated message or stale errno.
            let code = message
                .split_once(", errno = ")
                .and_then(|(_, rest)| rest.split_once(','))
                .and_then(|(number, _)| number.parse::<i32>().ok())
                .ok_or_else(|| io::Error::other("process identity is unavailable"))?;
            if code == rustix::io::Errno::SRCH.raw_os_error() {
                return match rustix::process::getpgid(Some(pid)) {
                    Ok(_) => Ok(Probe::Zombie),
                    Err(rustix::io::Errno::SRCH) => Ok(Probe::Gone),
                    Err(error) => Err(error.into()),
                };
            }
            Err(io::Error::from_raw_os_error(code))
        }
    }
}

#[cfg(target_os = "macos")]
fn probe(pid: Pid) -> io::Result<Probe> {
    let raw = pid.as_raw_nonzero().get();
    match libproc::proc_pid::pidinfo::<libproc::bsd_info::BSDInfo>(raw, 0) {
        Ok(info) if info.pbi_start_tvsec != 0 => {
            let start = macos_start(info.pbi_start_tvsec, info.pbi_start_tvusec);
            // Darwin sys/proc.h: SZOMB.
            Ok(if info.pbi_status == 5 {
                Probe::Exited(start)
            } else {
                Probe::Live(start)
            })
        }
        // Darwin returns no BSDInfo for an exited, unreaped process. A
        // process that still accepts a null signal but has no BSDInfo is one.
        _ => match rustix::process::test_kill_process(pid) {
            Ok(()) => Ok(Probe::Zombie),
            Err(rustix::io::Errno::PERM) => Ok(Probe::Foreign),
            Err(rustix::io::Errno::SRCH) => Ok(Probe::Gone),
            Err(error) => Err(error.into()),
        },
    }
}

#[cfg(target_os = "macos")]
pub(super) fn macos_start(seconds: u64, microseconds: u64) -> String {
    format!("macos-start:{seconds}:{microseconds}")
}

#[cfg(target_os = "macos")]
fn platform_boot() -> io::Result<String> {
    use sysctl::Sysctl;
    let boot = sysctl::Ctl::new("kern.bootsessionuuid")
        .and_then(|ctl| ctl.value_string())
        .map_err(|_| io::Error::other("boot identity is unavailable"))?;
    let boot = boot.trim();
    if boot.is_empty() || boot.len() > 128 {
        return Err(io::Error::other("boot identity is invalid"));
    }
    Ok(boot.into())
}

/// The start and boot identities of the live process `pid`, as a spawn
/// records them.
pub(super) fn platform_identity(pid: i32) -> io::Result<(String, String)> {
    let pid = Pid::from_raw(pid).ok_or_else(|| io::Error::other("invalid process ID"))?;
    match probe(pid)? {
        Probe::Live(start) => Ok((start, current_boot()?)),
        _ => Err(io::Error::other("process start identity is unavailable")),
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use nix::unistd::Pid as RawPid;
    use rustix::io::Errno;

    #[test]
    fn an_unmapped_group_is_neither_a_signal_target_nor_a_missing_process() {
        for id in [0, -1] {
            assert_eq!(checked_group(Ok(RawPid::from_raw(id))), Err(Errno::INVAL));
        }
        assert_eq!(
            checked_group(Err(nix::errno::Errno::UnknownErrno)),
            Err(Errno::IO)
        );
        assert_eq!(
            checked_group(Err(nix::errno::Errno::ESRCH)),
            Err(Errno::SRCH)
        );
        assert_eq!(
            checked_group(Err(nix::errno::Errno::EPERM)),
            Err(Errno::PERM)
        );
        assert_eq!(
            checked_group(Ok(RawPid::from_raw(17)))
                .unwrap()
                .as_raw_pid(),
            17
        );
    }
}
