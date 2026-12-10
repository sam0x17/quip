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
}

impl NvidiaGpu {
    pub(super) fn select() -> Result<Self, LlamaError> {
        let inventory = query(DEVICE_FIELDS).map_err(|_| LlamaError::GpuUnavailable)?;
        let uuid = inventory
            .lines()
            .filter_map(qualified_device)
            .min()
            .ok_or(LlamaError::GpuUnavailable)?;
        Ok(Self { uuid: uuid.into() })
    }

    pub(super) fn uuid(&self) -> &str {
        &self.uuid
    }

    pub(super) fn admit(&self, router_pid: u32) -> Result<(), String> {
        let query_failed = || String::from("could not verify NVIDIA GPU admission");
        let memory = fs::read_to_string("/proc/meminfo").map_err(|_| query_failed())?;
        if available_ram_kib(&memory).ok_or_else(query_failed)? < MINIMUM_AVAILABLE_RAM_KIB {
            return Err("llama.cpp needs 16 GiB of available system memory".into());
        }
        let applications =
            query("--query-compute-apps=gpu_uuid,pid").map_err(|_| query_failed())?;
        let group = i32::try_from(router_pid)
            .ok()
            .and_then(Pid::from_raw)
            .ok_or_else(query_failed)?;
        let busy = foreign_gpu_job(&applications, &self.uuid, |pid| {
            // An unobservable pid is conservatively treated as a foreign job.
            Pid::from_raw(pid).is_none_or(|pid| getpgid(Some(pid)).ok() != Some(group))
        })
        .ok_or_else(query_failed)?;
        if busy {
            return Err("another compute job is using the NVIDIA GPU".into());
        }
        Ok(())
    }

    /// Free memory on the selected GPU in MiB, for failure messages.
    pub(super) fn free_memory_mib(&self) -> Option<u64> {
        free_memory_mib(&query("--query-gpu=uuid,memory.free").ok()?, &self.uuid)
    }
}

fn free_memory_mib(rows: &str, uuid: &str) -> Option<u64> {
    rows.lines().find_map(|row| {
        let (device, free) = row.split_once(',')?;
        (device.trim() == uuid)
            .then(|| free.trim().parse().ok())
            .flatten()
    })
}

fn qualified_device(row: &str) -> Option<&str> {
    let fields: Vec<_> = row.split(',').map(str::trim).collect();
    let [uuid, model, capability, memory, driver] = fields.as_slice() else {
        return None;
    };
    (valid_uuid(uuid)
        && *model == "NVIDIA GeForce RTX 4090"
        && *capability == "8.9"
        && memory.parse::<u32>().ok()? >= 24_000
        && driver_version(driver)? >= MINIMUM_DRIVER)
        .then_some(uuid)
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

fn foreign_gpu_job(
    applications: &str,
    selected: &str,
    mut foreign: impl FnMut(i32) -> bool,
) -> Option<bool> {
    let mut busy = false;
    for row in applications
        .lines()
        .map(str::trim)
        .filter(|row| !row.is_empty())
    {
        let (uuid, pid) = row.split_once(',')?;
        let uuid = uuid.trim();
        if !valid_uuid(uuid) {
            return None;
        }
        let pid: i32 = pid.trim().parse().ok()?;
        if pid <= 0 {
            return None;
        }
        busy |= uuid == selected && foreign(pid);
    }
    Some(busy)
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
    fn foreign_gpu_jobs_block_admission_but_our_worker_and_other_devices_do_not() {
        let busy = format!("{OTHER}, 222\n{SELECTED}, 333\n{SELECTED}, 444\n");
        let owned = format!("{OTHER}, 222\n{SELECTED}, 333\n");
        assert_eq!(
            foreign_gpu_job(&busy, SELECTED, |pid| pid != 333),
            Some(true)
        );
        assert_eq!(
            foreign_gpu_job(&owned, SELECTED, |pid| pid != 333),
            Some(false)
        );
        assert_eq!(foreign_gpu_job("", SELECTED, |_| false), Some(false));
    }

    #[test]
    fn unparseable_gpu_process_status_fails_closed() {
        for row in ["Failed to query", "N/A, 123", "GPU-, 123", "GPU-1, -1"] {
            assert_eq!(foreign_gpu_job(row, SELECTED, |_| false), None);
        }
    }

    #[test]
    fn selects_only_the_supported_cuda_profile() {
        let valid = format!("{SELECTED}, NVIDIA GeForce RTX 4090, 8.9, 24564, 595.91.07");
        assert_eq!(qualified_device(&valid), Some(SELECTED));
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
