//! Host facts for reports and the qualification preconditions (performance
//! design 4.12).
//!
//! Facts come from the system's own tools and files, never a host name:
//! `sysctl`, `pmset`, `df` and `diskutil` on macOS; `/proc`, `/sys` and `df`
//! on Linux. A fact the host does not report is `None`. Every parser is a
//! plain function over captured text, compiled and tested on both systems.
//!
//! The preconditions here are the ones a single sample can check: AC power,
//! Low Power Mode off, a nominal thermal state (macOS), at least 4 GiB of
//! free disk, and normal memory and CPU pressure. A run also samples CPU use
//! outside its process tree and memory pressure during each gated scenario
//! ([`ScenarioSampler`]), and records the engines and other Quip processes
//! beside it ([`neighbor_processes`]).

mod scenario;

pub use scenario::*;

use crate::report::{Hardware, valid_profile_id};
use quip_runtime::capacity::{
    fingerprint,
    host::{HostFacts, PlatformFacts},
};
use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
};

/// The free disk a full run needs.
pub const MIN_FREE_DISK_BYTES: u64 = 4 << 30;
/// Linux PSI `some avg10` limits for a qualified run.
pub const MAX_MEMORY_SOME_AVG10: f64 = 1.0;
pub const MAX_CPU_SOME_AVG10: f64 = 10.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    MacOs,
    Linux,
    Other,
}

impl Platform {
    pub fn current() -> Self {
        if cfg!(target_os = "macos") {
            Platform::MacOs
        } else if cfg!(target_os = "linux") {
            Platform::Linux
        } else {
            Platform::Other
        }
    }
}

/// The host's facts, with `profile_id` and [`hardware_fingerprint`].
/// `storage` is a path on the volume that holds the run's state.
pub fn collect(profile_id: &str, storage: &Path) -> Hardware {
    let mut hardware = match Platform::current() {
        Platform::MacOs => macos(storage),
        Platform::Linux => linux(storage),
        Platform::Other => Hardware::default(),
    };
    hardware.profile_id = profile_id.into();
    hardware.host_fingerprint = hardware_fingerprint(HostFacts::detect());
    hardware
}

/// The fingerprint a report records: the digest Quip's capacity code takes
/// of `facts`, without the GPU UUIDs it adds on Linux. A UUID belongs to one
/// GPU, so a published report would otherwise name the machine it ran on;
/// without them the GPUs are taken in model order, and the digest names the
/// hardware, as the profile ID does. On a Mac, and on Linux without an
/// NVIDIA GPU, it equals `quip_runtime::capacity::host_fingerprint()`.
pub fn hardware_fingerprint(mut facts: HostFacts) -> String {
    if let PlatformFacts::Linux(linux) = &mut facts.platform {
        for gpu in &mut linux.gpus {
            gpu.uuid = None;
        }
    }
    fingerprint(&facts.fingerprint_facts())
}

fn command(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|text| !text.is_empty())
}

fn sysctl(name: &str) -> Option<String> {
    command("/usr/sbin/sysctl", &["-n", name])
}

/// A numeric sysctl, read with a system call rather than the `sysctl`
/// command, so sampling it during a scenario starts no process.
#[cfg(target_os = "macos")]
pub(crate) fn sysctl_number(name: &str) -> Option<u64> {
    use sysctl::{CtlValue, Sysctl};
    match sysctl::Ctl::new(name).ok()?.value().ok()? {
        CtlValue::Int(value) | CtlValue::S32(value) => u64::try_from(value).ok(),
        CtlValue::Uint(value) | CtlValue::U32(value) => Some(value.into()),
        CtlValue::Long(value) | CtlValue::S64(value) => u64::try_from(value).ok(),
        CtlValue::Ulong(value) | CtlValue::U64(value) => Some(value),
        _ => None,
    }
}

fn read(path: &str) -> Option<String> {
    fs::read_to_string(path).ok()
}

fn macos(storage: &Path) -> Hardware {
    let pmset = |args: &[&str]| command("/usr/bin/pmset", args);
    let levels = sysctl("hw.nperflevels")
        .and_then(|count| count.parse::<u32>().ok())
        .unwrap_or(0);
    let levels: Vec<(String, u32)> = (0..levels)
        .filter_map(|level| {
            let name = sysctl(&format!("hw.perflevel{level}.name"))?;
            let cores = sysctl(&format!("hw.perflevel{level}.physicalcpu"))?;
            Some((name, cores.parse().ok()?))
        })
        .collect();
    Hardware {
        os: sysctl("kern.osproductversion").map(|version| format!("macOS {version}")),
        kernel: sysctl("kern.osrelease").map(|release| format!("Darwin {release}")),
        cpu: sysctl("machdep.cpu.brand_string"),
        cores_physical: sysctl("hw.physicalcpu").and_then(|cores| cores.parse().ok()),
        cores_performance: performance_cores(&levels),
        memory_bytes: sysctl("hw.memsize").and_then(|bytes| bytes.parse().ok()),
        storage: df(storage)
            .and_then(|df| command("/usr/sbin/diskutil", &["info", &df.device]))
            .and_then(|info| parse_diskutil(&info)),
        power: pmset(&["-g", "batt"]).and_then(|text| parse_pmset_batt(&text)),
        thermal: pmset(&["-g", "therm"]).and_then(|text| parse_pmset_therm(&text)),
        low_power_mode: pmset(&["-g"]).and_then(|text| parse_low_power(&text)),
        virtualized: sysctl("kern.hv_vmm_present").map(|present| present == "1"),
        ..Hardware::default()
    }
}

fn linux(storage: &Path) -> Hardware {
    let cpuinfo = read("/proc/cpuinfo")
        .map(|text| parse_cpuinfo(&text))
        .unwrap_or_default();
    let mut gpus: Vec<String> = fs::read_dir("/proc/driver/nvidia/gpus")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| fs::read_to_string(entry.path().join("information")).ok())
        .filter_map(|info| parse_nvidia_model(&info))
        .collect();
    gpus.sort();
    Hardware {
        os: read("/etc/os-release").and_then(|text| parse_os_release(&text)),
        kernel: read("/proc/sys/kernel/osrelease")
            .map(|release| format!("Linux {}", release.trim())),
        cpu: cpuinfo.model,
        cores_physical: cpuinfo.physical_cores,
        memory_bytes: read("/proc/meminfo").and_then(|text| parse_meminfo(&text)),
        storage: linux_storage(storage),
        power: Some(linux_power()),
        low_power_mode: read("/sys/firmware/acpi/platform_profile")
            .map(|profile| profile.trim() == "low-power"),
        virtualized: Some(cpuinfo.hypervisor),
        gpu: (!gpus.is_empty()).then(|| gpus.join(", ")),
        gpu_driver: read("/proc/driver/nvidia/version")
            .and_then(|text| parse_nvidia_version(&text)),
        cpu_governor: read("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor")
            .map(|governor| governor.trim().to_owned())
            .filter(|governor| !governor.is_empty()),
        cpuset: read("/proc/self/status").and_then(|text| parse_status_cpus(&text)),
        ..Hardware::default()
    }
}

/// Cores in the performance levels named `Performance`, or the first level
/// when none is.
fn performance_cores(levels: &[(String, u32)]) -> Option<u32> {
    let named: u32 = levels
        .iter()
        .filter(|(name, _)| name == "Performance")
        .map(|(_, cores)| cores)
        .sum();
    if named > 0 {
        Some(named)
    } else {
        levels.first().map(|(_, cores)| *cores)
    }
}

fn linux_storage(path: &Path) -> Option<String> {
    let path = path.canonicalize().ok()?;
    let mountinfo = read("/proc/self/mountinfo")?;
    let mount = parse_mountinfo(&mountinfo, &path.to_string_lossy())?;
    let name = Path::new(&mount.source)
        .file_name()?
        .to_string_lossy()
        .into_owned();
    let rotational = read(&format!("/sys/class/block/{name}/queue/rotational"))
        .or_else(|| read(&format!("/sys/class/block/{name}/../queue/rotational")));
    Some(match rotational.as_deref().map(str::trim) {
        Some("0") => format!("{} SSD", mount.fstype),
        Some("1") => format!("{} HDD", mount.fstype),
        _ => mount.fstype,
    })
}

fn linux_power() -> String {
    let supplies: Vec<PowerSupply> = fs::read_dir("/sys/class/power_supply")
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| {
            let path = entry.path();
            let field = |name: &str| {
                fs::read_to_string(path.join(name))
                    .map(|value| value.trim().to_owned())
                    .unwrap_or_default()
            };
            PowerSupply {
                kind: field("type"),
                online: field("online"),
                status: field("status"),
            }
        })
        .collect();
    linux_power_source(&supplies)
}

/// One `/sys/class/power_supply` entry.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PowerSupply {
    pub kind: String,
    pub online: String,
    pub status: String,
}

/// `battery` while a battery discharges, otherwise `ac`: a host with mains
/// online, or with no battery at all, runs on mains.
pub fn linux_power_source(supplies: &[PowerSupply]) -> String {
    let mains_online = supplies
        .iter()
        .any(|supply| supply.kind == "Mains" && supply.online == "1");
    let discharging = supplies
        .iter()
        .any(|supply| supply.kind == "Battery" && supply.status == "Discharging");
    if discharging && !mains_online {
        "battery".into()
    } else {
        "ac".into()
    }
}

/// Memory and CPU pressure at one instant.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Pressure {
    /// macOS `normal`, `warn` or `critical`; Linux `normal` or `elevated`.
    pub memory: Option<String>,
    /// Linux PSI `some avg10` percentages.
    pub memory_some_avg10: Option<f64>,
    pub cpu_some_avg10: Option<f64>,
}

/// Samples the host's pressure now.
pub fn pressure() -> Pressure {
    match Platform::current() {
        Platform::MacOs => Pressure {
            memory: macos_pressure_level(),
            ..Pressure::default()
        },
        Platform::Linux => {
            let memory = read("/proc/pressure/memory").and_then(|text| parse_psi_some_avg10(&text));
            Pressure {
                memory: memory.map(|avg10| {
                    if avg10 < MAX_MEMORY_SOME_AVG10 {
                        "normal".into()
                    } else {
                        "elevated".into()
                    }
                }),
                memory_some_avg10: memory,
                cpu_some_avg10: read("/proc/pressure/cpu")
                    .and_then(|text| parse_psi_some_avg10(&text)),
            }
        }
        Platform::Other => Pressure::default(),
    }
}

#[cfg(target_os = "macos")]
fn macos_pressure_level() -> Option<String> {
    sysctl_number("kern.memorystatus_vm_pressure_level")
        .and_then(|level| macos_pressure(&level.to_string()))
}

#[cfg(not(target_os = "macos"))]
fn macos_pressure_level() -> Option<String> {
    None
}

/// `kern.memorystatus_vm_pressure_level`: 1 normal, 2 warn, 4 critical.
pub fn macos_pressure(level: &str) -> Option<String> {
    match level.trim() {
        "1" => Some("normal".into()),
        "2" => Some("warn".into()),
        "4" => Some("critical".into()),
        _ => None,
    }
}

/// Free bytes on the volume holding `path`, from `df`.
pub fn free_disk_bytes(path: &Path) -> Option<u64> {
    df(path).map(|df| df.available_bytes)
}

/// One `df -Pk` row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiskFree {
    pub device: String,
    pub available_bytes: u64,
    pub mount_point: String,
}

fn df(path: &Path) -> Option<DiskFree> {
    let path = path.to_str()?;
    parse_df(&command("df", &["-Pk", path])?)
}

/// The why of each missed precondition; empty when the host qualifies.
pub fn unqualified_reasons(
    platform: Platform,
    hardware: &Hardware,
    pressure: &Pressure,
    free_disk: Option<u64>,
) -> Vec<String> {
    let mut reasons = Vec::new();
    match hardware.power.as_deref() {
        Some("ac") => {}
        Some(power) => reasons.push(format!("power: {power} (AC power required)")),
        None => reasons.push("power source unknown".into()),
    }
    if platform == Platform::MacOs {
        if hardware.low_power_mode != Some(false) {
            reasons.push(match hardware.low_power_mode {
                Some(true) => "Low Power Mode is on".into(),
                _ => "Low Power Mode unknown".into(),
            });
        }
        match hardware.thermal.as_deref() {
            Some("nominal") => {}
            Some(thermal) => reasons.push(format!("thermal state: {thermal}")),
            None => reasons.push("thermal state unknown".into()),
        }
    }
    match free_disk {
        Some(bytes) if bytes >= MIN_FREE_DISK_BYTES => {}
        Some(bytes) => reasons.push(format!(
            "free disk: {:.1} GiB, below {} GiB",
            bytes as f64 / f64::from(1u32 << 30),
            MIN_FREE_DISK_BYTES >> 30
        )),
        None => reasons.push("free disk unknown".into()),
    }
    match pressure.memory.as_deref() {
        Some("normal") => {}
        Some(level) => reasons.push(format!("memory pressure: {level}")),
        None => reasons.push("memory pressure unknown".into()),
    }
    if let Some(avg10) = pressure.cpu_some_avg10
        && avg10 >= MAX_CPU_SOME_AVG10
    {
        reasons.push(format!(
            "CPU pressure: some avg10 {avg10:.2}, limit {MAX_CPU_SOME_AVG10}"
        ));
    }
    reasons
}

/// A hardware profile ID for this host, never its name:
/// `mac-<chip>-<GiB>g` or `linux-<arch>-<cpu class>-<GiB>g`.
pub fn suggested_profile_id(platform: Platform, hardware: &Hardware) -> String {
    let memory = hardware
        .memory_bytes
        .map(|bytes| format!("-{}g", (bytes + (1 << 29)) >> 30))
        .unwrap_or_default();
    let cpu = hardware.cpu.as_deref().map(cpu_class).unwrap_or_default();
    let id = match platform {
        Platform::MacOs => format!("mac-{}{memory}", cpu.replace('-', "")),
        Platform::Linux | Platform::Other => {
            let system = if platform == Platform::Linux {
                "linux"
            } else {
                std::env::consts::OS
            };
            format!("{system}-{}-{cpu}{memory}", std::env::consts::ARCH)
        }
    };
    let id: String = id
        .to_ascii_lowercase()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if valid_profile_id(&id) {
        id
    } else {
        "host".into()
    }
}

/// The distinguishing words of a CPU name: `Apple M5 Max` → `m5-max`,
/// `AMD Ryzen 9 7950X 16-Core Processor` → `ryzen-9-7950x`.
fn cpu_class(cpu: &str) -> String {
    let mut words = Vec::new();
    for word in cpu.split_whitespace() {
        if word.starts_with('@') {
            break;
        }
        let word = word
            .to_ascii_lowercase()
            .replace("(r)", "")
            .replace("(tm)", "");
        let word: String = word
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect();
        let generic = matches!(
            word.as_str(),
            "" | "apple"
                | "amd"
                | "intel"
                | "core"
                | "processor"
                | "cpu"
                | "with"
                | "radeon"
                | "graphics"
        ) || word.ends_with("-core");
        if !generic {
            words.push(word);
        }
    }
    words.join("-")
}

/// Read the complete power source line from `pmset -g batt`.
pub fn parse_pmset_batt(text: &str) -> Option<String> {
    let mut sources = text
        .lines()
        .filter_map(|line| line.trim().strip_prefix("Now drawing from "));
    let source = sources.next()?;
    if sources.next().is_some() {
        return None;
    }
    match source {
        "'AC Power'" => Some("ac".into()),
        "'Battery Power'" => Some("battery".into()),
        "'UPS Power'" => Some("ups".into()),
        _ => None,
    }
}

/// A clean report explicitly clears both warning levels and either
/// reports no CPU power status or gives the CPU speed limit.
pub fn parse_pmset_therm(text: &str) -> Option<String> {
    let mut thermal_clear = false;
    let mut performance_clear = false;
    let mut cpu_clear = false;
    let mut warning = false;
    let mut malformed = false;
    for line in text.lines() {
        let lower = line.trim().to_ascii_lowercase();
        let line = lower.strip_prefix("note: ").unwrap_or(&lower);
        match line {
            "no thermal warning level has been recorded" => thermal_clear = true,
            "no performance warning level has been recorded" => performance_clear = true,
            "no cpu power status has been recorded" => cpu_clear = true,
            _ if line.contains("thermal warning level")
                || line.contains("performance warning level") =>
            {
                warning = true;
            }
            _ if line.starts_with("cpu_speed_limit") || line.starts_with("cpu_scheduler_limit") => {
                let limit = line.split_once('=').and_then(|(key, value)| {
                    let key = key.trim();
                    matches!(key, "cpu_speed_limit" | "cpu_scheduler_limit")
                        .then_some((key, value.trim().parse::<u8>().ok()?))
                });
                match limit {
                    Some((_, 0..=99)) => return Some("throttled".into()),
                    Some((key, 100)) => cpu_clear |= key == "cpu_speed_limit",
                    _ => malformed = true,
                }
            }
            _ => {}
        }
    }
    if warning {
        Some("warning".into())
    } else {
        (thermal_clear && performance_clear && cpu_clear && !malformed).then(|| "nominal".into())
    }
}

/// `powermode 2` selects High Power Mode. Only `1` enables Low Power Mode.
pub fn parse_low_power(text: &str) -> Option<bool> {
    let mut found = false;
    let mut malformed = false;
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let Some(key @ ("lowpowermode" | "powermode")) = fields.next() else {
            continue;
        };
        match (key, fields.next(), fields.next()) {
            (_, Some("1"), None) => return Some(true),
            (_, Some("0"), None) | ("powermode", Some("2"), None) => found = true,
            _ => malformed = true,
        }
    }
    (found && !malformed).then_some(false)
}

/// `diskutil info`: `APFS internal SSD`.
pub fn parse_diskutil(text: &str) -> Option<String> {
    let field = |name: &str| {
        text.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key.trim() == name).then(|| value.trim().to_owned())
        })
    };
    let mut parts = vec![field("File System Personality")?];
    if let Some(location) = field("Device Location") {
        parts.push(location.to_ascii_lowercase());
    }
    match field("Solid State").as_deref() {
        Some("Yes") => parts.push("SSD".into()),
        Some("No") => parts.push("HDD".into()),
        _ => {}
    }
    Some(parts.join(" "))
}

/// The data row of `df -Pk`.
pub fn parse_df(text: &str) -> Option<DiskFree> {
    let fields: Vec<&str> = text.lines().nth(1)?.split_whitespace().collect();
    if fields.len() < 6 {
        return None;
    }
    Some(DiskFree {
        device: fields[0].into(),
        available_bytes: fields[3].parse::<u64>().ok()?.checked_mul(1024)?,
        mount_point: fields[5..].join(" "),
    })
}

/// `PRETTY_NAME` from `/etc/os-release`.
pub fn parse_os_release(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let value = line.strip_prefix("PRETTY_NAME=")?;
        Some(value.trim().trim_matches('"').to_owned()).filter(|name| !name.is_empty())
    })
}

/// What `/proc/cpuinfo` says about the CPU.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CpuInfo {
    pub model: Option<String>,
    /// Distinct (physical id, core id) pairs.
    pub physical_cores: Option<u32>,
    pub hypervisor: bool,
}

pub fn parse_cpuinfo(text: &str) -> CpuInfo {
    let mut info = CpuInfo::default();
    let mut cores = std::collections::BTreeSet::new();
    let mut processors = 0u32;
    let mut physical = String::new();
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "processor" => {
                processors += 1;
                physical.clear();
            }
            "model name" if info.model.is_none() => info.model = Some(value.into()),
            "physical id" => physical = value.into(),
            "core id" => {
                cores.insert((physical.clone(), value.to_owned()));
            }
            "flags" if value.split_whitespace().any(|flag| flag == "hypervisor") => {
                info.hypervisor = true;
            }
            _ => {}
        }
    }
    info.physical_cores = if cores.is_empty() {
        (processors > 0).then_some(processors)
    } else {
        u32::try_from(cores.len()).ok()
    };
    info
}

/// `MemTotal` in bytes.
pub fn parse_meminfo(text: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let kib = line.strip_prefix("MemTotal:")?.split_whitespace().next()?;
        Some(kib.parse::<u64>().ok()? * 1024)
    })
}

/// `MemAvailable` in bytes: what the kernel estimates new work can use
/// without swapping.
pub fn parse_mem_available(text: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let kib = line
            .strip_prefix("MemAvailable:")?
            .split_whitespace()
            .next()?;
        Some(kib.parse::<u64>().ok()? * 1024)
    })
}

/// `MemAvailable` of this Linux host, in bytes.
pub fn available_memory() -> Option<u64> {
    parse_mem_available(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

/// `some avg10=` of a PSI file.
pub fn parse_psi_some_avg10(text: &str) -> Option<f64> {
    let line = text.lines().find(|line| line.starts_with("some "))?;
    line.split_whitespace()
        .find_map(|field| field.strip_prefix("avg10="))?
        .parse()
        .ok()
}

/// `Cpus_allowed_list` from `/proc/self/status`.
pub fn parse_status_cpus(text: &str) -> Option<String> {
    text.lines()
        .find_map(|line| Some(line.strip_prefix("Cpus_allowed_list:")?.trim().to_owned()))
}

/// `Model:` of `/proc/driver/nvidia/gpus/*/information`.
pub fn parse_nvidia_model(text: &str) -> Option<String> {
    text.lines()
        .find_map(|line| Some(line.strip_prefix("Model:")?.trim().to_owned()))
        .filter(|model| !model.is_empty())
}

/// The driver version in `/proc/driver/nvidia/version`.
pub fn parse_nvidia_version(text: &str) -> Option<String> {
    let line = text
        .lines()
        .find(|line| line.starts_with("NVRM version:"))?;
    let after = line.split("Kernel Module").nth(1)?;
    after
        .split_whitespace()
        .next()
        .filter(|version| version.chars().next().is_some_and(|c| c.is_ascii_digit()))
        .map(str::to_owned)
}

/// A mount from `/proc/self/mountinfo`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mount {
    pub mount_point: String,
    pub fstype: String,
    pub source: String,
}

/// The mount holding `path` (canonical): the longest mount point that
/// contains it.
pub fn parse_mountinfo(text: &str, path: &str) -> Option<Mount> {
    let mut best: Option<Mount> = None;
    for line in text.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let Some(mount_point) = left.split_whitespace().nth(4).map(unescape_mount) else {
            continue;
        };
        let mut right = right.split_whitespace();
        let (Some(fstype), Some(source)) = (right.next(), right.next()) else {
            continue;
        };
        let contains = mount_point == "/"
            || path == mount_point
            || path
                .strip_prefix(mount_point.as_str())
                .is_some_and(|rest| rest.starts_with('/'));
        if contains
            && best
                .as_ref()
                .is_none_or(|best| mount_point.len() >= best.mount_point.len())
        {
            best = Some(Mount {
                mount_point,
                fstype: fstype.into(),
                source: unescape_mount(source),
            });
        }
    }
    best
}

/// Undoes mountinfo's octal escapes (`\040` for a space).
fn unescape_mount(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'\\'
            && index + 3 < bytes.len()
            && bytes[index + 1..=index + 3]
                .iter()
                .all(|digit| (b'0'..=b'7').contains(digit))
        {
            let value = bytes[index + 1..=index + 3]
                .iter()
                .fold(0u32, |value, digit| value * 8 + u32::from(digit - b'0'));
            if let Ok(byte) = u8::try_from(value) {
                output.push(byte);
                index += 4;
                continue;
            }
        }
        output.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&output).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pmset_power_thermal_and_low_power() {
        assert_eq!(
            parse_pmset_batt(
                "Now drawing from 'AC Power'\n -InternalBattery-0 (id=23593059)\t100%; charged"
            )
            .as_deref(),
            Some("ac")
        );
        assert_eq!(
            parse_pmset_batt("Now drawing from 'Battery Power'\n").as_deref(),
            Some("battery")
        );
        assert_eq!(parse_pmset_batt("nothing"), None);
        assert_eq!(
            parse_pmset_therm(
                "Note: No thermal warning level has been recorded\n\
                 Note: No performance warning level has been recorded\n\
                 Note: No CPU power status has been recorded\n"
            )
            .as_deref(),
            Some("nominal")
        );
        assert_eq!(
            parse_pmset_therm(
                "CPU_Scheduler_Limit \t= 100\nCPU_Available_CPUs \t= 18\nCPU_Speed_Limit \t= 70\n"
            )
            .as_deref(),
            Some("throttled")
        );
        assert_eq!(
            parse_pmset_therm("Thermal warning level set to 1.\n").as_deref(),
            Some("warning")
        );
        let settings =
            " standby              1\n powermode            2\n womp                 1\n";
        assert_eq!(parse_low_power(settings), Some(false));
        assert_eq!(parse_low_power(" lowpowermode         1\n"), Some(true));
        assert_eq!(parse_low_power(" powermode            1\n"), Some(true));
        assert_eq!(
            parse_low_power(" lowpowermode 0\n powermode 0\n"),
            Some(false)
        );
        assert_eq!(parse_low_power(" standby 1\n"), None);
    }

    #[test]
    fn missing_or_corrupt_power_modes_cannot_qualify_a_mac_run() {
        assert_eq!(parse_low_power("lowpowermode 0"), Some(false));
        for text in [
            "lowpowermode",
            "lowpowermode unknown",
            "powermode 3",
            "lowpowermode 2",
            "powermode 0 garbage",
            "lowpowermode 0\npowermode",
            "powermode error\nlowpowermode 0",
        ] {
            let hardware = Hardware {
                low_power_mode: parse_low_power(text),
                ..qualified_mac()
            };
            assert_eq!(
                unqualified_reasons(
                    Platform::MacOs,
                    &hardware,
                    &normal(),
                    Some(MIN_FREE_DISK_BYTES)
                ),
                ["Low Power Mode unknown"],
                "{text}"
            );
        }
        for text in ["powermode 2\nlowpowermode 1", "lowpowermode 0\npowermode 1"] {
            assert_eq!(parse_low_power(text), Some(true));
        }
    }

    #[test]
    fn nominal_requires_complete_recognized_thermal_evidence() {
        let clear = "Note: No thermal warning level has been recorded\n\
                     Note: No performance warning level has been recorded";
        for sample in [
            "",
            "pmset: unavailable",
            "Note: No thermal warning level has been recorded",
            clear,
            "CPU_Speed_Limit = 100",
            &format!("{clear}\nCPU_Scheduler_Limit = 100"),
            &format!("{clear}\nCPU_Speed_Limit = invalid"),
            &format!("{clear}\nCPU_Speed_Limit = 101"),
            &format!("{clear}\nCPU_Speed_Limit = 100\nCPU_Scheduler_Limit = ?"),
        ] {
            let hardware = Hardware {
                thermal: parse_pmset_therm(sample),
                ..qualified_mac()
            };
            assert_eq!(
                unqualified_reasons(
                    Platform::MacOs,
                    &hardware,
                    &normal(),
                    Some(MIN_FREE_DISK_BYTES)
                ),
                ["thermal state unknown"],
                "{sample}"
            );
        }
    }

    #[test]
    fn a_reported_limit_or_warning_overrides_clear_notes() {
        let clear = "Note: No thermal warning level has been recorded\n\
                     Note: No performance warning level has been recorded\n\
                     CPU_Speed_Limit = 100";
        for (extra, expected) in [
            ("", "nominal"),
            ("CPU_Scheduler_Limit = 100", "nominal"),
            ("CPU_Speed_Limit = 72", "throttled"),
            ("CPU_Scheduler_Limit = 60", "throttled"),
            ("Performance warning level set to 1.", "warning"),
        ] {
            assert_eq!(
                parse_pmset_therm(&format!("{clear}\n{extra}")).as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn truncated_or_unrecognized_power_sources_do_not_count_as_ac() {
        for text in [
            "Now drawing from 'AC Power",
            "Not drawing from 'AC Power'",
            "Now drawing from 'ac'",
            "Now drawing from 'AC Power' or 'Battery Power'",
            "Now drawing from 'AC Power'\nNow drawing from 'Battery Power'",
        ] {
            assert_eq!(parse_pmset_batt(text), None, "{text}");
        }
        assert_eq!(
            parse_pmset_batt("Now drawing from 'UPS Power'").as_deref(),
            Some("ups")
        );
    }

    #[test]
    fn performance_levels() {
        let m5 = [("Super".to_owned(), 6), ("Performance".to_owned(), 12)];
        assert_eq!(performance_cores(&m5), Some(12));
        let m4 = [("Performance".to_owned(), 10), ("Efficiency".to_owned(), 4)];
        assert_eq!(performance_cores(&m4), Some(10));
        assert_eq!(performance_cores(&[("P".to_owned(), 8)]), Some(8));
        assert_eq!(performance_cores(&[]), None);
    }

    #[test]
    fn disks() {
        let info = "   Mount Point:               /System/Volumes/Data\n\
                    \x20  File System Personality:   APFS\n\
                    \x20  Protocol:                  Apple Fabric\n\
                    \x20  Device Location:           Internal\n\
                    \x20  Solid State:               Yes\n";
        assert_eq!(parse_diskutil(info).as_deref(), Some("APFS internal SSD"));
        assert_eq!(
            parse_diskutil("File System Personality: ExFAT\nSolid State: No\n").as_deref(),
            Some("ExFAT HDD")
        );
        assert_eq!(parse_diskutil("Device Location: Internal\n"), None);
        let df = "Filesystem   1024-blocks       Used Available Capacity  Mounted on\n\
                  /dev/disk3s5  1948404040 1855966320  41584360    98%    /System/Volumes/Data\n";
        assert_eq!(
            parse_df(df),
            Some(DiskFree {
                device: "/dev/disk3s5".into(),
                available_bytes: 41_584_360 * 1024,
                mount_point: "/System/Volumes/Data".into(),
            })
        );
        let spaced = "Filesystem 1024-blocks Used Available Capacity Mounted on\n\
                      /dev/sdb1 100 50 50 50% /mnt/my disk\n";
        assert_eq!(parse_df(spaced).unwrap().mount_point, "/mnt/my disk");
        assert_eq!(parse_df("Filesystem\n"), None);
    }

    #[test]
    fn linux_files() {
        assert_eq!(
            parse_os_release("NAME=\"Ubuntu\"\nPRETTY_NAME=\"Ubuntu 24.04.3 LTS\"\nID=ubuntu\n")
                .as_deref(),
            Some("Ubuntu 24.04.3 LTS")
        );
        let cpuinfo = "processor\t: 0\nmodel name\t: AMD Ryzen 9 7950X 16-Core Processor\n\
                       physical id\t: 0\ncore id\t\t: 0\nflags\t\t: fpu vme hypervisor\n\n\
                       processor\t: 1\nmodel name\t: AMD Ryzen 9 7950X 16-Core Processor\n\
                       physical id\t: 0\ncore id\t\t: 0\n\n\
                       processor\t: 2\nphysical id\t: 0\ncore id\t\t: 1\n\n\
                       processor\t: 3\nphysical id\t: 1\ncore id\t\t: 1\n";
        assert_eq!(
            parse_cpuinfo(cpuinfo),
            CpuInfo {
                model: Some("AMD Ryzen 9 7950X 16-Core Processor".into()),
                physical_cores: Some(3),
                hypervisor: true,
            }
        );
        // Without topology lines, every processor counts.
        assert_eq!(
            parse_cpuinfo("processor : 0\nprocessor : 1\n").physical_cores,
            Some(2)
        );
        assert_eq!(
            parse_meminfo("MemTotal:       131072000 kB\nMemFree: 1 kB\n"),
            Some(131_072_000 * 1024)
        );
        assert_eq!(
            parse_mem_available("MemTotal: 8 kB\nMemFree: 1 kB\nMemAvailable:    6291456 kB\n"),
            Some(6_291_456 * 1024)
        );
        assert_eq!(parse_mem_available("MemTotal: 8 kB\n"), None);
        let psi = "some avg10=0.52 avg60=0.10 avg300=0.02 total=1234\n\
                   full avg10=0.00 avg60=0.00 avg300=0.00 total=0\n";
        assert_eq!(parse_psi_some_avg10(psi), Some(0.52));
        assert_eq!(parse_psi_some_avg10("full avg10=1.00\n"), None);
        assert_eq!(
            parse_status_cpus("Name:\tquip\nCpus_allowed_list:\t2-3\n").as_deref(),
            Some("2-3")
        );
        assert_eq!(
            parse_nvidia_model("Model: \t\t NVIDIA GeForce RTX 4090\nIRQ: 1\n").as_deref(),
            Some("NVIDIA GeForce RTX 4090")
        );
        assert_eq!(
            parse_nvidia_version(
                "NVRM version: NVIDIA UNIX x86_64 Kernel Module  580.95.05  Tue Sep 23 2025\n\
                 GCC version: gcc version 13.3.0\n"
            )
            .as_deref(),
            Some("580.95.05")
        );
        assert_eq!(
            parse_nvidia_version(
                "NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  570.86.15  Release Build\n"
            )
            .as_deref(),
            None
        );
    }

    #[test]
    fn mounts() {
        let mountinfo = "22 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw\n\
                         30 22 0:26 / /tmp rw shared:2 - tmpfs tmpfs rw\n\
                         31 22 259:3 / /mnt/my\\040disk rw - xfs /dev/sdb1 rw\n\
                         32 22 259:4 / /tmpfiles rw - ext4 /dev/sdc1 rw\n";
        let mount = |path| parse_mountinfo(mountinfo, path).unwrap();
        assert_eq!(mount("/home/u/x").fstype, "ext4");
        assert_eq!(mount("/home/u/x").source, "/dev/nvme0n1p2");
        assert_eq!(mount("/tmp/quip perf").fstype, "tmpfs");
        assert_eq!(mount("/tmp").fstype, "tmpfs");
        assert_eq!(mount("/tmpfiles/a").source, "/dev/sdc1");
        assert_eq!(mount("/mnt/my disk/state").fstype, "xfs");
        assert_eq!(mount("/mnt/my disk/state").mount_point, "/mnt/my disk");
        assert_eq!(parse_mountinfo("garbage\n", "/"), None);
    }

    #[test]
    fn linux_power_sources() {
        let supply = |kind: &str, online: &str, status: &str| PowerSupply {
            kind: kind.into(),
            online: online.into(),
            status: status.into(),
        };
        assert_eq!(linux_power_source(&[]), "ac");
        assert_eq!(
            linux_power_source(&[supply("Battery", "", "Discharging")]),
            "battery"
        );
        assert_eq!(
            linux_power_source(&[supply("Mains", "1", ""), supply("Battery", "", "Charging")]),
            "ac"
        );
        assert_eq!(linux_power_source(&[supply("Battery", "", "Full")]), "ac");
    }

    fn qualified_mac() -> Hardware {
        Hardware {
            power: Some("ac".into()),
            thermal: Some("nominal".into()),
            low_power_mode: Some(false),
            ..Hardware::default()
        }
    }

    fn normal() -> Pressure {
        Pressure {
            memory: Some("normal".into()),
            ..Pressure::default()
        }
    }

    #[test]
    fn preconditions() {
        let enough = Some(MIN_FREE_DISK_BYTES);
        assert!(
            unqualified_reasons(Platform::MacOs, &qualified_mac(), &normal(), enough).is_empty()
        );
        let reasons = unqualified_reasons(
            Platform::MacOs,
            &Hardware {
                power: Some("battery".into()),
                thermal: Some("throttled".into()),
                low_power_mode: Some(true),
                ..Hardware::default()
            },
            &Pressure {
                memory: Some("warn".into()),
                ..Pressure::default()
            },
            Some(MIN_FREE_DISK_BYTES - 1),
        );
        assert_eq!(
            reasons,
            [
                "power: battery (AC power required)",
                "Low Power Mode is on",
                "thermal state: throttled",
                "free disk: 4.0 GiB, below 4 GiB",
                "memory pressure: warn",
            ]
        );
        assert_eq!(
            unqualified_reasons(
                Platform::MacOs,
                &Hardware::default(),
                &Pressure::default(),
                None
            ),
            [
                "power source unknown",
                "Low Power Mode unknown",
                "thermal state unknown",
                "free disk unknown",
                "memory pressure unknown",
            ]
        );
        // Linux has no thermal or Low Power Mode check, but a CPU pressure
        // one.
        let linux = Hardware {
            power: Some("ac".into()),
            ..Hardware::default()
        };
        assert!(unqualified_reasons(Platform::Linux, &linux, &normal(), enough).is_empty());
        let busy = Pressure {
            cpu_some_avg10: Some(12.5),
            ..normal()
        };
        assert_eq!(
            unqualified_reasons(Platform::Linux, &linux, &busy, enough),
            ["CPU pressure: some avg10 12.50, limit 10"]
        );
        assert_eq!(macos_pressure("1\n").as_deref(), Some("normal"));
        assert_eq!(macos_pressure("4").as_deref(), Some("critical"));
        assert_eq!(macos_pressure("9"), None);
    }

    #[test]
    fn profile_ids_name_hardware_not_hosts() {
        let mac = Hardware {
            cpu: Some("Apple M5 Max".into()),
            memory_bytes: Some(137_438_953_472),
            ..Hardware::default()
        };
        assert_eq!(
            suggested_profile_id(Platform::MacOs, &mac),
            "mac-m5max-128g"
        );
        let linux = Hardware {
            cpu: Some("AMD Ryzen 9 7950X 16-Core Processor".into()),
            memory_bytes: Some(131_072_000 * 1024),
            ..Hardware::default()
        };
        assert_eq!(
            suggested_profile_id(Platform::Linux, &linux),
            format!("linux-{}-ryzen-9-7950x-125g", std::env::consts::ARCH)
        );
        let xeon = Hardware {
            cpu: Some("Intel(R) Xeon(R) Gold 6338 CPU @ 2.00GHz".into()),
            ..Hardware::default()
        };
        assert_eq!(
            suggested_profile_id(Platform::Linux, &xeon),
            format!("linux-{}-xeon-gold-6338", std::env::consts::ARCH)
        );
        let id = suggested_profile_id(Platform::Linux, &Hardware::default());
        assert!(valid_profile_id(&id), "{id}");
    }

    #[test]
    fn the_fingerprint_names_the_hardware_not_the_machine() {
        use quip_runtime::capacity::host::{LinuxFacts, MacFacts, linux::KernelGpu};
        let linux = |gpus: &[(&str, Option<&str>)]| HostFacts {
            os: "linux".into(),
            arch: "x86_64".into(),
            platform: PlatformFacts::Linux(LinuxFacts {
                memory_total_kib: Some(131_072_000),
                cpu: Some("AMD Ryzen 9 7950X 16-Core Processor".into()),
                gpus: gpus
                    .iter()
                    .map(|(model, uuid)| KernelGpu {
                        model: (*model).into(),
                        uuid: uuid.map(Into::into),
                    })
                    .collect(),
                driver: Some("595.91.07".into()),
            }),
        };
        const FAST: &str = "NVIDIA GeForce RTX 4090";
        const SLOW: &str = "NVIDIA GeForce RTX 3090";
        let low = "GPU-0b3c56a1-8d2e-4f7a-9c11-2e5d6f708192";
        let high = "GPU-f1e2d3c4-b5a6-4978-8a6b-5c4d3e2f1a0b";
        let capacity = |facts: &HostFacts| fingerprint(&facts.fingerprint_facts());

        // The same parts in another machine: other UUIDs, which sort the
        // GPUs the other way round. The capacity code tells the two apart;
        // a report does not.
        let one = linux(&[(FAST, Some(low)), (SLOW, Some(high))]);
        let other = linux(&[(FAST, Some(high)), (SLOW, Some(low))]);
        assert_ne!(capacity(&one), capacity(&other));
        assert_eq!(
            hardware_fingerprint(one.clone()),
            hardware_fingerprint(other)
        );
        // Without UUIDs, as before the driver initializes the GPUs, it is
        // the capacity code's fingerprint.
        let unnamed = linux(&[(FAST, None), (SLOW, None)]);
        assert_eq!(hardware_fingerprint(one.clone()), capacity(&unnamed));
        // Other hardware still differs: a GPU model, the driver or memory.
        let slower = linux(&[(SLOW, Some(low)), (SLOW, Some(high))]);
        assert_ne!(
            hardware_fingerprint(one.clone()),
            hardware_fingerprint(slower)
        );
        let mut driver = one.clone();
        if let PlatformFacts::Linux(facts) = &mut driver.platform {
            facts.driver = Some("580.65.06".into());
        }
        assert_ne!(
            hardware_fingerprint(one.clone()),
            hardware_fingerprint(driver)
        );
        let mut memory = one.clone();
        if let PlatformFacts::Linux(facts) = &mut memory.platform {
            facts.memory_total_kib = Some(65_536_000);
        }
        assert_ne!(hardware_fingerprint(one), hardware_fingerprint(memory));

        // A Mac's facts name no single device.
        let mac = HostFacts {
            os: "macos".into(),
            arch: "aarch64".into(),
            platform: PlatformFacts::Mac(MacFacts {
                model: Some("Mac17,7".into()),
                chip: Some("Apple M5 Max".into()),
                memory_bytes: Some(128 << 30),
                os_version: Some("27.2".into()),
                wired_limit_mb: Some(0),
                translated: false,
            }),
        };
        assert_eq!(hardware_fingerprint(mac.clone()), capacity(&mac));
    }

    #[test]
    fn this_host_reports_its_facts() {
        let directory = tempfile::tempdir().unwrap();
        let hardware = collect("test-host", directory.path());
        assert_eq!(hardware.profile_id, "test-host");
        assert!(hardware.host_fingerprint.starts_with("sha256:"));
        let facts = HostFacts::detect();
        if facts
            .linux()
            .is_none_or(|linux| linux.gpus.iter().all(|gpu| gpu.uuid.is_none()))
        {
            assert_eq!(
                hardware.host_fingerprint,
                quip_runtime::capacity::host_fingerprint()
            );
        }
        if Platform::current() != Platform::Other {
            assert!(hardware.os.is_some(), "{hardware:?}");
            assert!(hardware.kernel.is_some(), "{hardware:?}");
            assert!(hardware.memory_bytes.is_some_and(|bytes| bytes > 0));
            assert!(hardware.cores_physical.is_some_and(|cores| cores > 0));
            assert!(hardware.power.is_some(), "{hardware:?}");
            assert!(free_disk_bytes(directory.path()).is_some());
        }
        let id = suggested_profile_id(Platform::current(), &hardware);
        assert!(valid_profile_id(&id), "{id}");
        // Pressure reads without failing; its value depends on the host.
        let pressure = pressure();
        if Platform::current() == Platform::MacOs {
            assert!(pressure.memory.is_some(), "{pressure:?}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sysctl_numbers_read_without_a_process() {
        assert!(sysctl_number("hw.ncpu").is_some_and(|cpus| cpus > 0));
        assert!(sysctl_number("hw.memsize").is_some_and(|bytes| bytes > 0));
        assert!(sysctl_number("kern.memorystatus_vm_pressure_level").is_some());
        assert_eq!(sysctl_number("kern.osproductversion"), None);
        assert_eq!(sysctl_number("quip.no.such.name"), None);
    }
}
