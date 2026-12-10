//! Context capacity receipts and the effective context ceiling.
//!
//! The effective ceiling is the smallest of the model limit, the backend's
//! launch limit, and a measured capacity receipt for this host and profile.
//! Without a matching receipt the configured backend limit applies. A probe
//! writes receipts with [`write_receipt`]; the daemon reads them at startup.

use crate::settings::{
    ExecutionSettings, ExternalQwenSettings, ManagedLlamaSettings, ManagedOmlxSettings, Settings,
    filesystem::Directory,
};
use quip_types::TimestampMs;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fmt::Write as _,
    io,
    path::{Path, PathBuf},
    sync::OnceLock,
};

pub const CAPACITY_RECEIPT_SCHEMA_VERSION: u32 = 1;
/// Receipts below Quip's smallest usable context are ignored: no chat could
/// hold its system prompt, tool schemas and output reserve in them.
pub const MINIMUM_RECEIPT_TOKENS: u64 = quip_agent::compaction::MINIMUM_CONTEXT_CEILING;
pub const MAX_CAPACITY_RECEIPT_BYTES: usize = 16 * 1024;
const RECEIPT_DIRECTORY: &str = "capacity";
const MAX_FIELD_BYTES: usize = 1024;

/// The host and inference profile a measurement applies to. A receipt is used
/// only when every field matches the running configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapacityProfile {
    /// Digest from [`host_fingerprint`].
    pub host: String,
    /// `omlx`, `llama.cpp` or `external`.
    pub backend: String,
    /// Backend release and environment identity.
    pub backend_revision: String,
    pub model: String,
    /// Quantized weights identity: repository, revision and quantization.
    /// Empty when a user-managed endpoint does not report it.
    pub weights: String,
    pub instances: u32,
    pub ple_ssd_offload: bool,
}

/// A measured stable context size. Writers must record the largest context
/// that passed their stability probe, not the largest one attempted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapacityReceipt {
    pub schema_version: u32,
    pub profile: CapacityProfile,
    pub context_tokens: u64,
    pub measured_at_ms: TimestampMs,
    /// The probe that produced the measurement.
    pub method: String,
}

impl CapacityReceipt {
    pub fn new(
        profile: CapacityProfile,
        context_tokens: u64,
        measured_at_ms: TimestampMs,
        method: impl Into<String>,
    ) -> Self {
        Self {
            schema_version: CAPACITY_RECEIPT_SCHEMA_VERSION,
            profile,
            context_tokens,
            measured_at_ms,
            method: method.into(),
        }
    }

    fn validate(&self) -> Result<(), &'static str> {
        let profile = &self.profile;
        if self.schema_version != CAPACITY_RECEIPT_SCHEMA_VERSION {
            return Err("unsupported capacity receipt schema");
        }
        if !(2..=i64::MAX as u64).contains(&self.context_tokens) {
            return Err("capacity receipt context is out of range");
        }
        if profile.backend.is_empty()
            || profile.model.is_empty()
            || profile.host.is_empty()
            || [
                &profile.host,
                &profile.backend,
                &profile.backend_revision,
                &profile.model,
                &profile.weights,
                &self.method,
            ]
            .iter()
            .any(|field| field.len() > MAX_FIELD_BYTES || field.chars().any(char::is_control))
        {
            return Err("capacity receipt identity is malformed");
        }
        Ok(())
    }
}

/// The configured limits of one inference profile, without the measurement.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapacityTarget {
    pub profile: CapacityProfile,
    /// The backend or engine launch limit requested by configuration.
    pub configured: u64,
    /// The model's own context limit, when known.
    pub model_limit: Option<u64>,
}

impl CapacityTarget {
    pub fn for_settings(settings: &Settings) -> Option<Self> {
        match &settings.execution {
            ExecutionSettings::JournalOnly => None,
            ExecutionSettings::ExternalQwen(external) => Some(Self::external(external)),
            ExecutionSettings::ManagedOmlx(managed) => Self::omlx(managed),
            ExecutionSettings::ManagedLlamaCpp(managed) => Self::llama(managed),
        }
    }

    pub(crate) fn external(external: &ExternalQwenSettings) -> Self {
        Self {
            profile: CapacityProfile {
                host: host_fingerprint().into(),
                backend: "external".into(),
                // The endpoint can carry private query parameters.
                backend_revision: format!("endpoint {}", &digest(&[&external.endpoint])[..23]),
                model: external.model.clone(),
                weights: String::new(),
                instances: external.inference_slots.try_into().unwrap_or(u32::MAX),
                ple_ssd_offload: false,
            },
            configured: external.context_tokens,
            model_limit: None,
        }
    }

    pub(crate) fn omlx(managed: &ManagedOmlxSettings) -> Option<Self> {
        let entry = quip_models::catalog::catalog_entry(&managed.model)?;
        let artifact = entry.mac_artifact;
        let environment = crate::engine::omlx::provision::environment_identity();
        Some(Self {
            profile: CapacityProfile {
                host: host_fingerprint().into(),
                backend: "omlx".into(),
                backend_revision: format!(
                    "{} {}",
                    crate::engine::omlx::OMLX_VERSION,
                    &environment[..environment.len().min(16)]
                ),
                model: entry.id.into(),
                weights: format!("{}@{}", artifact.repository, artifact.revision),
                instances: managed.instance_count().get(),
                ple_ssd_offload: managed.qwen4_ple_ssd_offload,
            },
            configured: managed
                .context_tokens
                .map_or(u64::from(entry.mac_profile.context_tokens), u64::from),
            model_limit: Some(u64::from(entry.mac_profile.context_tokens)),
        })
    }

    pub(crate) fn llama(managed: &ManagedLlamaSettings) -> Option<Self> {
        let entry = quip_models::catalog::catalog_entry(&managed.model)?;
        let candidate = entry.linux_candidate;
        Some(Self {
            profile: CapacityProfile {
                host: host_fingerprint().into(),
                backend: candidate.backend.into(),
                backend_revision: candidate.backend_source_revision.into(),
                model: entry.id.into(),
                weights: format!(
                    "{}@{}:{}",
                    candidate.model_artifact.repository,
                    candidate.model_artifact.revision,
                    quip_models::catalog::LINUX_WEIGHTS_QUANTIZATION
                ),
                instances: 1,
                ple_ssd_offload: false,
            },
            configured: u64::from(managed.configured_context_tokens()),
            model_limit: Some(u64::from(entry.mac_profile.context_tokens)),
        })
    }

    pub fn resolve(&self, state_dir: &Path) -> ContextCapacity {
        ContextCapacity::resolve(
            self.configured,
            self.model_limit,
            read_receipt(state_dir, &self.profile),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReceiptLookup {
    Missing,
    Matched(CapacityReceipt),
    /// A receipt for another host, backend, model or profile.
    Stale(CapacityReceipt),
    /// A matching receipt below [`MINIMUM_RECEIPT_TOKENS`].
    BelowMinimum(CapacityReceipt),
    Invalid(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MeasuredCapacity {
    pub tokens: u64,
    pub at_ms: TimestampMs,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IgnoredReceipt {
    Stale,
    /// The measured tokens fell below [`MINIMUM_RECEIPT_TOKENS`].
    BelowMinimum(u64),
    Invalid,
}

/// The effective ceiling and the limits that produced it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextCapacity {
    /// The backend launch limit requested by configuration.
    pub configured: u64,
    pub model_limit: Option<u64>,
    pub measured: Option<MeasuredCapacity>,
    pub ignored: Option<IgnoredReceipt>,
    pub limit: u64,
}

impl ContextCapacity {
    pub fn configured(tokens: u64) -> Self {
        Self::resolve(tokens, None, ReceiptLookup::Missing)
    }

    pub fn resolve(configured: u64, model_limit: Option<u64>, lookup: ReceiptLookup) -> Self {
        let (measured, ignored) = match lookup {
            ReceiptLookup::Missing => (None, None),
            ReceiptLookup::Matched(receipt) => (
                Some(MeasuredCapacity {
                    tokens: receipt.context_tokens,
                    at_ms: receipt.measured_at_ms,
                }),
                None,
            ),
            ReceiptLookup::Stale(_) => (None, Some(IgnoredReceipt::Stale)),
            ReceiptLookup::BelowMinimum(receipt) => (
                None,
                Some(IgnoredReceipt::BelowMinimum(receipt.context_tokens)),
            ),
            ReceiptLookup::Invalid(_) => (None, Some(IgnoredReceipt::Invalid)),
        };
        let limit = [
            Some(configured),
            model_limit,
            measured.map(|measured| measured.tokens),
        ]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(configured);
        Self {
            configured,
            model_limit,
            measured,
            ignored,
            limit,
        }
    }

    /// Disregard the measurement when the request policy cannot use it.
    pub(crate) fn without_measurement(self) -> Self {
        Self {
            measured: None,
            ignored: Some(IgnoredReceipt::Invalid),
            ..Self::resolve(self.configured, self.model_limit, ReceiptLookup::Missing)
        }
    }

    /// Why the effective ceiling has its value, including the configured
    /// request when the two differ.
    pub fn reason(&self) -> String {
        if self.limit < self.configured {
            format!("{}; configured {}", self.cause(), grouped(self.configured))
        } else {
            self.cause()
        }
    }

    /// Why the effective ceiling has its value.
    pub fn cause(&self) -> String {
        let model_clamp = self.model_limit == Some(self.limit) && self.limit < self.configured;
        if let Some(measured) = self.measured {
            let date = utc_date(measured.at_ms);
            if measured.tokens == self.limit {
                return format!("measured on {date}");
            }
            let clamp = if model_clamp {
                "clamped by the model limit"
            } else {
                "clamped by the backend launch limit"
            };
            return format!("{clamp}; measured {} on {date}", grouped(measured.tokens));
        }
        let base = if model_clamp {
            "clamped by the model limit"
        } else {
            "configured backend limit"
        };
        let note = match self.ignored {
            None => "not measured on this host".into(),
            Some(IgnoredReceipt::Stale) => {
                "the saved measurement is for another host or profile".into()
            }
            Some(IgnoredReceipt::BelowMinimum(tokens)) => format!(
                "the saved measurement of {} tokens is below the {}-token minimum",
                grouped(tokens),
                grouped(MINIMUM_RECEIPT_TOKENS)
            ),
            Some(IgnoredReceipt::Invalid) => "the saved measurement is unusable".into(),
        };
        format!("{base}; {note}")
    }

    /// What raising the effective ceiling would take, by the limit that set it.
    pub fn raise_hint(&self) -> &'static str {
        let measured = self
            .measured
            .is_some_and(|measured| measured.tokens == self.limit);
        if self.model_limit == Some(self.limit) {
            "This is the largest context the model supports."
        } else if measured && self.limit < self.configured {
            "Raising it requires a new capacity measurement and a daemon restart."
        } else if measured {
            "Raising it requires a larger context_tokens in the backend settings, a new capacity \
             measurement and a daemon restart."
        } else {
            "Raising it requires a larger context_tokens in the backend settings and a daemon \
             restart."
        }
    }
}

/// `<state>/capacity/<backend>-<model>.json`, with unsafe name characters replaced.
pub fn receipt_path(state_dir: &Path, profile: &CapacityProfile) -> PathBuf {
    state_dir
        .join(RECEIPT_DIRECTORY)
        .join(receipt_name(profile))
}

fn receipt_name(profile: &CapacityProfile) -> String {
    let safe = |text: &str| {
        text.chars()
            .take(96)
            .enumerate()
            .map(|(index, ch)| {
                if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-') || (ch == '.' && index > 0)
                {
                    ch
                } else {
                    '_'
                }
            })
            .collect::<String>()
    };
    format!("{}-{}.json", safe(&profile.backend), safe(&profile.model))
}

/// Read the receipt for this profile. Missing, unreadable and mismatched
/// receipts never fail startup; the configured limit applies instead.
pub fn read_receipt(state_dir: &Path, profile: &CapacityProfile) -> ReceiptLookup {
    let directory = match Directory::open(&state_dir.join(RECEIPT_DIRECTORY)) {
        Ok(Some(directory)) => directory,
        Ok(None) => return ReceiptLookup::Missing,
        Err(error) => return ReceiptLookup::Invalid(error.to_string()),
    };
    let bytes = match directory.read(&receipt_name(profile), MAX_CAPACITY_RECEIPT_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return ReceiptLookup::Missing,
        Err(error) => return ReceiptLookup::Invalid(error.to_string()),
    };
    let receipt: CapacityReceipt = match serde_json::from_slice(&bytes) {
        Ok(receipt) => receipt,
        Err(error) => return ReceiptLookup::Invalid(error.to_string()),
    };
    if let Err(error) = receipt.validate() {
        return ReceiptLookup::Invalid(error.into());
    }
    if receipt.profile != *profile {
        ReceiptLookup::Stale(receipt)
    } else if receipt.context_tokens < MINIMUM_RECEIPT_TOKENS {
        ReceiptLookup::BelowMinimum(receipt)
    } else {
        ReceiptLookup::Matched(receipt)
    }
}

/// Atomically replace the receipt for its profile in the private state
/// directory. The daemon applies it at its next start.
pub fn write_receipt(state_dir: &Path, receipt: &CapacityReceipt) -> io::Result<PathBuf> {
    receipt
        .validate()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    if receipt.context_tokens < MINIMUM_RECEIPT_TOKENS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "capacity receipt is below the minimum usable context",
        ));
    }
    let bytes = serde_json::to_vec_pretty(receipt)?;
    if bytes.len() > MAX_CAPACITY_RECEIPT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "capacity receipt exceeds its size limit",
        ));
    }
    let directory = Directory::create(&state_dir.join(RECEIPT_DIRECTORY)).map_err(settings_io)?;
    let name = receipt_name(&receipt.profile);
    directory
        .write(&name, &bytes, || Ok(()))
        .map_err(settings_io)?;
    Ok(receipt_path(state_dir, &receipt.profile))
}

fn settings_io(error: crate::settings::SettingsError) -> io::Error {
    match error {
        crate::settings::SettingsError::Io(error) => error,
        error => io::Error::other(error.to_string()),
    }
}

/// A stable digest of the hardware facts that bound context capacity: the
/// platform, total memory, processor and GPU models. It omits host names and
/// user identities.
pub fn host_fingerprint() -> &'static str {
    static FINGERPRINT: OnceLock<String> = OnceLock::new();
    FINGERPRINT.get_or_init(|| fingerprint(&host_facts()))
}

fn fingerprint(facts: &[String]) -> String {
    let mut parts = vec!["quip-capacity-host-v1"];
    parts.extend(facts.iter().map(String::as_str));
    digest(&parts)
}

fn digest(parts: &[&str]) -> String {
    let mut digest = Sha256::new();
    for part in parts {
        digest.update(part.as_bytes());
        digest.update(b"\0");
    }
    let mut text = String::from("sha256:");
    for byte in digest.finalize() {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

fn host_facts() -> Vec<String> {
    let mut facts = vec![
        format!("os={}", std::env::consts::OS),
        format!("arch={}", std::env::consts::ARCH),
    ];
    platform_facts(&mut facts);
    facts
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn platform_facts(facts: &mut Vec<String>) {
    use sysctl::Sysctl;
    for name in ["hw.model", "machdep.cpu.brand_string", "hw.memsize"] {
        if let Ok(value) = sysctl::Ctl::new(name).and_then(|ctl| ctl.value_string()) {
            facts.push(format!("{name}={}", value.trim()));
        }
    }
}

#[cfg(target_os = "linux")]
fn platform_facts(facts: &mut Vec<String>) {
    if let Ok(info) = std::fs::read_to_string("/proc/meminfo")
        && let Some(kib) = info.lines().find_map(|line| {
            line.strip_prefix("MemTotal:")?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
        })
    {
        // Kernel reservations shift MemTotal slightly between boots.
        facts.push(format!("memory_gib={}", kib.div_ceil(1024 * 1024)));
    }
    if let Ok(info) = std::fs::read_to_string("/proc/cpuinfo")
        && let Some(model) = info.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key.trim() == "model name").then(|| value.trim().to_owned())
        })
    {
        facts.push(format!("cpu={model}"));
    }
    let mut gpus: Vec<String> = std::fs::read_dir("/proc/driver/nvidia/gpus")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| std::fs::read_to_string(entry.path().join("information")).ok())
        .filter_map(|info| {
            info.lines().find_map(|line| {
                line.strip_prefix("Model:")
                    .map(|model| model.trim().to_owned())
            })
        })
        .collect();
    gpus.sort();
    facts.extend(gpus.into_iter().map(|gpu| format!("gpu={gpu}")));
}

#[cfg(not(any(all(target_os = "macos", target_arch = "aarch64"), target_os = "linux")))]
fn platform_facts(_: &mut Vec<String>) {}

/// Group digits by thousands for reports, e.g. `1,048,576`.
pub fn grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut text = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

/// The UTC calendar date of a Unix timestamp in milliseconds.
pub fn utc_date(ms: TimestampMs) -> String {
    // Howard Hinnant's days-to-civil conversion.
    let days = (ms / 86_400_000) as i64 + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    fn profile() -> CapacityProfile {
        CapacityProfile {
            host: host_fingerprint().into(),
            backend: "omlx".into(),
            backend_revision: "0.8.5 0123456789abcdef".into(),
            model: "qwen4-abliterated".into(),
            weights: "fixture/qwen4@0123".into(),
            instances: 1,
            ple_ssd_offload: false,
        }
    }

    fn state() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let state = root.path().join("state");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&state)
            .unwrap();
        (root, state)
    }

    // 2026-12-09T00:00:00Z
    const MEASURED_AT: TimestampMs = 1_796_774_400_000;

    #[test]
    fn written_receipts_are_private_and_read_back_for_the_same_profile() {
        let (_root, state) = state();
        assert_eq!(read_receipt(&state, &profile()), ReceiptLookup::Missing);
        let receipt = CapacityReceipt::new(profile(), 262_144, MEASURED_AT, "fixture probe");
        let path = write_receipt(&state, &receipt).unwrap();
        assert_eq!(
            path,
            state.join("capacity").join("omlx-qwen4-abliterated.json")
        );
        use std::os::unix::fs::MetadataExt;
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert_eq!(
            std::fs::metadata(path.parent().unwrap()).unwrap().mode() & 0o777,
            0o700
        );
        assert_eq!(
            read_receipt(&state, &profile()),
            ReceiptLookup::Matched(receipt.clone())
        );
        let replacement = CapacityReceipt::new(profile(), 131_072, MEASURED_AT + 1, "rerun");
        write_receipt(&state, &replacement).unwrap();
        assert_eq!(
            read_receipt(&state, &profile()),
            ReceiptLookup::Matched(replacement)
        );
    }

    #[test]
    fn receipts_for_another_host_or_profile_are_ignored() {
        let (_root, state) = state();
        for changed in [
            CapacityProfile {
                host: fingerprint(&["os=other".into()]),
                ..profile()
            },
            CapacityProfile {
                backend_revision: "0.9.0 fedcba9876543210".into(),
                ..profile()
            },
            CapacityProfile {
                weights: "fixture/qwen4@4567".into(),
                ..profile()
            },
            CapacityProfile {
                instances: 2,
                ..profile()
            },
            CapacityProfile {
                ple_ssd_offload: true,
                ..profile()
            },
        ] {
            write_receipt(
                &state,
                &CapacityReceipt::new(changed, 65_536, MEASURED_AT, "probe"),
            )
            .unwrap();
            let lookup = read_receipt(&state, &profile());
            assert!(matches!(lookup, ReceiptLookup::Stale(_)), "{lookup:?}");
            let capacity = ContextCapacity::resolve(1_048_576, Some(1_048_576), lookup);
            assert_eq!(capacity.limit, 1_048_576);
            assert_eq!(
                capacity.reason(),
                "configured backend limit; the saved measurement is for another host or profile"
            );
        }
    }

    #[test]
    fn malformed_receipts_are_reported_without_failing() {
        let (_root, state) = state();
        let directory = Directory::create(&state.join("capacity")).unwrap();
        for bytes in [
            b"not json".as_slice(),
            br#"{"schema_version":99}"#.as_slice(),
        ] {
            directory
                .write("omlx-qwen4-abliterated.json", bytes, || Ok(()))
                .unwrap();
            assert!(matches!(
                read_receipt(&state, &profile()),
                ReceiptLookup::Invalid(_)
            ));
        }
        let mut receipt = CapacityReceipt::new(profile(), 1, MEASURED_AT, "probe");
        assert!(write_receipt(&state, &receipt).is_err());
        receipt.context_tokens = 65_536;
        receipt.method = "line\nbreak".into();
        assert!(write_receipt(&state, &receipt).is_err());
    }

    #[test]
    fn the_effective_limit_is_the_smallest_known_limit_and_says_why() {
        let configured = ContextCapacity::configured(1_048_576);
        assert_eq!(configured.limit, 1_048_576);
        assert_eq!(
            configured.reason(),
            "configured backend limit; not measured on this host"
        );
        let receipt = |tokens| {
            ReceiptLookup::Matched(CapacityReceipt::new(
                profile(),
                tokens,
                MEASURED_AT,
                "probe",
            ))
        };
        let measured = ContextCapacity::resolve(1_048_576, Some(1_048_576), receipt(262_144));
        assert_eq!(measured.limit, 262_144);
        assert_eq!(
            measured.reason(),
            "measured on 2026-12-09; configured 1,048,576"
        );
        let backend = ContextCapacity::resolve(65_536, Some(1_048_576), receipt(262_144));
        assert_eq!(backend.limit, 65_536);
        assert_eq!(
            backend.reason(),
            "clamped by the backend launch limit; measured 262,144 on 2026-12-09"
        );
        let model = ContextCapacity::resolve(2_097_152, Some(1_048_576), ReceiptLookup::Missing);
        assert_eq!(model.limit, 1_048_576);
        assert_eq!(
            model.reason(),
            "clamped by the model limit; not measured on this host; configured 2,097,152"
        );
        let invalid =
            ContextCapacity::resolve(1_048_576, None, ReceiptLookup::Invalid("unreadable".into()));
        assert_eq!(invalid.limit, 1_048_576);
        assert!(invalid.reason().contains("unusable"));

        // The advice names what can raise the limit that applies.
        let settings = "Raising it requires a larger context_tokens in the backend settings and \
                        a daemon restart.";
        assert_eq!(configured.raise_hint(), settings);
        assert_eq!(backend.raise_hint(), settings);
        assert_eq!(
            measured.raise_hint(),
            "Raising it requires a new capacity measurement and a daemon restart."
        );
        assert_eq!(
            ContextCapacity::resolve(262_144, None, receipt(262_144)).raise_hint(),
            "Raising it requires a larger context_tokens in the backend settings, a new capacity \
             measurement and a daemon restart."
        );
        let model_hint = "This is the largest context the model supports.";
        assert_eq!(model.raise_hint(), model_hint);
        // A managed backend's configured limit is its model profile's limit.
        let managed = ContextCapacity::resolve(1_048_576, Some(1_048_576), ReceiptLookup::Missing);
        assert_eq!(managed.raise_hint(), model_hint);
    }

    #[test]
    fn receipts_below_the_minimum_context_fall_back_to_the_configured_limit() {
        let (_root, state) = state();
        let small = CapacityReceipt::new(profile(), 4_096, MEASURED_AT, "interrupted probe");
        assert_eq!(
            write_receipt(&state, &small).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        // A receipt from another writer is still ignored when read.
        Directory::create(&state.join("capacity"))
            .unwrap()
            .write(
                "omlx-qwen4-abliterated.json",
                &serde_json::to_vec(&small).unwrap(),
                || Ok(()),
            )
            .unwrap();
        let lookup = read_receipt(&state, &profile());
        assert_eq!(lookup, ReceiptLookup::BelowMinimum(small));
        let capacity = ContextCapacity::resolve(1_048_576, None, lookup);
        assert_eq!(capacity.limit, 1_048_576);
        assert_eq!(capacity.ignored, Some(IgnoredReceipt::BelowMinimum(4_096)));
        assert_eq!(
            capacity.reason(),
            "configured backend limit; the saved measurement of 4,096 tokens is below the \
             16,384-token minimum"
        );
        let minimum = CapacityReceipt::new(profile(), 16_384, MEASURED_AT, "probe");
        write_receipt(&state, &minimum).unwrap();
        assert_eq!(
            read_receipt(&state, &profile()),
            ReceiptLookup::Matched(minimum)
        );
    }

    #[test]
    fn host_fingerprints_are_stable_digests_of_hardware_facts() {
        assert_eq!(host_fingerprint(), fingerprint(&host_facts()));
        let memory = if cfg!(target_os = "linux") {
            "memory_gib="
        } else {
            "hw.memsize="
        };
        if cfg!(any(
            target_os = "linux",
            all(target_os = "macos", target_arch = "aarch64")
        )) {
            assert!(
                host_facts().iter().any(|fact| fact.starts_with(memory)),
                "{:?}",
                host_facts()
            );
        }
        assert!(host_fingerprint().starts_with("sha256:"));
        assert_eq!(host_fingerprint().len(), "sha256:".len() + 64);
        assert_ne!(
            fingerprint(&["memory_gib=24".into()]),
            fingerprint(&["memory_gib=128".into()])
        );
    }

    #[test]
    fn an_omlx_context_pin_is_the_configured_ceiling() {
        let mut managed = ManagedOmlxSettings::new("/python".into());
        let automatic = CapacityTarget::omlx(&managed).unwrap();
        assert_eq!(automatic.configured, 1_048_576);
        managed.context_tokens = Some(65_536);
        let pinned = CapacityTarget::omlx(&managed).unwrap();
        assert_eq!(pinned.configured, 65_536);
        assert_eq!(pinned.profile, automatic.profile);
        assert_eq!(pinned.resolve(Path::new("/nonexistent")).limit, 65_536);
    }

    #[test]
    fn receipt_names_cannot_escape_the_receipt_directory() {
        let profile = CapacityProfile {
            backend: "../external".into(),
            model: "org/model:tag".into(),
            ..profile()
        };
        assert_eq!(receipt_name(&profile), "_._external-org_model_tag.json");
        assert_eq!(utc_date(0), "1970-01-01");
        assert_eq!(utc_date(951_782_400_000), "2000-02-29");
        assert_eq!(grouped(1_048_576), "1,048,576");
        assert_eq!(grouped(999), "999");
    }
}
