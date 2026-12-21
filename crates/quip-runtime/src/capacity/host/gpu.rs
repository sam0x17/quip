//! NVIDIA GPUs and their compute processes, read through `nvidia-smi`
//! without creating a CUDA context.
//!
//! [`GpuInventory`] is the seam: the daemon's admission, the eligibility
//! check and the probe read GPUs only through it, so tests use fakes and a
//! later NVML reader can replace [`NvidiaSmi`] without touching them.

use super::command;
use std::{
    io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// The fixed `nvidia-smi` path, so `PATH` cannot redirect the query.
pub const NVIDIA_SMI: &str = "/usr/bin/nvidia-smi";
/// The fields eligibility needs. Every field here has existed since well
/// before the minimum driver, because nvidia-smi rejects the whole query when
/// it does not know one field.
const DEVICE_FIELDS: &str = "--query-gpu=uuid,name,compute_cap,memory.total,driver_version";
/// Fields that only refine eligibility or name a GPU for people. A failure
/// of this query leaves them unknown and never makes a GPU ineligible.
/// `index` and `pci.bus_id` are as old as the device query's fields, so
/// adding them cannot make the query fail on a supported driver.
const DETAIL_FIELDS: &str =
    "--query-gpu=uuid,compute_mode,mig.mode.current,display_active,index,pci.bus_id";
const FREE_FIELDS: &str = "--query-gpu=uuid,memory.free";
/// Free memory and utilization in one query, for a probe's 1 Hz samples.
/// `utilization.gpu` is as old as the other required fields.
const USAGE_FIELDS: &str = "--query-gpu=uuid,memory.free,utilization.gpu";
const USAGE_WITH_TEMPERATURE: &str = "--query-gpu=uuid,memory.free,utilization.gpu,temperature.gpu";
const APP_FIELDS: &str = "--query-compute-apps=gpu_uuid,pid,used_memory";
const FORMAT: &str = "--format=csv,noheader,nounits";

/// Reads NVIDIA GPUs and their compute processes.
pub trait GpuInventory: Send + Sync {
    /// Every GPU with the fields eligibility needs. Rows that do not parse
    /// are left out.
    fn devices(&self) -> io::Result<Vec<GpuDevice>>;
    /// Best-effort fields: compute mode, MIG mode, whether the GPU drives a
    /// display, and its `nvidia-smi` index and PCI bus ID.
    fn details(&self) -> io::Result<Vec<GpuDetails>>;
    /// Host memory available for graph inputs and checkpoints at launch.
    fn available_ram_kib(&self) -> Option<u64> {
        super::linux::LinuxRoot::system()
            .meminfo()
            .ok()?
            .available_kib
    }
    /// Each GPU's free memory.
    fn free_memory(&self) -> io::Result<Vec<GpuFreeMemory>>;
    /// Each GPU's free memory and utilization, read together.
    fn usage(&self) -> io::Result<Vec<GpuUsage>>;
    /// Every compute process on every GPU. Fails when any row is unreadable,
    /// so an admission decision never misses a process.
    fn compute_apps(&self) -> io::Result<Vec<GpuComputeApp>>;
}

/// The `nvidia-smi` command-line tool. Each query runs with a cleared
/// environment and a 2-second limit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NvidiaSmi {
    executable: PathBuf,
    /// How long a query may run: [`command::TOOL_TIMEOUT`], except for a
    /// test fixture.
    limit: Duration,
}

impl NvidiaSmi {
    /// `nvidia-smi` at `executable`. Production uses [`NvidiaSmi::system`].
    pub fn new(executable: impl Into<PathBuf>) -> Self {
        Self {
            executable: executable.into(),
            limit: command::TOOL_TIMEOUT,
        }
    }

    /// The same tool with `limit` for each query, for a fixture script
    /// that a loaded test machine may take longer than the 2-second limit
    /// to start and finish.
    #[cfg(test)]
    pub(crate) fn within(self, limit: Duration) -> Self {
        Self { limit, ..self }
    }

    /// The system's `nvidia-smi` at [`NVIDIA_SMI`].
    pub fn system() -> Self {
        Self::new(NVIDIA_SMI)
    }

    pub fn executable(&self) -> &Path {
        &self.executable
    }

    fn query(&self, fields: &str) -> io::Result<String> {
        command::run_within(&self.executable, &[fields, FORMAT], self.limit)
    }
}

impl GpuInventory for NvidiaSmi {
    fn devices(&self) -> io::Result<Vec<GpuDevice>> {
        Ok(parse_devices(&self.query(DEVICE_FIELDS)?))
    }

    fn details(&self) -> io::Result<Vec<GpuDetails>> {
        Ok(parse_details(&self.query(DETAIL_FIELDS)?))
    }

    fn free_memory(&self) -> io::Result<Vec<GpuFreeMemory>> {
        Ok(parse_free_memory(&self.query(FREE_FIELDS)?))
    }

    fn usage(&self) -> io::Result<Vec<GpuUsage>> {
        // A missing sensor usually produces [N/A]. A driver that rejects
        // the field altogether must still supply the admission readings.
        // Both attempts share the original time budget.
        let started = Instant::now();
        match self.query(USAGE_WITH_TEMPERATURE) {
            Ok(output) => Ok(parse_usage(&output)),
            Err(error) if error.kind() == io::ErrorKind::Other => {
                let remaining = self.limit.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    return Err(error);
                }
                let output =
                    command::run_within(&self.executable, &[USAGE_FIELDS, FORMAT], remaining)?;
                Ok(parse_usage(&output))
            }
            Err(error) => Err(error),
        }
    }

    fn compute_apps(&self) -> io::Result<Vec<GpuComputeApp>> {
        parse_compute_apps(&self.query(APP_FIELDS)?).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "nvidia-smi printed an unreadable compute process",
            )
        })
    }
}

/// One GPU as `nvidia-smi` lists it. Fields it prints as `[N/A]` or in an
/// unexpected form are `None`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuDevice {
    /// Such as `GPU-0b3c56a1-8d2e-4f7a-9c11-2e5d6f708192`.
    pub uuid: String,
    /// Such as `NVIDIA GeForce RTX 4090`.
    pub name: String,
    /// Such as `8.9`.
    pub compute_capability: Option<String>,
    pub memory_total_mib: Option<u64>,
    /// Such as `595.91.07`.
    pub driver: Option<String>,
}

/// The best-effort fields of one GPU.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuDetails {
    pub uuid: String,
    pub compute_mode: Option<ComputeMode>,
    /// `None` when the GPU does not support MIG, such as a GeForce card.
    pub mig_enabled: Option<bool>,
    pub display_active: Option<bool>,
    /// The index `nvidia-smi` shows, which follows PCI order, so labels for
    /// people use it. It changes when a card moves to another slot, so
    /// nothing that must stay stable, such as the CUDA order or a digest,
    /// uses it.
    pub index: Option<u32>,
    /// Such as `00000000:01:00.0`.
    pub pci_bus_id: Option<String>,
}

/// Which processes may create a CUDA context on a GPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComputeMode {
    Default,
    ExclusiveThread,
    /// One process at a time may hold a context.
    ExclusiveProcess,
    /// No process may create one.
    Prohibited,
}

impl ComputeMode {
    /// The name `nvidia-smi` prints.
    pub fn name(self) -> &'static str {
        match self {
            Self::Default => "Default",
            Self::ExclusiveThread => "Exclusive_Thread",
            Self::ExclusiveProcess => "Exclusive_Process",
            Self::Prohibited => "Prohibited",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuFreeMemory {
    pub uuid: String,
    /// `None` when the driver does not report it.
    pub free_mib: Option<u64>,
}

/// A GPU's free memory and how busy it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuUsage {
    pub uuid: String,
    /// `None` when the driver does not report it.
    pub free_mib: Option<u64>,
    /// The share of the last sample period in which a kernel ran on the
    /// GPU, whichever process ran it. `None` when the driver does not report
    /// it.
    pub utilization_percent: Option<u8>,
    /// Die temperature in degrees Celsius, when the driver reports it.
    pub temperature_c: Option<u16>,
}

/// One compute process on a GPU.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuComputeApp {
    pub gpu_uuid: String,
    pub pid: u32,
    /// `None` when the driver cannot attribute memory to the process.
    pub used_mib: Option<u64>,
}

/// The GPUs in `--query-gpu=uuid,name,compute_cap,memory.total,driver_version`
/// output.
pub fn parse_devices(output: &str) -> Vec<GpuDevice> {
    output.lines().filter_map(parse_device_row).collect()
}

/// One device row, or `None` when it does not have exactly the five fields
/// or a valid UUID.
pub fn parse_device_row(row: &str) -> Option<GpuDevice> {
    let fields: Vec<_> = row.split(',').map(str::trim).collect();
    let [uuid, name, capability, memory, driver] = fields.as_slice() else {
        return None;
    };
    if !valid_uuid(uuid) || name.is_empty() {
        return None;
    }
    Some(GpuDevice {
        uuid: (*uuid).to_owned(),
        name: printable(name),
        compute_capability: compute_capability(capability).map(str::to_owned),
        memory_total_mib: memory.parse().ok(),
        driver: driver_version(driver).map(|_| (*driver).to_owned()),
    })
}

/// The GPUs in
/// `--query-gpu=uuid,compute_mode,mig.mode.current,display_active,index,pci.bus_id`
/// output. Rows that do not have exactly these fields or a valid UUID are
/// left out, and a field that does not parse is `None`.
pub fn parse_details(output: &str) -> Vec<GpuDetails> {
    output
        .lines()
        .filter_map(|row| {
            let fields: Vec<_> = row.split(',').map(str::trim).collect();
            let [uuid, mode, mig, display, index, bus] = fields.as_slice() else {
                return None;
            };
            valid_uuid(uuid).then(|| GpuDetails {
                uuid: (*uuid).to_owned(),
                compute_mode: match *mode {
                    "Default" => Some(ComputeMode::Default),
                    "Exclusive_Thread" => Some(ComputeMode::ExclusiveThread),
                    "Exclusive_Process" => Some(ComputeMode::ExclusiveProcess),
                    "Prohibited" => Some(ComputeMode::Prohibited),
                    _ => None,
                },
                mig_enabled: enabled(mig),
                display_active: enabled(display),
                index: index.parse().ok(),
                pci_bus_id: pci_bus_id(bus).map(str::to_owned),
            })
        })
        .collect()
}

/// Rows of `--query-gpu=uuid,memory.free` output.
pub fn parse_free_memory(output: &str) -> Vec<GpuFreeMemory> {
    output
        .lines()
        .filter_map(|row| {
            let (uuid, free) = row.split_once(',')?;
            Some(GpuFreeMemory {
                uuid: uuid.trim().to_owned(),
                free_mib: free.trim().parse().ok(),
            })
        })
        .collect()
}

/// Usage rows, with or without the optional temperature column. Rows
/// without a valid UUID are left out, and a field that does not parse is
/// `None`.
pub fn parse_usage(output: &str) -> Vec<GpuUsage> {
    output
        .lines()
        .filter_map(|row| {
            let fields: Vec<_> = row.split(',').map(str::trim).collect();
            let [uuid, free, utilization, rest @ ..] = fields.as_slice() else {
                return None;
            };
            let temperature_c = match rest {
                [] => None,
                [value] => value.parse().ok(),
                _ => return None,
            };
            valid_uuid(uuid).then(|| GpuUsage {
                uuid: (*uuid).to_owned(),
                free_mib: free.parse().ok(),
                utilization_percent: utilization.parse().ok().filter(|percent| *percent <= 100),
                temperature_c,
            })
        })
        .collect()
}

/// The compute processes in `--query-compute-apps=gpu_uuid,pid,used_memory`
/// output, or `None` when any row is unreadable.
pub fn parse_compute_apps(output: &str) -> Option<Vec<GpuComputeApp>> {
    let mut apps = Vec::new();
    for row in output.lines().map(str::trim).filter(|row| !row.is_empty()) {
        let mut fields = row.split(',').map(str::trim);
        let (uuid, pid, used) = (fields.next()?, fields.next()?, fields.next()?);
        if fields.next().is_some() || !valid_uuid(uuid) {
            return None;
        }
        let pid: u32 = pid.parse().ok().filter(|pid| *pid > 0)?;
        // Some drivers cannot attribute memory to a process and print
        // `[N/A]` or `[Not Supported]`.
        let used_mib = match used.parse() {
            Ok(used) => Some(used),
            Err(_) if used.starts_with('[') && used.ends_with(']') => None,
            Err(_) => return None,
        };
        apps.push(GpuComputeApp {
            gpu_uuid: uuid.to_owned(),
            pid,
            used_mib,
        });
    }
    Some(apps)
}

/// A driver version as `[major, minor, patch]`, such as `595.91.07`. A
/// missing patch counts as zero.
pub fn driver_version(version: &str) -> Option<[u32; 3]> {
    let mut parts = version.split('.');
    let version = [
        parts.next()?.parse().ok()?,
        parts.next()?.parse().ok()?,
        parts.next().unwrap_or("0").parse().ok()?,
    ];
    parts.next().is_none().then_some(version)
}

/// `GPU-` and a canonical 36-character UUID.
pub fn valid_uuid(uuid: &str) -> bool {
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

fn compute_capability(text: &str) -> Option<&str> {
    let (major, minor) = text.split_once('.')?;
    [major, minor]
        .iter()
        .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        .then_some(text)
}

/// A PCI bus ID such as `00000000:01:00.0`: hexadecimal digits separated
/// by colons and a dot.
fn pci_bus_id(text: &str) -> Option<&str> {
    let (address, function) = text.rsplit_once('.')?;
    let parts: Vec<&str> = address.split(':').collect();
    (matches!(parts.len(), 2 | 3)
        && parts
            .iter()
            .chain([&function])
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_hexdigit()))
        && text.len() <= 32)
        .then_some(text)
}

fn enabled(text: &str) -> Option<bool> {
    match text {
        "Enabled" => Some(true),
        "Disabled" => Some(false),
        _ => None,
    }
}

/// `text` with anything but printable ASCII replaced, for messages.
fn printable(text: &str) -> String {
    text.chars()
        .take(96)
        .map(|c| {
            if c.is_ascii_graphic() || c == ' ' {
                c
            } else {
                '?'
            }
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::capacity::host::command::tests::{retry_busy, script};
    use std::{fs, time::Instant};

    pub const FIRST: &str = "GPU-00000001-2345-6789-abcd-ef0123456789";
    pub const SECOND: &str = "GPU-00000002-2345-6789-abcd-ef0123456789";
    pub const THIRD: &str = "GPU-00000003-2345-6789-abcd-ef0123456789";

    /// A GPU inventory with scripted answers.
    #[derive(Default)]
    pub struct FakeGpus {
        pub devices: Vec<GpuDevice>,
        /// The device query fails this way.
        pub devices_error: Option<io::ErrorKind>,
        /// `None` makes the best-effort query fail.
        pub details: Option<Vec<GpuDetails>>,
        pub free: Vec<GpuFreeMemory>,
        /// Every GPU's utilization in [`GpuInventory::usage`].
        pub utilization_percent: Option<u8>,
        pub apps: Vec<GpuComputeApp>,
    }

    impl GpuInventory for FakeGpus {
        fn available_ram_kib(&self) -> Option<u64> {
            Some(64 * 1024 * 1024)
        }

        fn devices(&self) -> io::Result<Vec<GpuDevice>> {
            match self.devices_error {
                Some(kind) => Err(io::Error::new(kind, "scripted device query failure")),
                None => Ok(self.devices.clone()),
            }
        }

        fn details(&self) -> io::Result<Vec<GpuDetails>> {
            self.details
                .clone()
                .ok_or_else(|| io::Error::other("Field \"display_active\" is not a valid field"))
        }

        fn free_memory(&self) -> io::Result<Vec<GpuFreeMemory>> {
            Ok(self.free.clone())
        }

        fn usage(&self) -> io::Result<Vec<GpuUsage>> {
            Ok(self
                .free
                .iter()
                .map(|row| GpuUsage {
                    uuid: row.uuid.clone(),
                    free_mib: row.free_mib,
                    utilization_percent: self.utilization_percent,
                    temperature_c: None,
                })
                .collect())
        }

        fn compute_apps(&self) -> io::Result<Vec<GpuComputeApp>> {
            Ok(self.apps.clone())
        }
    }

    /// A device as nvidia-smi would list it.
    pub fn device(uuid: &str, name: &str, capability: &str, mib: u64, driver: &str) -> GpuDevice {
        GpuDevice {
            uuid: uuid.into(),
            name: name.into(),
            compute_capability: Some(capability.into()),
            memory_total_mib: Some(mib),
            driver: Some(driver.into()),
        }
    }

    pub fn details(uuid: &str, mode: ComputeMode, mig: Option<bool>, display: bool) -> GpuDetails {
        GpuDetails {
            uuid: uuid.into(),
            compute_mode: Some(mode),
            mig_enabled: mig,
            display_active: Some(display),
            index: None,
            pci_bus_id: None,
        }
    }

    /// Default details of the GPU `nvidia-smi` lists at `index`.
    pub fn indexed(uuid: &str, index: u32) -> GpuDetails {
        GpuDetails {
            index: Some(index),
            pci_bus_id: Some(format!("00000000:{:02X}:00.0", index + 1)),
            ..details(uuid, ComputeMode::Default, None, false)
        }
    }

    #[test]
    fn device_rows_of_several_gpus_keep_unreadable_fields_as_unknown() {
        let output = format!(
            "{FIRST}, NVIDIA GeForce RTX 4090, 8.9, 24564, 595.91.07\n\
             {SECOND}, NVIDIA GeForce RTX 3080, 8.6, 10240, 560.35.03\n\
             GPU-00000003-2345-6789-abcd-ef0123456789, NVIDIA A100-SXM4-40GB, [N/A], [N/A], \
             [N/A]\n\
             Failed to initialize NVML: Driver/library version mismatch\n\
             GPU-, NVIDIA GeForce RTX 4090, 8.9, 24564, 595.91.07\n\
             {FIRST}, NVIDIA GeForce RTX 4090, 8.9, 24564\n"
        );
        let devices = parse_devices(&output);
        assert_eq!(
            devices,
            [
                GpuDevice {
                    uuid: FIRST.into(),
                    name: "NVIDIA GeForce RTX 4090".into(),
                    compute_capability: Some("8.9".into()),
                    memory_total_mib: Some(24_564),
                    driver: Some("595.91.07".into()),
                },
                GpuDevice {
                    uuid: SECOND.into(),
                    name: "NVIDIA GeForce RTX 3080".into(),
                    compute_capability: Some("8.6".into()),
                    memory_total_mib: Some(10_240),
                    driver: Some("560.35.03".into()),
                },
                GpuDevice {
                    uuid: "GPU-00000003-2345-6789-abcd-ef0123456789".into(),
                    name: "NVIDIA A100-SXM4-40GB".into(),
                    compute_capability: None,
                    memory_total_mib: None,
                    driver: None,
                },
            ]
        );
        assert_eq!(driver_version("570.124"), Some([570, 124, 0]));
        assert_eq!(driver_version("570.124.06.1"), None);
        assert_eq!(compute_capability("9"), None);
        assert_eq!(printable("RTX\u{7}4090"), "RTX?4090");
    }

    #[test]
    fn detail_rows_name_mig_exclusive_mode_and_an_attached_display() {
        let output = format!(
            "{FIRST}, Exclusive_Process, [N/A], Enabled, 1, 00000000:02:00.0\n\
             {SECOND}, Prohibited, Enabled, Disabled, 0, 00000000:01:00.0\n\
             {THIRD}, Default, Disabled, [N/A], [N/A], [N/A]\n\
             GPU-00000004-2345-6789-abcd-ef0123456789, Exclusive_Thread, [Not Supported], \
             Disabled, 3, 0000:0A:00.0\n\
             not a GPU, Default, Disabled, Disabled, 4, 00000000:05:00.0\n\
             {FIRST}, Default, Disabled, Disabled\n"
        );
        let details = parse_details(&output);
        let fields: Vec<_> = details
            .iter()
            .map(|detail| {
                (
                    &detail.uuid[..12],
                    detail.compute_mode,
                    detail.mig_enabled,
                    detail.display_active,
                )
            })
            .collect();
        assert_eq!(
            fields,
            [
                (
                    "GPU-00000001",
                    Some(ComputeMode::ExclusiveProcess),
                    None,
                    Some(true)
                ),
                (
                    "GPU-00000002",
                    Some(ComputeMode::Prohibited),
                    Some(true),
                    Some(false)
                ),
                (
                    "GPU-00000003",
                    Some(ComputeMode::Default),
                    Some(false),
                    None
                ),
                (
                    "GPU-00000004",
                    Some(ComputeMode::ExclusiveThread),
                    None,
                    Some(false)
                ),
            ]
        );
        // The index and PCI bus ID name the GPU for people; `[N/A]` leaves
        // them unknown.
        let places: Vec<_> = details
            .iter()
            .map(|detail| (detail.index, detail.pci_bus_id.as_deref()))
            .collect();
        assert_eq!(
            places,
            [
                (Some(1), Some("00000000:02:00.0")),
                (Some(0), Some("00000000:01:00.0")),
                (None, None),
                (Some(3), Some("0000:0A:00.0")),
            ]
        );
        assert_eq!(ComputeMode::ExclusiveProcess.name(), "Exclusive_Process");
        for invalid in [
            "01:00",
            "00000000:01:00.",
            ":01:00.0",
            "0000:01:00.0x",
            "a:b:c:d.0",
        ] {
            assert_eq!(pci_bus_id(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn usage_rows_give_free_memory_and_utilization_or_leave_them_unknown() {
        let output = format!(
            "{FIRST}, 1104, 97\n\
             {SECOND}, [N/A], [N/A]\n\
             GPU-00000003-2345-6789-abcd-ef0123456789, 24066, 101\n\
             GPU-00000004-2345-6789-abcd-ef0123456789, 24066\n\
             not a GPU, 1, 1\n"
        );
        let usage = parse_usage(&output);
        let fields: Vec<_> = usage
            .iter()
            .map(|row| (&row.uuid[..12], row.free_mib, row.utilization_percent))
            .collect();
        assert_eq!(
            fields,
            [
                ("GPU-00000001", Some(1_104), Some(97)),
                ("GPU-00000002", None, None),
                // A utilization above 100% is not a reading.
                ("GPU-00000003", Some(24_066), None),
            ]
        );
    }

    /// How long a fixture query may take. Only the hanging tool's test
    /// needs the 2-second limit: at a load average of 34, a fixture script
    /// that answers at once took longer than that to start and finish.
    pub(crate) const FIXTURE_LIMIT: Duration = Duration::from_secs(60);

    fn fake_smi(directory: &Path, body: &str) -> NvidiaSmi {
        NvidiaSmi::new(script(directory, "nvidia-smi", body)).within(FIXTURE_LIMIT)
    }

    #[test]
    fn a_missing_thermal_sensor_does_not_cost_a_memory_reading() {
        let usage = parse_usage(&format!(
            "{FIRST}, 1104, 97, [N/A]\n{SECOND}, [N/A], 12, 64\n{FIRST}, 1600, 1, nonsense\n{SECOND}, 6400, 0, 60, extra\n"
        ));
        assert_eq!(usage.len(), 3);
        assert_eq!(usage[0].temperature_c, None);
        assert_eq!(usage[0].free_mib, Some(1104));
        assert_eq!(usage[1].temperature_c, Some(64));
        assert_eq!(usage[1].free_mib, None);
        assert_eq!(usage[2].temperature_c, None);
        assert_eq!(usage[2].utilization_percent, Some(1));
    }

    #[test]
    fn nvidia_smi_runs_the_fixture_with_a_cleared_environment() {
        let root = tempfile::tempdir().unwrap();
        let log = root.path().join("arguments");
        // The fixture answers each query by its first argument and records
        // its arguments and environment.
        let smi = fake_smi(
            root.path(),
            &format!(
                "printf '%s|' \"$@\" >> '{log}'\nprintf 'HOME=%s LANG=%s\\n' \"${{HOME-unset}}\" \
                 \"$LANG\" >> '{log}'\n\
                 case \"$1\" in\n\
                 --query-gpu=uuid,name,*) printf '%s\\n' '{FIRST}, NVIDIA GeForce RTX 4090, 8.9, \
                 24564, 595.91.07' '{SECOND}, NVIDIA GeForce RTX 4090, 8.9, 24564, 595.91.07' ;;\n\
                 --query-gpu=uuid,compute_mode,*) echo '{FIRST}, Default, [N/A], Disabled, 0, \
                 00000000:01:00.0' ;;\n\
                 --query-gpu=uuid,memory.free) echo '{FIRST}, 1104' ;;\n\
                 --query-gpu=uuid,memory.free,utilization.gpu,temperature.gpu) echo '{FIRST}, 1104, 97, 71' ;;\n\
                 --query-compute-apps=*) echo '{FIRST}, 4242, 22944' ;;\n\
                 esac\n",
                log = log.display()
            ),
        );
        let devices = retry_busy(|| smi.devices()).unwrap();
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[1].uuid, SECOND);
        let details = smi.details().unwrap();
        assert_eq!(details[0].compute_mode, Some(ComputeMode::Default));
        assert_eq!(
            (details[0].index, details[0].pci_bus_id.as_deref()),
            (Some(0), Some("00000000:01:00.0"))
        );
        assert_eq!(
            smi.free_memory().unwrap(),
            [GpuFreeMemory {
                uuid: FIRST.into(),
                free_mib: Some(1_104)
            }]
        );
        assert_eq!(
            smi.usage().unwrap(),
            [GpuUsage {
                uuid: FIRST.into(),
                free_mib: Some(1_104),
                utilization_percent: Some(97),
                temperature_c: Some(71),
            }]
        );
        assert_eq!(
            smi.compute_apps().unwrap(),
            [GpuComputeApp {
                gpu_uuid: FIRST.into(),
                pid: 4242,
                used_mib: Some(22_944)
            }]
        );
        let log = fs::read_to_string(&log).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(
            lines[0],
            "--query-gpu=uuid,name,compute_cap,memory.total,driver_version|\
             --format=csv,noheader,nounits|HOME=unset LANG=C"
        );
        assert!(
            lines[1].starts_with(
                "--query-gpu=uuid,compute_mode,mig.mode.current,display_active,index,pci.bus_id|"
            ),
            "{log}"
        );
        assert_eq!(lines.len(), 5, "{log}");
        assert!(
            lines[3].starts_with("--query-gpu=uuid,memory.free,utilization.gpu,temperature.gpu|"),
            "{log}"
        );
        assert!(
            lines
                .iter()
                .all(|line| line.ends_with("|--format=csv,noheader,nounits|HOME=unset LANG=C")),
            "{log}"
        );
        assert_eq!(NvidiaSmi::system().executable(), Path::new(NVIDIA_SMI));
    }

    #[test]
    fn a_failing_or_hanging_nvidia_smi_is_an_error() {
        let root = tempfile::tempdir().unwrap();
        let failing = fake_smi(root.path(), "echo 'partial output'\nexit 9\n");
        let error = retry_busy(|| failing.devices()).unwrap_err();
        assert!(error.to_string().contains("exited with"), "{error}");

        let missing = NvidiaSmi::new(root.path().join("absent"));
        assert_eq!(
            missing.devices().unwrap_err().kind(),
            io::ErrorKind::NotFound
        );

        let unreadable = NvidiaSmi::new(script(
            root.path(),
            "unreadable",
            &format!("echo '{FIRST}, 4242, lots'\n"),
        ))
        .within(FIXTURE_LIMIT);
        assert_eq!(
            retry_busy(|| unreadable.compute_apps()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        // The old three-column query would return immediately if the
        // timeout erroneously triggered a second attempt.
        let hanging = NvidiaSmi::new(script(
            root.path(),
            "hanging",
            &format!(
                "if [ \"$1\" = '{USAGE_WITH_TEMPERATURE}' ]; then exec /bin/sleep 30; fi\necho '{FIRST}, 1104, 97'\n"
            ),
        ));
        let started = Instant::now();
        let error = retry_busy(|| hanging.usage()).unwrap_err();
        let elapsed = started.elapsed();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(
            elapsed >= command::TOOL_TIMEOUT && elapsed < command::TOOL_TIMEOUT * 3,
            "{elapsed:?}"
        );
    }
}
