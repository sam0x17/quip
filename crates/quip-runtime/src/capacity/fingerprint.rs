//! The hardware facts that bound context capacity and the host fingerprint
//! that digests them.
//!
//! Every process on a host must compute the same facts, because the doctor
//! checks receipts in its own process and the daemon in the service's. Facts
//! that differ between processes, such as a cgroup memory limit, stay out.
//! Some facts change while a process runs: `sudo sysctl
//! iogpu.wired_limit_mb=…` raises a Mac's GPU wired limit without a reboot.
//! So nothing caches them; the daemon reads them again each time it builds a
//! capacity target, at every engine launch.

use super::host::HostFacts;
use serde::{Deserialize, Serialize};

/// The fact set and digest version. Receipts from earlier versions are stale.
pub const HOST_FINGERPRINT_SCHEMA: &str = "quip-capacity-host-v2";
const MAX_FACTS: usize = 64;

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
            _ if Self::is_gpu_uuid(name) => Self::short_gpu_uuid(value),
            _ => value.to_owned(),
        }
    }

    /// A GPU UUID cut to its first 8 hexadecimal digits, such as
    /// `GPU-0b3c56a1…`. Every text for people names a GPU this way, so the
    /// same card is recognisable wherever it appears.
    pub fn short_gpu_uuid(uuid: &str) -> String {
        const SHOWN: usize = "GPU-".len() + 8;
        if uuid.chars().count() > SHOWN {
            format!("{}…", uuid.chars().take(SHOWN).collect::<String>())
        } else {
            uuid.to_owned()
        }
    }

    /// How a message first names a GPU: `GPU 0 (GPU-e97ced9a…)`, by the
    /// index `nvidia-smi` shows and the start of its UUID, or only
    /// `GPU-e97ced9a…` when the index is unknown, such as when the detail
    /// query failed or the GPU is not listed now.
    pub fn gpu_label(index: Option<u32>, uuid: &str) -> String {
        let uuid = Self::short_gpu_uuid(uuid);
        match index {
            Some(index) => format!("GPU {index} ({uuid})"),
            None => uuid,
        }
    }

    /// How a message names a GPU after its full [`HostFact::gpu_label`]:
    /// `GPU 0`, or the UUID form when the index is unknown.
    pub fn gpu_short_label(index: Option<u32>, uuid: &str) -> String {
        match index {
            Some(index) => format!("GPU {index}"),
            None => Self::short_gpu_uuid(uuid),
        }
    }

    fn is_gpu_uuid(name: &str) -> bool {
        name.strip_prefix("gpu.")
            .and_then(|rest| rest.split_once('.'))
            .is_some_and(|(index, field)| field == "uuid" && index.parse::<usize>().is_ok())
    }
}

/// This host's facts, read now with [`HostFacts::detect`].
pub fn host_facts() -> Vec<HostFact> {
    HostFacts::detect().fingerprint_facts()
}

/// A stable digest of this host's facts, read now: the platform, memory,
/// processor, OS major version and GPU wired limit on a Mac, and the memory,
/// processor, GPU models and UUIDs and NVIDIA driver on Linux. It omits host
/// names and user identities.
pub fn host_fingerprint() -> String {
    fingerprint(&host_facts())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn facts_are_named_and_shown_for_people() {
        assert_eq!(HostFact::label("gpu.1.uuid"), "GPU 2 UUID");
        assert_eq!(HostFact::label("gpu.0.model"), "GPU");
        assert_eq!(HostFact::label("driver"), "driver");
        assert_eq!(
            HostFact::label("iogpu.wired_limit_mb"),
            "GPU wired memory limit"
        );
        assert_eq!(
            HostFact::display_value("hw.memsize", "206158430208"),
            "192 GiB"
        );
        assert_eq!(
            HostFact::display_value("iogpu.wired_limit_mb", "0"),
            "OS default"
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
    }

    #[test]
    fn gpus_are_labelled_by_index_and_the_start_of_their_uuid() {
        const UUID: &str = "GPU-e97ced9a-8d2e-4f7a-9c11-2e5d6f708192";
        assert_eq!(HostFact::gpu_label(Some(1), UUID), "GPU 1 (GPU-e97ced9a…)");
        assert_eq!(HostFact::gpu_label(None, UUID), "GPU-e97ced9a…");
        assert_eq!(HostFact::gpu_short_label(Some(0), UUID), "GPU 0");
        assert_eq!(HostFact::gpu_short_label(None, UUID), "GPU-e97ced9a…");
        // Labels redact the UUID exactly as the fingerprint's facts do.
        assert_eq!(
            HostFact::short_gpu_uuid(UUID),
            HostFact::display_value("gpu.3.uuid", UUID)
        );
        assert_eq!(HostFact::short_gpu_uuid("GPU-e97c"), "GPU-e97c");
    }

    #[test]
    fn this_host_has_a_stable_fingerprint_of_its_facts() {
        let facts = host_facts();
        assert_eq!(host_fingerprint(), fingerprint(&facts));
        assert!(host_fingerprint().starts_with("sha256:"));
        assert_eq!(host_fingerprint().len(), "sha256:".len() + 64);
        assert!(valid_facts(&facts));
        // Each detection digests the same facts while the hardware is
        // unchanged. `two_processes_detect_the_same_host_facts` checks
        // another process.
        assert_eq!(HostFacts::detect().fingerprint_facts(), facts);
        let memory = if cfg!(target_os = "linux") {
            "memory_gib"
        } else {
            "hw.memsize"
        };
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            assert!(facts.iter().any(|fact| fact.name == memory), "{facts:?}");
        }
    }
}
