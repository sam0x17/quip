use super::LlamaError;
use rustix::process::{Pid, getpgid};
use std::{
    fs, io,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const NVIDIA_SMI: &str = "/usr/bin/nvidia-smi";
const QUERY_TIMEOUT: Duration = Duration::from_secs(2);
const MINIMUM_DRIVER: [u32; 3] = [570, 124, 6];
const MINIMUM_AVAILABLE_RAM_KIB: u64 = 16 * 1024 * 1024;
const DEVICE_FIELDS: &str = "--query-gpu=uuid,name,compute_cap,memory.total,driver_version";

pub(super) struct NvidiaGpu {
    uuid: String,
    driver: String,
}

/// One compute process on the selected GPU.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ComputeApp {
    pub pid: u32,
    /// The process's command name, when it is visible to Quip.
    pub name: Option<String>,
    /// Its GPU memory in MiB, when the driver reports it.
    pub used_mib: Option<u64>,
}

/// Host and GPU facts for one dispatch decision, read without creating a CUDA
/// context.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct GpuState {
    pub available_ram_kib: u64,
    /// Free memory on the selected GPU.
    pub free_mib: u64,
    /// Compute processes in the router's process group: its worker.
    pub owned: Vec<ComputeApp>,
    /// Every other compute process on the selected GPU.
    pub foreign: Vec<ComputeApp>,
}

impl GpuState {
    /// The VRAM of the router's worker with this PID, in MiB.
    pub fn worker_mib(&self, pid: u32) -> Option<u64> {
        self.owned
            .iter()
            .find(|app| app.pid == pid)
            .and_then(|app| app.used_mib)
    }
}

impl NvidiaGpu {
    pub(super) fn select() -> Result<Self, LlamaError> {
        let inventory = query(DEVICE_FIELDS).map_err(|_| LlamaError::GpuUnavailable)?;
        let (uuid, driver) = inventory
            .lines()
            .filter_map(qualified_device)
            .min()
            .ok_or(LlamaError::GpuUnavailable)?;
        Ok(Self {
            uuid: uuid.into(),
            driver: driver.into(),
        })
    }

    pub(super) fn uuid(&self) -> &str {
        &self.uuid
    }

    pub(super) fn driver(&self) -> &str {
        &self.driver
    }

    pub(super) fn admit(&self, router_pid: u32) -> Result<(), String> {
        let state = self.state(router_pid)?;
        if state.available_ram_kib < MINIMUM_AVAILABLE_RAM_KIB {
            return Err("llama.cpp needs 16 GiB of available system memory".into());
        }
        if !state.foreign.is_empty() {
            return Err("another compute job is using the NVIDIA GPU".into());
        }
        Ok(())
    }

    /// Available system memory, free GPU memory and the compute processes on
    /// the selected GPU, split by whether they belong to the router's process
    /// group. Any unreadable fact fails the whole reading.
    pub(super) fn state(&self, router_pid: u32) -> Result<GpuState, String> {
        let query_failed = || String::from("could not verify NVIDIA GPU admission");
        let memory = fs::read_to_string("/proc/meminfo").map_err(|_| query_failed())?;
        let available_ram_kib = available_ram_kib(&memory).ok_or_else(query_failed)?;
        let free_mib = free_memory_mib(
            &query("--query-gpu=uuid,memory.free").map_err(|_| query_failed())?,
            &self.uuid,
        )
        .ok_or_else(query_failed)?;
        let applications =
            query("--query-compute-apps=gpu_uuid,pid,used_memory").map_err(|_| query_failed())?;
        let group = i32::try_from(router_pid)
            .ok()
            .and_then(Pid::from_raw)
            .ok_or_else(query_failed)?;
        let (mut owned, mut foreign) = (Vec::new(), Vec::new());
        for (pid, used_mib) in compute_apps(&applications, &self.uuid).ok_or_else(query_failed)? {
            // An unobservable pid is conservatively treated as a foreign job.
            let ours = i32::try_from(pid)
                .ok()
                .and_then(Pid::from_raw)
                .is_some_and(|pid| getpgid(Some(pid)).ok() == Some(group));
            if ours {
                owned.push(ComputeApp {
                    pid,
                    name: None,
                    used_mib,
                });
            } else {
                foreign.push(ComputeApp {
                    pid,
                    name: process_name(pid),
                    used_mib,
                });
            }
        }
        Ok(GpuState {
            available_ram_kib,
            free_mib,
            owned,
            foreign,
        })
    }
}

/// A process's command name from `/proc`, with anything but printable ASCII
/// replaced. Processes in other PID namespaces have none.
fn process_name(pid: u32) -> Option<String> {
    let name = fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let name: String = name
        .trim_end_matches('\n')
        .chars()
        .take(16)
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '?'
            }
        })
        .collect();
    (!name.is_empty()).then_some(name)
}

fn free_memory_mib(rows: &str, uuid: &str) -> Option<u64> {
    rows.lines().find_map(|row| {
        let (device, free) = row.split_once(',')?;
        (device.trim() == uuid)
            .then(|| free.trim().parse().ok())
            .flatten()
    })
}

/// The UUID and driver version of a supported device row.
fn qualified_device(row: &str) -> Option<(&str, &str)> {
    let fields: Vec<_> = row.split(',').map(str::trim).collect();
    let [uuid, model, capability, memory, driver] = fields.as_slice() else {
        return None;
    };
    (valid_uuid(uuid)
        && *model == "NVIDIA GeForce RTX 4090"
        && *capability == "8.9"
        && memory.parse::<u32>().ok()? >= 24_000
        && driver_version(driver)? >= MINIMUM_DRIVER)
        .then_some((uuid, driver))
}

fn driver_version(version: &str) -> Option<[u32; 3]> {
    let mut parts = version.split('.');
    let version = [
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next().unwrap_or("0").parse().ok()?,
    ];
    parts.next().is_none().then_some(version)
}

fn available_ram_kib(meminfo: &str) -> Option<u64> {
    let available = meminfo
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:"))?;
    let mut fields = available.split_whitespace();
    let value = fields.next()?.parse().ok()?;
    (fields.next() == Some("kB") && fields.next().is_none()).then_some(value)
}

fn valid_uuid(uuid: &str) -> bool {
    uuid.strip_prefix("GPU-").is_some_and(|value| {
        value.len() == 36
            && value
                .bytes()
                .enumerate()
                .all(|(position, byte)| match position {
                    8 | 13 | 18 | 23 => byte == b'-',
                    _ => byte.is_ascii_hexdigit(),
                })
    })
}

/// The compute processes on the selected GPU with their memory in MiB, or
/// `None` when any row is unreadable.
fn compute_apps(applications: &str, selected: &str) -> Option<Vec<(u32, Option<u64>)>> {
    let mut apps = Vec::new();
    for row in applications
        .lines()
        .map(str::trim)
        .filter(|row| !row.is_empty())
    {
        let mut fields = row.split(',').map(str::trim);
        let (uuid, pid, used) = (fields.next()?, fields.next()?, fields.next()?);
        if fields.next().is_some() || !valid_uuid(uuid) {
            return None;
        }
        let pid: u32 = pid.parse().ok().filter(|pid| *pid > 0)?;
        // Some drivers cannot attribute memory to a process and print
        // `[N/A]` or `[Not Supported]`.
        let used = match used.parse() {
            Ok(used) => Some(used),
            Err(_) if used.starts_with('[') && used.ends_with(']') => None,
            Err(_) => return None,
        };
        if uuid == selected {
            apps.push((pid, used));
        }
    }
    Some(apps)
}

fn query(fields: &str) -> io::Result<String> {
    let mut child = Command::new(NVIDIA_SMI)
        .env_clear()
        .env("LANG", "C")
        .args([fields, "--format=csv,noheader,nounits"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + QUERY_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                return Err(io::Error::other("nvidia-smi query failed"));
            }
            let result = child.wait_with_output()?;
            return String::from_utf8(result.stdout).map_err(io::Error::other);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "nvidia-smi query timed out",
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SELECTED: &str = "GPU-00000001-2345-6789-abcd-ef0123456789";
    const OTHER: &str = "GPU-00000002-2345-6789-abcd-ef0123456789";

    #[test]
    fn compute_processes_are_read_for_the_selected_device_with_their_memory() {
        let rows = format!("{OTHER}, 222, 900\n{SELECTED}, 333, 22944\n{SELECTED}, 444, [N/A]\n");
        assert_eq!(
            compute_apps(&rows, SELECTED),
            Some(vec![(333, Some(22_944)), (444, None)])
        );
        assert_eq!(compute_apps("", SELECTED), Some(Vec::new()));
    }

    #[test]
    fn unparseable_gpu_process_status_fails_closed() {
        for row in [
            "Failed to query",
            "N/A, 123, 5",
            "GPU-, 123, 5",
            &format!("{SELECTED}, -1, 5"),
            &format!("{SELECTED}, 0, 5"),
            &format!("{SELECTED}, 123"),
            &format!("{SELECTED}, 123, 5, 6"),
            &format!("{SELECTED}, 123, lots"),
        ] {
            assert_eq!(compute_apps(row, SELECTED), None, "{row}");
        }
    }

    #[test]
    fn selects_only_the_supported_cuda_profile() {
        let valid = format!("{SELECTED}, NVIDIA GeForce RTX 4090, 8.9, 24564, 595.91.07");
        assert_eq!(qualified_device(&valid), Some((SELECTED, "595.91.07")));
        for invalid in [
            valid.replace("RTX 4090", "RTX 4090 Laptop GPU"),
            valid.replace("24564", "23999"),
            valid.replace("8.9", "9.0"),
            valid.replace("595.91.07", "570.124.05"),
            valid.replace("595.91.07", "N/A"),
        ] {
            assert_eq!(qualified_device(&invalid), None, "{invalid}");
        }
    }

    #[test]
    fn free_memory_is_read_for_the_selected_device_only() {
        let rows = "GPU-other, 20000\nGPU-selected, 1162\n";
        assert_eq!(free_memory_mib(rows, "GPU-selected"), Some(1162));
        assert_eq!(free_memory_mib(rows, "GPU-missing"), None);
        assert_eq!(free_memory_mib("GPU-selected, [N/A]", "GPU-selected"), None);
    }

    #[test]
    fn admission_reads_available_memory_in_kibibytes() {
        assert_eq!(
            available_ram_kib("MemTotal: 2561234 kB\nMemAvailable:   2097152 kB\n"),
            Some(2_097_152)
        );
        assert_eq!(available_ram_kib("MemAvailable: 3 GB"), None);
        assert_eq!(available_ram_kib("MemFree: 2 kB"), None);
    }
}
