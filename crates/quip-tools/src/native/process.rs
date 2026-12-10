//! Process liveness by recorded identity.
//!
//! A daemon that restarts is no longer the parent of the commands it started,
//! so it cannot wait for them. It compares what it recorded at spawn, the
//! process start and boot identities, with what now runs under the PID. This
//! is the minimal check a detached shell job needs to re-attach after a
//! restart; it has the shape of the failure matrix's `Liveness`.

use quip_types::ProcessIdentity;
use rustix::process::{Pid, Signal, kill_process_group};
use std::io;

/// What runs under a recorded process identity now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Liveness {
    /// The recorded process is still running.
    Running,
    /// The recorded process exited. An unreaped zombie counts as exited.
    Exited,
    /// Another process now holds the PID.
    Reused,
    /// The host rebooted since the process was recorded.
    Rebooted,
    /// The process could not be inspected.
    Unknown(String),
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

/// Whether the process `recorded` names still runs.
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

/// Kill the process group of `recorded`, only while its leader is still the
/// recorded process: a running leader, or one that exited but is not yet
/// reaped, keeps the group ID reserved. Returns whether it signaled.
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
        Probe::Zombie => true,
        #[cfg(target_os = "macos")]
        Probe::Foreign => false,
    };
    if !reserved {
        return Ok(false);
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
    use std::io::Read;
    let file = match std::fs::File::open(format!("/proc/{}/stat", pid.as_raw_nonzero())) {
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
    use std::io::Read;
    let mut boot = String::new();
    std::fs::File::open("/proc/sys/kernel/random/boot_id")?
        .take(129)
        .read_to_string(&mut boot)?;
    let boot = boot.trim();
    if boot.is_empty() || boot.len() > 128 {
        return Err(io::Error::other("boot identity is invalid"));
    }
    Ok(boot.into())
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
