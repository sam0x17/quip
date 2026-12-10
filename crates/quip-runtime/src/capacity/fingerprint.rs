//! The hardware facts that bound context capacity and the host fingerprint
//! that digests them.
//!
//! Every process on a host must compute the same facts, because the doctor
//! checks receipts in its own process and the daemon in the service's. Facts
//! that differ between processes, such as a cgroup memory limit, stay out.

use serde::{Deserialize, Serialize};
use std::{path::Path, sync::OnceLock};

/// The fact set and digest version. Receipts from earlier versions are stale.
pub const HOST_FINGERPRINT_SCHEMA: &str = "quip-capacity-host-v2";
const MAX_FACTS: usize = 64;
/// How long to wait for the NVIDIA driver to initialize a GPU whose
/// information file has no UUID yet.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const DEVICE_OPEN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// One named hardware fact, such as `driver` = `595.91.07`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostFact {
    pub name: String,
    pub value: String,
}

impl HostFact {
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
        }
    }

    /// The fact's name for people, such as `driver` or `GPU 2 UUID`.
    pub fn label(name: &str) -> String {
        let fixed = match name {
            "os" => "operating system",
            "arch" => "architecture",
            "hw.model" => "Mac model",
            "machdep.cpu.brand_string" => "chip",
            "hw.memsize" => "unified memory",
            "macos_major" => "macOS version",
            "iogpu.wired_limit_mb" => "GPU wired memory limit",
            "memory_gib" => "memory",
            "cpu" => "CPU",
            "driver" => "driver",
            _ => "",
        };
        if !fixed.is_empty() {
            return fixed.into();
        }
        let gpu = name.strip_prefix("gpu.").and_then(|rest| {
            let (index, field) = rest.split_once('.')?;
            let index = index.parse::<usize>().ok()?;
            let device = if index == 0 {
                "GPU".to_owned()
            } else {
                format!("GPU {}", index + 1)
            };
            match field {
                "model" => Some(device),
                "uuid" => Some(format!("{device} UUID")),
                _ => None,
            }
        });
        gpu.unwrap_or_else(|| name.to_owned())
    }

    /// The value for people, with byte counts in GiB and GPU UUIDs cut to
    /// their first 8 hexadecimal digits, such as `GPU-0b3c56a1…`, so output
    /// that people paste elsewhere does not carry the whole hardware ID.
    pub fn display_value(name: &str, value: &str) -> String {
        match name {
            "hw.memsize" => value
                .parse::<u64>()
                .map(|bytes| format!("{} GiB", bytes.div_ceil(1 << 30)))
                .unwrap_or_else(|_| value.to_owned()),
            "memory_gib" => format!("{value} GiB"),
            "iogpu.wired_limit_mb" if value == "0" => "OS default".into(),
            "iogpu.wired_limit_mb" => format!("{value} MB"),
            _ if Self::is_gpu_uuid(name) => {
                const SHOWN: usize = "GPU-".len() + 8;
                if value.chars().count() > SHOWN {
                    format!("{}…", value.chars().take(SHOWN).collect::<String>())
                } else {
                    value.to_owned()
                }
            }
            _ => value.to_owned(),
        }
    }

    fn is_gpu_uuid(name: &str) -> bool {
        name.strip_prefix("gpu.")
            .and_then(|rest| rest.split_once('.'))
            .is_some_and(|(index, field)| field == "uuid" && index.parse::<usize>().is_ok())
    }
}

/// This host's facts, read once per process.
pub fn host_facts() -> &'static [HostFact] {
    static FACTS: OnceLock<Vec<HostFact>> = OnceLock::new();
    FACTS.get_or_init(detect)
}

/// A stable digest of [`host_facts`]: the platform, memory, processor, OS
/// major version and GPU wired limit on a Mac, and the memory, processor,
/// GPU models and UUIDs and NVIDIA driver on Linux. It omits host names and
/// user identities.
pub fn host_fingerprint() -> &'static str {
    static FINGERPRINT: OnceLock<String> = OnceLock::new();
    FINGERPRINT.get_or_init(|| fingerprint(host_facts()))
}

/// The digest of a fact list under [`HOST_FINGERPRINT_SCHEMA`].
pub fn fingerprint(facts: &[HostFact]) -> String {
    let lines: Vec<String> = facts
        .iter()
        .map(|fact| format!("{}={}", fact.name, fact.value))
        .collect();
    let mut parts = vec![HOST_FINGERPRINT_SCHEMA];
    parts.extend(lines.iter().map(String::as_str));
    super::digest(&parts)
}

/// Fact lists a report may hold: bounded, named and free of control characters.
pub(super) fn valid_facts(facts: &[HostFact]) -> bool {
    facts.len() <= MAX_FACTS
        && facts.iter().all(|fact| {
            !fact.name.is_empty()
                && fact.name.len() <= 64
                && fact.value.len() <= 1024
                && !fact.name.contains('=')
                && ![&fact.name, &fact.value]
                    .iter()
                    .any(|text| text.chars().any(char::is_control))
        })
}

fn detect() -> Vec<HostFact> {
    let mut facts = vec![
        HostFact::new("os", std::env::consts::OS),
        HostFact::new("arch", std::env::consts::ARCH),
    ];
    facts.extend(platform_facts());
    facts
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn platform_facts() -> Vec<HostFact> {
    use sysctl::Sysctl;
    let read = |name: &str| {
        sysctl::Ctl::new(name)
            .and_then(|ctl| ctl.value_string())
            .ok()
    };
    mac_facts(&MacSysctls {
        model: read("hw.model"),
        chip: read("machdep.cpu.brand_string"),
        memory_bytes: read("hw.memsize"),
        os_version: read("kern.osproductversion"),
        wired_limit_mb: read("iogpu.wired_limit_mb"),
    })
}

#[cfg(target_os = "linux")]
fn platform_facts() -> Vec<HostFact> {
    let read = |path: &Path| std::fs::read_to_string(path).ok();
    linux_facts(&LinuxSources {
        meminfo: read("/proc/meminfo".as_ref()),
        cpuinfo: read("/proc/cpuinfo".as_ref()),
        gpu_information: gpu_information("/proc/driver/nvidia/gpus".as_ref(), open_nvidia_device),
        nvidia_version: read("/proc/driver/nvidia/version".as_ref()),
    })
}

/// Each GPU's `information` file under `root`. The NVIDIA driver prints a
/// GPU's `GPU UUID:` line only after it has initialized the GPU, which the
/// first open of its device file does, and keeps it until the module is
/// unloaded. Without a persistence daemon, a process that read the file
/// before anything opened the GPU would otherwise digest different facts
/// from one that read it later. So a GPU listed without a UUID is opened once
/// with `open(minor)`, as `nvidia-smi` would open it, and its file is read
/// again.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn gpu_information(root: &Path, open: impl Fn(u32) -> bool) -> Vec<String> {
    let read = |path: &Path| std::fs::read_to_string(path).ok();
    std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let path = entry.path().join("information");
            let info = read(&path)?;
            if gpu_uuid(&info).is_some() {
                return Some(info);
            }
            let opened = information_field(&info, "Device Minor")
                .and_then(|minor| minor.parse::<u32>().ok())
                .is_some_and(&open);
            Some(opened.then(|| read(&path)).flatten().unwrap_or(info))
        })
        .collect()
}

/// Open and close `/dev/nvidia<minor>`, which makes the driver initialize
/// the GPU and cache its UUID. The open runs on its own thread so a stuck
/// driver delays the facts by at most [`DEVICE_OPEN_TIMEOUT`].
#[cfg(target_os = "linux")]
fn open_nvidia_device(minor: u32) -> bool {
    let (sender, receiver) = std::sync::mpsc::channel();
    let path = format!("/dev/nvidia{minor}");
    let spawned = std::thread::Builder::new()
        .name("quip-gpu-open".into())
        .spawn(move || {
            let _ = sender.send(std::fs::File::open(path).is_ok());
        });
    spawned.is_ok() && receiver.recv_timeout(DEVICE_OPEN_TIMEOUT) == Ok(true)
}

#[cfg(not(any(all(target_os = "macos", target_arch = "aarch64"), target_os = "linux")))]
fn platform_facts() -> Vec<HostFact> {
    Vec::new()
}

/// Raw sysctl values on an Apple Silicon Mac. Absent values are omitted.
#[cfg_attr(
    not(all(target_os = "macos", target_arch = "aarch64")),
    allow(dead_code)
)]
pub(super) struct MacSysctls {
    pub model: Option<String>,
    pub chip: Option<String>,
    pub memory_bytes: Option<String>,
    /// `kern.osproductversion`, such as `27.2.1`.
    pub os_version: Option<String>,
    /// `iogpu.wired_limit_mb`: 0 is the OS default, and older systems lack it.
    pub wired_limit_mb: Option<String>,
}

#[cfg_attr(
    not(all(target_os = "macos", target_arch = "aarch64")),
    allow(dead_code)
)]
pub(super) fn mac_facts(sysctls: &MacSysctls) -> Vec<HostFact> {
    let mut facts = Vec::new();
    for (name, value) in [
        ("hw.model", &sysctls.model),
        ("machdep.cpu.brand_string", &sysctls.chip),
        ("hw.memsize", &sysctls.memory_bytes),
    ] {
        if let Some(value) = value {
            facts.push(HostFact::new(name, value.trim()));
        }
    }
    if let Some(major) = sysctls
        .os_version
        .as_deref()
        .and_then(|version| version.trim().split('.').next())
        .filter(|major| !major.is_empty() && major.bytes().all(|byte| byte.is_ascii_digit()))
    {
        facts.push(HostFact::new("macos_major", major));
    }
    if let Some(limit) = &sysctls.wired_limit_mb {
        facts.push(HostFact::new("iogpu.wired_limit_mb", limit.trim()));
    }
    facts
}

/// Raw `/proc` files on Linux. Absent files are omitted.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) struct LinuxSources {
    pub meminfo: Option<String>,
    pub cpuinfo: Option<String>,
    /// Each `/proc/driver/nvidia/gpus/*/information` file.
    pub gpu_information: Vec<String>,
    /// `/proc/driver/nvidia/version`.
    pub nvidia_version: Option<String>,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn linux_facts(sources: &LinuxSources) -> Vec<HostFact> {
    let mut facts = Vec::new();
    if let Some(kib) = sources.meminfo.as_deref().and_then(|info| {
        info.lines().find_map(|line| {
            line.strip_prefix("MemTotal:")?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
        })
    }) {
        // Kernel reservations shift MemTotal slightly between boots.
        facts.push(HostFact::new(
            "memory_gib",
            kib.div_ceil(1024 * 1024).to_string(),
        ));
    }
    if let Some(model) = sources.cpuinfo.as_deref().and_then(|info| {
        info.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key.trim() == "model name").then(|| value.trim().to_owned())
        })
    }) {
        facts.push(HostFact::new("cpu", model));
    }
    let mut gpus: Vec<(String, String)> = sources
        .gpu_information
        .iter()
        .filter_map(|info| {
            let model = information_field(info, "Model")?;
            Some((gpu_uuid(info).unwrap_or_default(), model))
        })
        .collect();
    gpus.sort();
    for (index, (uuid, model)) in gpus.into_iter().enumerate() {
        facts.push(HostFact::new(format!("gpu.{index}.model"), model));
        if !uuid.is_empty() {
            facts.push(HostFact::new(format!("gpu.{index}.uuid"), uuid));
        }
    }
    if let Some(version) = sources.nvidia_version.as_deref().and_then(driver_version) {
        facts.push(HostFact::new("driver", version));
    }
    facts
}

/// A nonempty `key: value` field of a GPU's `information` file.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn information_field(info: &str, key: &str) -> Option<String> {
    info.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        (name.trim() == key)
            .then(|| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    })
}

/// The GPU's UUID, such as `GPU-0b3c56a1-8d2e-…`. Older closed drivers print
/// `GPU-????????-…` before the GPU is initialized, which counts as absent.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn gpu_uuid(info: &str) -> Option<String> {
    information_field(info, "GPU UUID").filter(|uuid| {
        uuid.strip_prefix("GPU-").is_some_and(|hex| {
            hex.bytes().any(|byte| byte.is_ascii_hexdigit())
                && hex
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
        })
    })
}

/// The kernel module version from `/proc/driver/nvidia/version`, such as
/// `NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  595.91.07  ...`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn driver_version(text: &str) -> Option<String> {
    let line = text
        .lines()
        .find_map(|line| line.strip_prefix("NVRM version:"))?;
    line.split_whitespace()
        .find(|word| {
            word.contains('.')
                && word
                    .split('.')
                    .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        })
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GPU: &str = "Model: \t\t NVIDIA GeForce RTX 4090\nIRQ:   \t\t 202\n\
                       GPU UUID: \t GPU-0b3c56a1-8d2e-4f7a-9c11-2e5d6f708192\n\
                       Video BIOS: \t 95.02.18.00.e0\nBus Type: \t PCIe\n\
                       Bus Location: \t 0000:01:00.0\nDevice Minor: \t 0\n\
                       GPU Firmware: \t 595.91.07\n";
    const UUID_LINE: &str = "GPU UUID: \t GPU-0b3c56a1-8d2e-4f7a-9c11-2e5d6f708192\n";
    const DRIVER: &str = "NVRM version: NVIDIA UNIX Open Kernel Module for x86_64  595.91.07  \
                          Release Build  (dvs-builder@U22-I3-B08-02-2)  Wed Jul 29 03:01:16 UTC \
                          2026\nGCC version:  gcc version 15.2.0 (Ubuntu 15.2.0-16ubuntu1)\n";

    fn linux() -> LinuxSources {
        LinuxSources {
            meminfo: Some("MemTotal:       65520244 kB\nMemFree:        1 kB\n".into()),
            cpuinfo: Some(
                "processor\t: 0\nmodel name\t: AMD Ryzen 9 7950X 16-Core Processor\n".into(),
            ),
            gpu_information: vec![GPU.into()],
            nvidia_version: Some(DRIVER.into()),
        }
    }

    fn mac() -> MacSysctls {
        MacSysctls {
            model: Some("Mac17,6".into()),
            chip: Some("Apple M5 Max".into()),
            memory_bytes: Some("137438953472".into()),
            os_version: Some("27.2.1".into()),
            wired_limit_mb: Some("0".into()),
        }
    }

    fn with_platform(os: &str, arch: &str, mut platform: Vec<HostFact>) -> Vec<HostFact> {
        let mut facts = vec![HostFact::new("os", os), HostFact::new("arch", arch)];
        facts.append(&mut platform);
        facts
    }

    #[test]
    fn linux_facts_name_memory_cpu_gpu_and_driver_with_a_golden_digest() {
        let facts = with_platform("linux", "x86_64", linux_facts(&linux()));
        let named: Vec<(&str, &str)> = facts
            .iter()
            .map(|fact| (fact.name.as_str(), fact.value.as_str()))
            .collect();
        assert_eq!(
            named,
            [
                ("os", "linux"),
                ("arch", "x86_64"),
                ("memory_gib", "63"),
                ("cpu", "AMD Ryzen 9 7950X 16-Core Processor"),
                ("gpu.0.model", "NVIDIA GeForce RTX 4090"),
                ("gpu.0.uuid", "GPU-0b3c56a1-8d2e-4f7a-9c11-2e5d6f708192"),
                ("driver", "595.91.07"),
            ]
        );
        // A change here invalidates every Linux receipt. Bump the schema
        // name with it.
        assert_eq!(
            fingerprint(&facts),
            "sha256:c2333b079900318cecfee2d97168c13ff0c4e4903d300b49bc581beef1c5a32d"
        );
    }

    #[test]
    fn mac_facts_add_the_os_major_version_and_wired_limit_with_a_golden_digest() {
        let facts = with_platform("macos", "aarch64", mac_facts(&mac()));
        let named: Vec<(&str, &str)> = facts
            .iter()
            .map(|fact| (fact.name.as_str(), fact.value.as_str()))
            .collect();
        assert_eq!(
            named,
            [
                ("os", "macos"),
                ("arch", "aarch64"),
                ("hw.model", "Mac17,6"),
                ("machdep.cpu.brand_string", "Apple M5 Max"),
                ("hw.memsize", "137438953472"),
                ("macos_major", "27"),
                ("iogpu.wired_limit_mb", "0"),
            ]
        );
        assert_eq!(
            fingerprint(&facts),
            "sha256:326ec2a64fcb4111931a44c0f545a577c61422b69111ada4dbeb5b006ba3f29f"
        );
        // A point release keeps the fingerprint; a major release or a
        // raised wired limit changes it.
        let point = MacSysctls {
            os_version: Some("27.3".into()),
            ..mac()
        };
        assert_eq!(
            fingerprint(&with_platform("macos", "aarch64", mac_facts(&point))),
            fingerprint(&facts)
        );
        for changed in [
            MacSysctls {
                os_version: Some("28.0".into()),
                ..mac()
            },
            MacSysctls {
                wired_limit_mb: Some("110000".into()),
                ..mac()
            },
            MacSysctls {
                wired_limit_mb: None,
                ..mac()
            },
        ] {
            assert_ne!(
                fingerprint(&with_platform("macos", "aarch64", mac_facts(&changed))),
                fingerprint(&facts)
            );
        }
    }

    #[test]
    fn gpus_sort_by_uuid_and_unreadable_sources_are_omitted() {
        let second = GPU
            .replace("RTX 4090", "RTX 6000 Ada Generation")
            .replace("GPU-0b3c", "GPU-0000");
        let facts = linux_facts(&LinuxSources {
            meminfo: None,
            cpuinfo: Some("vendor_id: x\n".into()),
            gpu_information: vec![GPU.into(), second, "Model: \nIRQ: 1\n".into()],
            nvidia_version: Some("NVRM version: unparsable\n".into()),
        });
        let names: Vec<&str> = facts.iter().map(|fact| fact.name.as_str()).collect();
        assert_eq!(
            names,
            ["gpu.0.model", "gpu.0.uuid", "gpu.1.model", "gpu.1.uuid"]
        );
        assert_eq!(facts[0].value, "NVIDIA GeForce RTX 6000 Ada Generation");
        assert_eq!(HostFact::label("gpu.1.uuid"), "GPU 2 UUID");
        assert_eq!(HostFact::label("gpu.0.model"), "GPU");
        assert_eq!(HostFact::label("driver"), "driver");
        assert_eq!(
            HostFact::display_value("hw.memsize", "206158430208"),
            "192 GiB"
        );
        assert_eq!(
            HostFact::display_value("gpu.1.uuid", "GPU-0b3c56a1-8d2e-4f7a-9c11-2e5d6f708192"),
            "GPU-0b3c56a1…"
        );
        assert_eq!(
            HostFact::display_value("gpu.0.uuid", "GPU-0b3c56a1"),
            "GPU-0b3c56a1"
        );
        assert_eq!(
            HostFact::display_value("gpu.0.model", "NVIDIA GeForce RTX 4090"),
            "NVIDIA GeForce RTX 4090"
        );
        assert_eq!(
            driver_version("NVRM version: NVIDIA UNIX x86_64 Kernel Module  550.54.14  Thu\n")
                .as_deref(),
            Some("550.54.14")
        );
    }

    #[test]
    fn a_gpu_the_driver_has_not_initialized_has_no_uuid_fact() {
        // The open kernel module leaves the line out until the first open of
        // the GPU; older closed drivers print a placeholder.
        let initialized = with_platform("linux", "x86_64", linux_facts(&linux()));
        for information in [
            GPU.replace(UUID_LINE, ""),
            GPU.replace(
                "GPU-0b3c56a1-8d2e-4f7a-9c11-2e5d6f708192",
                "GPU-????????-????-????-????-????????????",
            ),
        ] {
            let facts = linux_facts(&LinuxSources {
                gpu_information: vec![information],
                ..linux()
            });
            let names: Vec<&str> = facts.iter().map(|fact| fact.name.as_str()).collect();
            assert_eq!(names, ["memory_gib", "cpu", "gpu.0.model", "driver"]);
            assert_ne!(
                fingerprint(&with_platform("linux", "x86_64", facts)),
                fingerprint(&initialized)
            );
        }
    }

    #[test]
    fn a_gpu_listed_without_a_uuid_is_opened_once_and_read_again() {
        let root = tempfile::tempdir().unwrap();
        let write = |bus: &str, information: &str| {
            let directory = root.path().join(bus);
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(directory.join("information"), information).unwrap();
        };
        let second = GPU
            .replace("GPU-0b3c", "GPU-0000")
            .replace("Device Minor: \t 0", "Device Minor: \t 1");
        write("0000:01:00.0", &GPU.replace(UUID_LINE, ""));
        write("0000:02:00.0", &second);
        // The fake driver caches the UUID when the GPU is opened.
        let opened = std::cell::RefCell::new(Vec::new());
        let information = gpu_information(root.path(), |minor| {
            opened.borrow_mut().push(minor);
            write("0000:01:00.0", GPU);
            true
        });
        assert_eq!(*opened.borrow(), [0]);
        let facts = linux_facts(&LinuxSources {
            gpu_information: information,
            ..linux()
        });
        let uuids: Vec<&str> = facts
            .iter()
            .filter(|fact| fact.name.ends_with(".uuid"))
            .map(|fact| fact.value.as_str())
            .collect();
        assert_eq!(
            uuids,
            [
                "GPU-000056a1-8d2e-4f7a-9c11-2e5d6f708192",
                "GPU-0b3c56a1-8d2e-4f7a-9c11-2e5d6f708192",
            ]
        );

        // A GPU that cannot be opened, or names no device, keeps the file as
        // read, and an initialized GPU is never opened.
        write("0000:01:00.0", &GPU.replace(UUID_LINE, ""));
        write(
            "0000:03:00.0",
            &GPU.replace(UUID_LINE, "")
                .replace("Device Minor: \t 0\n", ""),
        );
        opened.borrow_mut().clear();
        let information = gpu_information(root.path(), |minor| {
            opened.borrow_mut().push(minor);
            false
        });
        assert_eq!(*opened.borrow(), [0]);
        assert_eq!(information.len(), 3);
        assert_eq!(
            information
                .iter()
                .filter(|info| gpu_uuid(info).is_some())
                .count(),
            1
        );
        assert!(gpu_information(&root.path().join("missing"), |_| unreachable!()).is_empty());
    }

    #[test]
    fn this_host_has_a_stable_fingerprint_of_its_facts() {
        assert_eq!(host_fingerprint(), fingerprint(host_facts()));
        assert!(host_fingerprint().starts_with("sha256:"));
        assert_eq!(host_fingerprint().len(), "sha256:".len() + 64);
        assert!(valid_facts(host_facts()));
        let memory = if cfg!(target_os = "linux") {
            "memory_gib"
        } else {
            "hw.memsize"
        };
        if cfg!(any(
            target_os = "linux",
            all(target_os = "macos", target_arch = "aarch64")
        )) {
            assert!(
                host_facts().iter().any(|fact| fact.name == memory),
                "{:?}",
                host_facts()
            );
        }
    }
}
