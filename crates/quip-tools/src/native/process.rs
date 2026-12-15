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

impl ProcessInspector for SystemInspector {
    fn identity(&self, pid: u32) -> io::Result<Option<ProcessIdentity>> {
        let raw = valid_pid(pid).ok_or_else(|| io::Error::other("invalid process ID"))?;
        #[cfg(target_os = "linux")]
        let observed = linux_probe(raw, &self.proc_root)?;
        #[cfg(target_os = "macos")]
        let observed = inspect_macos(raw)?;
        match observed {
            Probe::Live(start_identity) => Ok(Some(ProcessIdentity {
                pid,
                start_identity,
                boot_identity: self.boot_identity()?,
                // A receipt need not name a process group leader.
                process_group: None,
            })),
            // The process can disappear before its stat is read. If a PID
            // directory still exists, absence of the file is inconclusive.
            #[cfg(target_os = "linux")]
            Probe::Gone if self.proc_root.join(pid.to_string()).try_exists()? => {
                Err(io::Error::other("process stat is unavailable"))
            }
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
        match rustix::process::getpgid(Some(pid)) {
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
    Ok(if matches!(stat.state, b'Z' | b'X') {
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
        Ok(info) if info.pbi_start_tvsec == 0 || info.pbi_status == 5 => Ok(Probe::Zombie),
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
