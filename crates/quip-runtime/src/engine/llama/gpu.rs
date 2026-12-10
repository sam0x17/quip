use super::LlamaError;
use crate::capacity::grouped;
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

/// What the host allows a dispatch to do now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Admission {
    Admit,
    /// Wait and look again; the message says what Quip waits for.
    Wait(String),
    /// A condition Quip does not wait out.
    Refuse(String),
}

/// The free GPU memory a load needs: the worker's expected VRAM plus the
/// reserve.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct LoadNeed {
    pub context_tokens: u32,
    pub mib: u64,
    /// The need comes from a measured full load. Without one it covers only
    /// the weights, the projector, an overhead and the reserve, a lower bound
    /// that leaves out the KV cache.
    pub measured: bool,
}

/// At most this many foreign compute processes are named in a message.
const LISTED_PROCESSES: usize = 4;

/// Decide a dispatch from one reading. `need` is set only when the dispatch
/// must load the model first. Quip never competes with another compute job,
/// and never starts a load the free GPU memory cannot hold.
pub(super) fn admission(state: &GpuState, need: Option<LoadNeed>) -> Admission {
    if state.available_ram_kib < MINIMUM_AVAILABLE_RAM_KIB {
        return Admission::Refuse("llama.cpp needs 16 GiB of available system memory".into());
    }
    let short = need.filter(|need| state.free_mib < need.mib);
    if state.foreign.is_empty() && short.is_none() {
        return Admission::Admit;
    }
    let mut message = match short {
        Some(need) if need.measured => format!(
            "GPU has {} MiB free; the {}-token context needs {} MiB.",
            grouped(state.free_mib),
            grouped(u64::from(need.context_tokens)),
            grouped(need.mib)
        ),
        Some(need) => format!(
            "GPU has {} MiB free; the weights and projector need at least {} MiB before the \
             {}-token context.",
            grouped(state.free_mib),
            grouped(need.mib),
            grouped(u64::from(need.context_tokens))
        ),
        None => String::from("Another compute job is using the GPU."),
    };
    if state.foreign.is_empty() {
        let releasing: u64 = state.owned.iter().filter_map(|app| app.used_mib).sum();
        if state.owned.is_empty() {
            message.push_str(
                " No compute process accounts for the memory in use: it is non-compute GPU \
                 memory use (display or graphics).",
            );
        } else {
            message.push_str(&format!(
                " The previous llama.cpp worker still holds {} MiB.",
                grouped(releasing)
            ));
        }
    }
    for app in state.foreign.iter().take(LISTED_PROCESSES) {
        message.push_str(&format!(" Process {}", app.pid));
        if let Some(name) = &app.name {
            message.push_str(&format!(" ({name})"));
        }
        match app.used_mib {
            Some(used) => message.push_str(&format!(" uses {} MiB.", grouped(used))),
            None => message.push_str(" is using the GPU."),
        }
    }
    if state.foreign.len() > LISTED_PROCESSES {
        message.push_str(&format!(
            " {} more compute processes are using the GPU.",
            state.foreign.len() - LISTED_PROCESSES
        ));
    }
    Admission::Wait(message)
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

    fn app(pid: u32, name: Option<&str>, used_mib: Option<u64>) -> ComputeApp {
        ComputeApp {
            pid,
            name: name.map(str::to_owned),
            used_mib,
        }
    }

    fn reading(free_mib: u64, foreign: Vec<ComputeApp>) -> GpuState {
        GpuState {
            available_ram_kib: MINIMUM_AVAILABLE_RAM_KIB,
            free_mib,
            owned: Vec::new(),
            foreign,
        }
    }

    const NEED: LoadNeed = LoadNeed {
        context_tokens: 184_320,
        mib: 23_968,
        measured: true,
    };

    #[test]
    fn a_load_waits_for_the_free_memory_it_needs() {
        assert_eq!(
            admission(&reading(23_968, vec![]), Some(NEED)),
            Admission::Admit
        );
        // A loaded model needs no free memory.
        assert_eq!(admission(&reading(1_122, vec![]), None), Admission::Admit);
        assert_eq!(
            admission(&reading(21_300, vec![]), Some(NEED)),
            Admission::Wait(
                "GPU has 21,300 MiB free; the 184,320-token context needs 23,968 MiB. No compute \
                 process accounts for the memory in use: it is non-compute GPU memory use \
                 (display or graphics)."
                    .into()
            )
        );
        // Without a measured load the need is only a lower bound.
        let weights = LoadNeed {
            mib: 18_757,
            measured: false,
            ..NEED
        };
        assert_eq!(
            admission(&reading(18_756, vec![]), Some(weights)),
            Admission::Wait(
                "GPU has 18,756 MiB free; the weights and projector need at least 18,757 MiB \
                 before the 184,320-token context. No compute process accounts for the memory \
                 in use: it is non-compute GPU memory use (display or graphics)."
                    .into()
            )
        );
        let mut exiting = reading(1_200, vec![]);
        exiting.owned = vec![app(7, None, Some(22_900))];
        assert_eq!(
            admission(&exiting, Some(NEED)),
            Admission::Wait(
                "GPU has 1,200 MiB free; the 184,320-token context needs 23,968 MiB. The previous \
                 llama.cpp worker still holds 22,900 MiB."
                    .into()
            )
        );
    }

    #[test]
    fn another_compute_job_is_waited_out_and_named() {
        let python = app(48_213, Some("python3"), Some(2_600));
        assert_eq!(
            admission(&reading(21_300, vec![python.clone()]), Some(NEED)),
            Admission::Wait(
                "GPU has 21,300 MiB free; the 184,320-token context needs 23,968 MiB. Process \
                 48213 (python3) uses 2,600 MiB."
                    .into()
            )
        );
        // Even a loaded model does not compete with it.
        assert_eq!(
            admission(&reading(20_000, vec![python, app(51, None, None)]), None),
            Admission::Wait(
                "Another compute job is using the GPU. Process 48213 (python3) uses 2,600 MiB. \
                 Process 51 is using the GPU."
                    .into()
            )
        );
        let many = (1..=6).map(|pid| app(pid, None, Some(10))).collect();
        let Admission::Wait(message) = admission(&reading(20_000, many), None) else {
            panic!("six compute jobs must wait");
        };
        assert!(message.contains("Process 4 uses 10 MiB."), "{message}");
        assert!(!message.contains("Process 5"), "{message}");
        assert!(
            message.ends_with(" 2 more compute processes are using the GPU."),
            "{message}"
        );
    }

    #[test]
    fn low_system_memory_is_refused_rather_than_waited_out() {
        let mut low = reading(24_000, vec![]);
        low.available_ram_kib = MINIMUM_AVAILABLE_RAM_KIB - 1;
        let refused = Admission::Refuse("llama.cpp needs 16 GiB of available system memory".into());
        assert_eq!(admission(&low, Some(NEED)), refused);
        assert_eq!(admission(&low, None), refused);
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
