//! What the saved settings, capacity receipts and probe records say about
//! the context ceiling, for `quip doctor`, `quip status` and `quip update`.
//!
//! Everything here reads files only, so it works without a daemon. The
//! daemon resolves the same receipt each time it launches an engine
//! generation, so a matching receipt here is the one the next launch uses.
//! That includes the earlier measurements a change of GPUs restores,
//! carries over or floors from, which the next launch writes or uses.

use quip_runtime::{
    ExecutionSettings, Settings,
    capacity::{
        AppliedCapacity, AppliedModel, CapacityProbeReport, CapacityTarget, ContextCapacity,
        HostFact, InstancePolicy, ProbeRun, ReceiptLookup, StaleField, SubsetFloor, grouped,
        health::{HealthRecord, read_health},
        host_facts, read_applied, read_probe_run, read_report, staleness_with_facts, utc_date,
        validations,
    },
};
use quip_types::{CapacityPhase, CapacityRun, CapacityStatus, MemoryMode};
use serde_json::{Value, json};
use std::path::Path;

/// The capacity the saved settings resolve to now and the records that
/// explain it.
pub(crate) struct CapacityView {
    pub(crate) target: CapacityTarget,
    pub(crate) lookup: ReceiptLookup,
    pub(crate) capacity: ContextCapacity,
    pub(crate) rows: Option<Result<u8, &'static str>>,
    /// What changed since a stale receipt was measured, with GPU UUIDs cut
    /// to their last four characters.
    pub(crate) changes: Vec<Change>,
    pub(crate) pins: Pins,
    /// The instance count the last report for this profile recommended.
    pub(crate) recommended_instances: Option<u32>,
    /// The report of the measurement that applies, if any.
    pub(crate) report: Option<CapacityProbeReport>,
    pub(crate) run: Option<ProbeRun>,
    applied: Option<AppliedProfile>,
    /// The engine's capacity health for the receipt that applies, or for
    /// no receipt.
    pub(crate) health: Option<HealthRecord>,
    /// The `[capacity] auto_probe` setting.
    pub(crate) auto_probe: quip_types::AutoProbe,
    /// Probe records that exist but cannot be read.
    pub(crate) unreadable: Vec<String>,
}

/// The saved model's part of the last engine launch. A live default
/// change can select one of the other models in the same generation.
struct AppliedProfile {
    launched_at: quip_types::TimestampMs,
    split: bool,
    primary: bool,
    model: AppliedModel,
}

impl AppliedProfile {
    fn for_target(launch: AppliedCapacity, target: &CapacityTarget) -> Option<Self> {
        if launch.backend != target.profile.backend {
            return None;
        }
        let primary = launch.model == target.profile.model;
        let model = if primary {
            AppliedModel {
                model: launch.model,
                receipt_digest: launch.receipt_digest,
                worker: launch.worker,
                context_tokens: launch.context_tokens,
                instances: launch.instances,
                automatic: launch.automatic,
                reason: launch.reason,
            }
        } else {
            launch
                .models
                .into_iter()
                .find(|row| row.model == target.profile.model)?
        };
        Some(Self {
            launched_at: launch.applied_at_ms,
            split: launch.gpus.len() > 1,
            primary,
            model,
        })
    }
}

/// One fact or profile field that differs from a stale receipt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Change {
    /// The field for people, such as `driver` or `weights tier`.
    pub(crate) label: String,
    pub(crate) before: String,
    pub(crate) after: String,
}

impl std::fmt::Display for Change {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} {} → {}", self.label, self.before, self.after)
    }
}

/// Explicit values in `settings.toml` that fix what a probe would choose.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Pins {
    pub(crate) context_tokens: Option<u64>,
    pub(crate) instances: Option<u32>,
    pub(crate) output_tokens: Option<u32>,
}

impl Pins {
    fn of(settings: &Settings) -> Self {
        match &settings.execution {
            ExecutionSettings::ManagedOmlx(managed) => Self {
                context_tokens: managed.context_tokens.map(u64::from),
                instances: managed.instances.map(|count| count.get()),
                output_tokens: None,
            },
            ExecutionSettings::ManagedLlamaCpp(managed) => Self {
                context_tokens: managed.context_tokens.map(u64::from),
                instances: None,
                output_tokens: managed.output_tokens,
            },
            ExecutionSettings::ExternalQwen(external) => Self {
                context_tokens: Some(external.context_tokens),
                instances: None,
                output_tokens: None,
            },
            ExecutionSettings::JournalOnly => Self::default(),
        }
    }

    fn json(self) -> Value {
        json!({
            "context_tokens": self.context_tokens,
            "instances": self.instances,
            "output_tokens": self.output_tokens,
        })
    }
}

impl CapacityView {
    /// The view of `settings` on this host as it is now, or `None` for a
    /// journal-only installation.
    pub(crate) fn read(settings: &Settings, state: &Path, config: &Path) -> Option<Self> {
        let paths = quip_runtime::RuntimePaths {
            remote: false,
            launch: Default::default(),
            state: state.to_owned(),
            config: config.to_owned(),
        };
        let mut target = CapacityTarget::for_installation(settings, &paths)?;
        let current = host_facts();
        let earlier = validations::resolve(state, &target, &current, target.lookup(state));
        let mut lookup = earlier.lookup.clone();
        let rows = target
            .mac_rows(settings, state, config, &lookup)
            .map(|result| {
                result.map(|(count, receipt)| {
                    target.profile = receipt.profile.clone();
                    target.configured = receipt.context_tokens;
                    target.fallback = receipt.context_tokens;
                    target.automatic = false;
                    target.instances = InstancePolicy::Pinned(1);
                    lookup = ReceiptLookup::Matched(receipt);
                    count
                })
            });
        let mut unreadable = Vec::new();
        let mut note = |what: &str, error: std::io::Error| {
            unreadable.push(format!("{what}: {error}"));
        };
        let report = read_report(state, &target.profile.backend, &target.profile.model)
            .unwrap_or_else(|error| {
                note("capacity report", error);
                None
            });
        let run = read_probe_run(state).unwrap_or_else(|error| {
            note("probe-run.json", error);
            None
        });
        let applied = read_applied(state).unwrap_or_else(|error| {
            note("applied.json", error);
            None
        });
        let health = read_health(state, &target.profile.backend, &target.profile.model)
            .unwrap_or_else(|error| {
                note("capacity health record", error);
                None
            });
        let changes = match &lookup {
            ReceiptLookup::Stale { receipt, .. } => {
                stale_changes(receipt, report.as_ref(), &target, &current)
            }
            _ => Vec::new(),
        };
        let mut view = Self::from_parts(
            target,
            lookup,
            Parts {
                changes,
                pins: Pins::of(settings),
                report,
                run,
                applied,
                health,
                auto_probe: settings.capacity.auto_probe,
                unreadable,
                floor: earlier.floor,
            },
        );
        view.rows = rows;
        Some(view)
    }

    pub(crate) fn from_parts(target: CapacityTarget, lookup: ReceiptLookup, parts: Parts) -> Self {
        let capacity = target.resolve_with_floor(lookup.clone(), parts.floor);
        let profile = &target.profile;
        let run = parts
            .run
            .filter(|run| run.backend == profile.backend && run.model == profile.model);
        let applied = parts
            .applied
            .and_then(|launch| AppliedProfile::for_target(launch, &target));
        // Only a report of this profile's measurement recommends a count.
        let report = parts.report.filter(|report| match &lookup {
            ReceiptLookup::Matched(receipt) => report.profile == receipt.profile,
            _ => false,
        });
        let recommended_instances = report
            .as_ref()
            .map(CapacityProbeReport::recommended_instances);
        // The daemon starts the record again for each new receipt, so a
        // record of another receipt says nothing about this one.
        let receipt_digest = match &lookup {
            ReceiptLookup::Matched(receipt) => Some(receipt.digest()),
            _ => None,
        };
        let health = parts.health.filter(|health| {
            health.backend == profile.backend
                && health.model == profile.model
                && health.receipt_digest == receipt_digest
        });
        Self {
            target,
            lookup,
            capacity,
            rows: None,
            changes: parts.changes,
            pins: parts.pins,
            recommended_instances,
            report,
            run,
            applied,
            health,
            auto_probe: parts.auto_probe,
            unreadable: parts.unreadable,
        }
    }

    /// The probe target can differ from the saved chat default. Older
    /// daemons omit the target and report only the primary model's cap.
    pub(crate) fn live_cap(&self, status: &CapacityStatus) -> Option<u64> {
        let profile = &self.target.profile;
        let backend = match status.backend {
            quip_types::EngineBackend::Omlx => "omlx",
            quip_types::EngineBackend::LlamaCpp => "llama.cpp",
            quip_types::EngineBackend::External => "external",
            quip_types::EngineBackend::None => return None,
        };
        if backend != profile.backend {
            return None;
        }
        let primary = match &status.probe_model {
            Some(model) => model == &profile.model,
            None => self.applied.as_ref().is_none_or(|applied| applied.primary),
        };
        if primary {
            status.health.as_ref()?.cap_tokens
        } else {
            status.other_health.get(&profile.model)?.cap_tokens
        }
    }

    /// What the engine's capacity health says now: repeated capacity
    /// errors that call for a lower ceiling, and a suspect receipt, which
    /// names the GPUs when the last launch split the model across several.
    pub(crate) fn health_notices(&self, now: quip_types::TimestampMs) -> Vec<String> {
        let Some(health) = &self.health else {
            return Vec::new();
        };
        let split = self.applied.as_ref().is_some_and(|applied| applied.split);
        // The daemon's cap itself lives in memory; `quip status` shows it.
        health
            .cap(now)
            .map(|cap| cap.notice())
            .into_iter()
            .chain(if self.auto_probe.notifies() {
                health.suspect_notice(split)
            } else {
                health.suspect_reason(split)
            })
            .collect()
    }

    /// Only Qwen4 has per-layer embeddings to map from disk.
    pub(crate) fn memory(&self) -> Option<MemoryMode> {
        match self.target.profile.backend.as_str() {
            "external" => None,
            _ if quip_models::catalog::catalog_entry(&self.target.profile.model)
                .is_some_and(|entry| entry.family != quip_models::catalog::QWEN4_FAMILY) =>
            {
                Some(MemoryMode::Resident)
            }
            "omlx" if self.target.profile.ple_ssd_offload => Some(MemoryMode::SsdPle),
            "omlx" => Some(MemoryMode::Resident),
            _ => Some(MemoryMode::SsdPle),
        }
    }

    /// Doctor's suggestion of SSD-backed embeddings for managed oMLX: when
    /// memory limits the resident ceiling, or another instance or a larger
    /// context fits only with them, with the report's numbers where it
    /// measured them and the benchmark's otherwise. A validated offload
    /// ceiling reads as measured only while `offload_candidate` says the
    /// run's candidate for it applies, so a switch uses it.
    pub(crate) fn memory_suggestion(
        &self,
        memory_bytes: Option<u64>,
        offload_candidate: bool,
    ) -> Option<String> {
        if self.memory() != Some(MemoryMode::Resident) {
            return None;
        }
        let report = self.report.as_ref()?;
        let ReceiptLookup::Matched(receipt) = &self.lookup else {
            return None;
        };
        quip_runtime::capacity::plan::ssd_ple_suggestion(
            report,
            receipt.context_tokens,
            memory_bytes,
            self.capacity
                .model_limit
                .unwrap_or(self.capacity.configured),
            offload_candidate,
        )
    }

    /// The profile has no measurement the next launch can use, so an
    /// automatic context runs at its conservative fallback.
    pub(crate) fn unmeasured(&self) -> bool {
        !matches!(self.lookup, ReceiptLookup::Matched(_))
    }

    pub(crate) fn managed(&self) -> bool {
        self.target.profile.backend != "external"
    }

    /// `receipt` state for JSON: `missing`, `matched`, `stale`,
    /// `below_minimum` or `invalid`.
    pub(crate) fn receipt_state(&self) -> &'static str {
        match self.lookup {
            ReceiptLookup::Missing => "missing",
            ReceiptLookup::Matched(_) => "matched",
            ReceiptLookup::Stale { .. } => "stale",
            ReceiptLookup::BelowMinimum(_) => "below_minimum",
            ReceiptLookup::Invalid(_) => "invalid",
        }
    }

    /// `probe v1` from a receipt Quip's probe wrote.
    fn probe_version(method: &str) -> Option<String> {
        let rest = method.strip_prefix("quip-probe v")?;
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        (!digits.is_empty()).then(|| format!("probe v{digits}"))
    }

    /// The effective ceiling and why, such as `589,824 tokens (measured
    /// 2026-12-09, probe v1)` or `262,144 tokens (conservative default; not
    /// measured)`.
    pub(crate) fn ceiling(&self) -> String {
        let limit = grouped(self.capacity.limit);
        match &self.lookup {
            ReceiptLookup::Matched(receipt) if self.capacity.measured.is_some() => {
                let date = utc_date(receipt.measured_at_ms);
                let version = Self::probe_version(&receipt.method)
                    .map(|version| format!(", {version}"))
                    .unwrap_or_default();
                if receipt.context_tokens == self.capacity.limit {
                    return format!("{limit} tokens (measured {date}{version})");
                }
                let clamp = if self.capacity.model_limit == Some(self.capacity.limit)
                    && self.capacity.limit < self.capacity.configured
                {
                    "the model limit"
                } else {
                    "the context pin"
                };
                format!(
                    "{limit} tokens ({clamp}; measured {} on {date}{version})",
                    grouped(receipt.context_tokens)
                )
            }
            _ if self.capacity.automatic && self.capacity.limit == self.capacity.fallback => {
                format!("{limit} tokens (conservative default; not measured)")
            }
            _ => format!("{limit} tokens ({})", self.capacity.cause()),
        }
    }

    /// `1 instance (recommended 1)` or `2 instances (pinned)`.
    pub(crate) fn instances(&self) -> String {
        let count = self.capacity.instances;
        let noun = if count == 1 { "instance" } else { "instances" };
        let how = match self.capacity.instance_policy {
            InstancePolicy::Pinned(_) if self.pins.instances.is_some() => Some("pinned".into()),
            InstancePolicy::Pinned(_) => None,
            InstancePolicy::Automatic { .. } => Some(match self.recommended_instances {
                Some(recommended) => format!("recommended {recommended}"),
                None => "automatic".into(),
            }),
        };
        match how {
            Some(how) => format!("{count} {noun} ({how})"),
            None => format!("{count} {noun}"),
        }
    }

    /// Why the saved receipt does not apply, or `None` when it does or none
    /// exists.
    pub(crate) fn receipt_problem(&self) -> Option<String> {
        match &self.lookup {
            ReceiptLookup::Missing | ReceiptLookup::Matched(_) => None,
            ReceiptLookup::Stale { receipt, .. } => Some(format!(
                "The saved measurement of {} tokens from {} is for another profile: {}.",
                grouped(receipt.context_tokens),
                utc_date(receipt.measured_at_ms),
                if self.changes.is_empty() {
                    "the profile changed".into()
                } else {
                    self.changes
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join("; ")
                }
            )),
            ReceiptLookup::BelowMinimum(receipt) => Some(format!(
                "The saved measurement of {} tokens is below the {}-token minimum and is ignored.",
                grouped(receipt.context_tokens),
                grouped(quip_runtime::capacity::MINIMUM_RECEIPT_TOKENS)
            )),
            ReceiptLookup::Invalid(reason) => {
                Some(format!("The saved measurement cannot be used: {reason}."))
            }
        }
    }

    /// What `quip update` says after activation when the new daemon runs an
    /// automatic managed context without a matching measurement: the
    /// conservative ceiling, the compaction it causes and how to measure.
    pub(crate) fn update_notice(&self) -> Option<String> {
        if !self.managed()
            || !self.capacity.automatic
            || !self.unmeasured()
            || !self.auto_probe.notifies()
        {
            return None;
        }
        let fallback = grouped(self.capacity.limit);
        let why = self.receipt_problem().map_or_else(
            || "It has no capacity measurement for this host. ".into(),
            |p| format!("{p} "),
        );
        // A measurement on fewer of the GPUs stands in for the fallback.
        let size = match self.capacity.floor {
            Some(floor) => format!(
                "a provisional {fallback}-token context measured on {} until a probe measures \
                 the {} GPUs it uses now",
                gpus(floor.gpus),
                self.capacity.gpus
            ),
            None => format!("a conservative {fallback}-token context until it is measured"),
        };
        let idle = if self.auto_probe == quip_types::AutoProbe::Idle {
            format!(" {AUTO_PROBE_IDLE_NOTE}")
        } else {
            String::new()
        };
        Some(format!(
            "Capacity: {why}The engine uses {size}. A chat longer than {fallback} tokens \
             compacts at its next turn, which \
             replaces older messages with a summary. The optional `quip probe` command \
             stops the model to test a stable context size.{idle}"
        ))
    }

    /// The JSON doctor adds to its `capacity` check. `live_cap` is the cap
    /// the running daemon holds chats to now, if any.
    pub(crate) fn json(&self, live_cap: Option<u64>) -> Value {
        let receipt = match &self.lookup {
            ReceiptLookup::Matched(receipt)
            | ReceiptLookup::Stale { receipt, .. }
            | ReceiptLookup::BelowMinimum(receipt) => json!({
                "state": self.receipt_state(),
                "context_tokens": receipt.context_tokens,
                "instances": receipt.profile.instances,
                "measured_at": receipt.measured_at_ms,
                "method": redact_gpu_uuids(&receipt.method),
            }),
            ReceiptLookup::Invalid(reason) => json!({
                "state": self.receipt_state(),
                "reason": redact_gpu_uuids(reason),
            }),
            ReceiptLookup::Missing => json!({ "state": self.receipt_state() }),
        };
        let receipt_digest = match &self.lookup {
            ReceiptLookup::Matched(receipt) => Some(receipt.digest()),
            _ => None,
        };
        json!({
            "context_tokens": self.capacity.limit,
            "instances": self.capacity.instances,
            "automatic": self.capacity.automatic,
            "reason": self.capacity.reason(),
            "recommended_instances": self.recommended_instances,
            "memory": self.memory(),
            "receipt": receipt,
            "pins": self.pins.json(),
            "fallback": {
                "context_tokens": self.capacity.fallback,
                "applies": self.capacity.automatic
                    && self.unmeasured()
                    && self.capacity.floor.is_none(),
            },
            // A measurement on fewer of the GPUs, which stands in for the
            // fallback until a probe measures them all.
            "floor": self.capacity.floor.map(|floor| json!({
                "context_tokens": floor.tokens,
                "measured_at": floor.measured_at_ms,
                "gpus": floor.gpus,
                "launch_gpus": self.capacity.gpus,
            })),
            "stale_fields": self.changes.iter().map(|change| json!({
                "field": change.label,
                "before": change.before,
                "after": change.after,
            })).collect::<Vec<_>>(),
            "last_run": self.run.as_ref().map(|run| json!({
                "run_id": run.run_id,
                "phase": run.phase,
                "started_at": run.started_at_ms,
                "updated_at": run.updated_at_ms,
                "detail": run.detail.as_deref().map(redact_gpu_uuids),
            })),
            "health": self.applied.as_ref().map(|launch| {
                let applied = &launch.model;
                let now = quip_runtime::now_ms();
                json!({
                    "launched_at": launch.launched_at,
                    "context_tokens": applied.context_tokens,
                    "instances": applied.instances,
                    "worker": applied.worker,
                    "receipt_applied": receipt_digest.is_some()
                        && applied.receipt_digest == receipt_digest,
                    "reason": applied.reason,
                    "capacity_errors_24h": self.health.as_ref()
                        .map_or(0, |health| health.recent_errors(now)),
                    // The record is history: the cap its errors call for
                    // lives in the daemon's memory until the engine
                    // launches again, so only the daemon says whether it
                    // holds.
                    "recorded_cap_tokens": self.health.as_ref()
                        .and_then(|health| health.cap(now))
                        .map(|cap| cap.tokens),
                    "cap_tokens": live_cap,
                    "degraded_loads_24h": self.health.as_ref()
                        .map_or(0, |health| health.unexplained_loads(now)),
                    "suspect": self.health.as_ref()
                        .is_some_and(|health| health.suspect_at_ms.is_some()),
                })
            }),
            "auto_probe": self.auto_probe.as_str(),
            "unreadable": self.unreadable,
        })
    }

    /// The last run, when it ended without applying anything a person
    /// should know about.
    pub(crate) fn last_run_notice(&self) -> Option<String> {
        let run = self.run.as_ref()?;
        let date = utc_date(run.updated_at_ms);
        let detail = run
            .detail
            .as_deref()
            .map(|detail| format!(": {}", redact_gpu_uuids(detail)))
            .unwrap_or_default();
        let what = match run.phase {
            quip_runtime::capacity::ProbePhase::Deferred => "was deferred",
            quip_runtime::capacity::ProbePhase::Failed => "failed",
            quip_runtime::capacity::ProbePhase::Interrupted => "was interrupted",
            quip_runtime::capacity::ProbePhase::Cancelled => "was cancelled",
            _ => return None,
        };
        let detail = detail.trim_end_matches('.').to_owned();
        Some(format!("The last probe {what} on {date}{detail}."))
    }
}

/// What `auto_probe = "idle"` adds to an unmeasured host's notices.
pub(crate) const AUTO_PROBE_IDLE_NOTE: &str = "With auto_probe = \"idle\" the daemon measures \
     it by itself once nothing has run for 10 minutes and the GPU or memory is free, at most \
     once a day.";

/// The records [`CapacityView::from_parts`] combines with the target.
#[derive(Default)]
pub(crate) struct Parts {
    pub(crate) changes: Vec<Change>,
    pub(crate) pins: Pins,
    pub(crate) report: Option<CapacityProbeReport>,
    pub(crate) run: Option<ProbeRun>,
    pub(crate) applied: Option<AppliedCapacity>,
    pub(crate) health: Option<HealthRecord>,
    pub(crate) auto_probe: quip_types::AutoProbe,
    pub(crate) unreadable: Vec<String>,
    /// The provisional floor a measurement on fewer of the GPUs gives.
    pub(crate) floor: Option<SubsetFloor>,
}

/// `1 GPU` or `2 GPUs`.
pub(crate) fn gpus(count: u32) -> String {
    if count == 1 {
        "1 GPU".into()
    } else {
        format!("{count} GPUs")
    }
}

/// The changes that make `receipt` stale, with each GPU UUID cut to its
/// last four characters: doctor output gets pasted into bug reports.
pub(crate) fn stale_changes(
    receipt: &quip_runtime::capacity::CapacityReceipt,
    report: Option<&CapacityProbeReport>,
    target: &CapacityTarget,
    current: &[HostFact],
) -> Vec<Change> {
    let raw = |facts: &[HostFact], name: &str| {
        facts
            .iter()
            .find(|fact| fact.name == name)
            .map_or_else(|| "absent".to_owned(), |fact| gpu_uuid_tail(&fact.value))
    };
    staleness_with_facts(receipt, report, target, current)
        .into_iter()
        .map(|change| {
            let label = change.label();
            match &change.field {
                StaleField::HostFact(name) if is_gpu_uuid(name) => Change {
                    label,
                    // Host facts are named only with the report's.
                    before: report.map_or_else(
                        || redact_gpu_uuids(&change.before),
                        |report| raw(&report.host_facts, name),
                    ),
                    after: raw(current, name),
                },
                _ => Change {
                    label,
                    before: change.before,
                    after: change.after,
                },
            }
        })
        .collect()
}

fn is_gpu_uuid(name: &str) -> bool {
    name.strip_prefix("gpu.")
        .and_then(|rest| rest.split_once('.'))
        .is_some_and(|(index, field)| field == "uuid" && index.parse::<usize>().is_ok())
}

/// `…6789` for `GPU-0b3c56a1-…-6789`.
pub(crate) fn gpu_uuid_tail(uuid: &str) -> String {
    let chars: Vec<char> = uuid.chars().collect();
    match chars.len().checked_sub(4) {
        Some(start) if start > 0 => {
            format!("…{}", chars[start..].iter().collect::<String>())
        }
        _ => uuid.to_owned(),
    }
}

/// `text` with every `GPU-<uuid>` replaced by `GPU …<last four>`.
pub(crate) fn redact_gpu_uuids(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("GPU-") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 4..];
        let end = after
            .find(|ch: char| !(ch.is_ascii_hexdigit() || ch == '-'))
            .unwrap_or(after.len());
        let uuid = &after[..end];
        if uuid.len() > 4 {
            let tail = &uuid[uuid.len() - 4..];
            out.push_str("GPU …");
            out.push_str(tail);
        } else {
            out.push_str("GPU-");
            out.push_str(uuid);
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// `quip status`'s capacity line from the daemon's status, with the view
/// `read_files` gives of the saved files when it is needed: when no daemon
/// answers with a ceiling, and when the daemon's automatic ceiling has no
/// measurement, since only the files say that a measurement on fewer of the
/// GPUs set it.
pub(crate) fn status_from(
    live: Option<&CapacityStatus>,
    read_files: impl FnOnce() -> Option<CapacityView>,
) -> Option<String> {
    let needed = live
        .and_then(|status| status.current.as_ref())
        .is_none_or(|current| current.automatic && current.measured_at.is_none());
    let view = if needed { read_files() } else { None };
    status_line(live, view.as_ref())
}

/// `quip status`'s capacity line from the daemon's status, or from the
/// files when no daemon answers.
pub(crate) fn status_line(
    live: Option<&CapacityStatus>,
    view: Option<&CapacityView>,
) -> Option<String> {
    if let Some(run) = live
        .and_then(|status| status.run.as_ref())
        .filter(|run| !run.phase.is_finished() && run.phase != CapacityPhase::Unknown)
    {
        return Some(format!("Capacity: {}", running(run)));
    }
    let probe = match live.and_then(|status| status.run.as_ref()) {
        Some(run) if run.phase == CapacityPhase::Unknown => "probe state unknown",
        _ => "no probe running",
    };
    if let Some(current) = live.and_then(|status| status.current.as_ref()) {
        // The daemon's summary has no floor; the files resolve the same one.
        let floor = view
            .and_then(|view| view.capacity.floor)
            .filter(|floor| floor.tokens == current.context_tokens);
        let when = match (current.measured_at, floor) {
            (Some(at), _) => format!("measured {}", utc_date(at)),
            (None, Some(floor)) if current.automatic => format!(
                "provisional; measured {} on {}",
                utc_date(floor.measured_at_ms),
                gpus(floor.gpus)
            ),
            (None, _) if current.automatic => "conservative default; not measured".into(),
            (None, _) => current.reason.clone(),
        };
        let count = current.instances;
        let split = split_marker(current.gpus.len());
        let memory = current
            .memory_mode()
            .or_else(|| view.and_then(CapacityView::memory))
            .map(|memory| format!(" · memory: {}", memory.label()))
            .unwrap_or_default();
        let health = live.map(health_markers).unwrap_or_default();
        return Some(format!(
            "Capacity: {} tokens ({when}) · {count} instance{}{split}{memory}{health} · {probe}",
            grouped(current.context_tokens),
            if count == 1 { "" } else { "s" }
        ));
    }
    let view = view?;
    let split = split_marker(view.target.gpus.known().map_or(0, |set| set.used.len()));
    let memory = view
        .memory()
        .map(|memory| format!(" · memory: {}", memory.label()))
        .unwrap_or_default();
    Some(format!(
        "Capacity: {} · {}{split}{memory} · {probe}",
        view.ceiling(),
        view.instances()
    ))
}

/// ` · 2 GPUs` after the instance count when the model is split across
/// several GPUs; nothing for one.
fn split_marker(gpus: usize) -> String {
    if gpus > 1 {
        format!(" · {gpus} GPUs")
    } else {
        String::new()
    }
}

/// What the daemon's capacity health adds to the status line: a cap
/// repeated capacity errors set, a degraded load `allow_partial_offload`
/// kept, a split load llama.cpp ran without pipeline parallelism, and,
/// unless `auto_probe = "off"`, a suspect receipt's re-probe
/// suggestion.
fn health_markers(status: &CapacityStatus) -> String {
    let mut markers = String::new();
    if let Some(health) = &status.health {
        markers.push_str(&model_markers(health, status.auto_probe.notifies()));
    }
    for (model, health) in &status.other_health {
        let details = model_markers(health, false);
        if !details.is_empty() {
            markers.push_str(&format!(" · {model}{details}"));
        }
    }
    markers
}

fn model_markers(health: &quip_types::CapacityHealth, suggest_probe: bool) -> String {
    let mut markers = String::new();
    if let Some(cap) = health.cap_tokens {
        markers.push_str(&format!(
            " · held to {} tokens after capacity errors",
            grouped(cap)
        ));
    }
    if let Some(notice) = &health.pool_notice {
        markers.push_str(" · ");
        markers.push_str(notice);
    }
    if health.degraded.is_some() {
        markers.push_str(" · partly on the CPU");
    }
    if health.pipeline_off.is_some() {
        markers.push_str(" · pipeline parallelism off");
    }
    if health.suspect.is_some() && suggest_probe {
        markers.push_str(" · re-probe suggested");
    }
    markers
}

/// The status commands and the probe follower describe the same request.
pub(crate) fn running(run: &CapacityRun) -> String {
    let mut text = format!("probe {}", step_text(run, 0));
    if run.phase == CapacityPhase::Measuring
        && let Some(notice) = run.progress.as_ref().and_then(|p| p.notice.as_deref())
    {
        text.push_str(" · ");
        text.push_str(notice);
    }
    text
}

/// Steps can repeat, so only show a percentage for a measured prompt.
/// Only a spinner waiting for a new poll ages the previous status.
pub(crate) fn step_text(run: &CapacityRun, age: u64) -> String {
    let mut text = phase_label(run.phase).to_owned();
    let elapsed = (run.updated_at.saturating_sub(run.started_at) / 1_000).saturating_add(age);
    if age >= quip_tui::PROBE_QUIET_SECONDS {
        return format!("waiting for a daemon update, {} elapsed", clock(elapsed));
    }
    let progress = run
        .progress
        .as_ref()
        .filter(|_| run.phase == CapacityPhase::Measuring);
    if let Some(progress) = progress {
        let step_eta = progress
            .eta_seconds
            .and_then(|seconds| seconds.checked_sub(age))
            .filter(|seconds| *seconds > 0);
        let mut detail = progress.detail.chars();
        if let Some(first) = detail.next() {
            text = first.to_lowercase().chain(detail).collect();
        }
        if let Some(input) = progress
            .prefill
            .filter(|input| input.total > 0 && input.processed <= input.total)
        {
            if input.processed == input.total {
                text.push_str(&format!(
                    ", read {} prompt tokens, checking reply",
                    grouped(input.total)
                ));
            } else {
                let percent = u128::from(input.processed) * 100 / u128::from(input.total);
                text.push_str(&format!(
                    ", prompt {percent}% ({}/{} tokens)",
                    grouped(input.processed),
                    grouped(input.total)
                ));
                let quiet = input.last_update_seconds.saturating_add(age);
                if quiet >= quip_tui::PROBE_QUIET_SECONDS {
                    text.push_str(&format!(", no new tokens for {}", clock(quiet)));
                } else if let Some(eta) = step_eta {
                    text.push_str(&format!(", prompt ETA {}", clock(eta)));
                }
            }
        } else if let Some(eta) = step_eta {
            text.push_str(&format!(", step ETA {}", clock(eta)));
        }
    }
    if elapsed > 0 {
        text.push_str(&format!(", {} elapsed", clock(elapsed)));
    }
    if let Some(eta) = progress.and_then(|p| quip_tui::probe_eta_text(p, age)) {
        text.push_str(&format!(" · Probe {eta}"));
    }
    text
}

/// A phase as a word, such as `waiting for turns to finish`.
pub(crate) fn phase_label(phase: CapacityPhase) -> &'static str {
    match phase {
        CapacityPhase::Requested => "requested",
        CapacityPhase::Pending => "waiting for running work to finish",
        CapacityPhase::Stopping => "stopping the production engine",
        CapacityPhase::Measuring => "measuring",
        CapacityPhase::Deciding => "deciding",
        CapacityPhase::Applying => "applying",
        CapacityPhase::Restoring => "restoring production",
        CapacityPhase::Applied => "applied",
        CapacityPhase::Proposed => "proposed",
        CapacityPhase::Cancelled => "cancelled",
        CapacityPhase::Deferred => "deferred",
        CapacityPhase::Failed => "failed",
        CapacityPhase::Interrupted => "interrupted",
        CapacityPhase::Unknown => "in an unknown phase",
    }
}

/// `1:42` for 102 seconds, `1:02:03` past an hour.
pub(crate) fn clock(seconds: u64) -> String {
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// Live devices can differ from the ordinary capacity during a 1M request.
pub(crate) fn engine_gpus(engine: &quip_types::EngineStatus) -> Option<String> {
    let mut parts = Vec::new();
    if !engine.gpus.is_empty() {
        parts.push(format!("GPUs in use: {}", engine.gpus.join(" and ")));
    }
    if let Some(next) = &engine.next_gpus {
        if let Some(reason) = &next.blocked {
            parts.push(reason.clone());
        } else if !next.gpus.is_empty() {
            let labels = next.gpus.join(" and ");
            parts.push(if next.waiting_for == quip_types::NextGpus::SWITCHING {
                format!("Switching the engine to {labels}.")
            } else if engine.process_id.is_none() {
                format!("The next engine start will use {labels}.")
            } else {
                format!("The engine will switch to {labels} when idle.")
            });
        }
    }
    if let Some(error) = &engine.gpu_switch_error {
        parts.push(error.clone());
    }
    (!parts.is_empty()).then(|| parts.join("  "))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use quip_runtime::capacity::{CapacityProfile, CapacityReceipt, ProfileChanges};

    #[test]
    fn live_devices_and_the_pending_choice_are_separate() {
        let mut engine: quip_types::EngineStatus = serde_json::from_value(serde_json::json!({
            "backend": "llama_cpp", "process_id": 42, "inhibited": false, "activity": null,
            "affected_runs": [], "gpus": ["GPU 0", "GPU 1"],
            "next_gpus": {"gpus": ["GPU 1"], "waiting_for": "nothing to use the engine"}
        }))
        .unwrap();
        let text = engine_gpus(&engine).unwrap();
        assert!(text.contains("GPU 0 and GPU 1"));
        assert!(text.contains("switch to GPU 1 when idle"));
        engine.process_id = None;
        engine.gpus.clear();
        engine.next_gpus.as_mut().unwrap().waiting_for = quip_types::NextGpus::SWITCHING.into();
        assert_eq!(
            engine_gpus(&engine).unwrap(),
            "Switching the engine to GPU 1."
        );
        engine.next_gpus.as_mut().unwrap().blocked = Some("No usable GPU.".into());
        let text = engine_gpus(&engine).unwrap();
        assert!(text.contains("No usable GPU."));
        assert!(!text.contains("when idle"));
        engine.next_gpus = None;
        engine.gpus.clear();
        assert!(engine_gpus(&engine).is_none());
    }

    // 2026-12-09T00:00:00Z
    pub(crate) const MEASURED_AT: u64 = 1_796_774_400_000;

    pub(crate) fn mac_target(automatic: bool) -> CapacityTarget {
        CapacityTarget {
            profile: CapacityProfile {
                host: "sha256:host".into(),
                backend: "omlx".into(),
                backend_revision: "omlx 0.3.4".into(),
                model: "qwen4-abliterated".into(),
                weights: "fixture/weights@1".into(),
                instances: 1,
                ple_ssd_offload: false,
            },
            configured: if automatic { 1_048_576 } else { 524_288 },
            model_limit: Some(1_048_576),
            automatic,
            fallback: if automatic { 262_144 } else { 524_288 },
            instances: InstancePolicy::Automatic { max: 2 },
            allow_partial_offload: false,
            gpus: Default::default(),
        }
    }

    pub(crate) fn receipt(target: &CapacityTarget, tokens: u64) -> CapacityReceipt {
        CapacityReceipt::new(
            target.profile.clone(),
            tokens,
            MEASURED_AT,
            "quip-probe v1 omlx k=1: fixture; quip 0.1.0 (unknown); run r1",
        )
    }

    pub(crate) fn view(
        target: CapacityTarget,
        lookup: ReceiptLookup,
        parts: Parts,
    ) -> CapacityView {
        CapacityView::from_parts(target, lookup, parts)
    }

    #[test]
    fn models_without_per_layer_embeddings_are_resident_on_both_backends() {
        for entry in quip_models::catalog::MODEL_CATALOG {
            if entry.family == quip_models::catalog::QWEN4_FAMILY {
                continue;
            }
            for mut target in [mac_target(true), split_target()] {
                target.profile.model = entry.id.into();
                let capacity = view(target, ReceiptLookup::Missing, Parts::default());
                assert_eq!(capacity.memory(), Some(MemoryMode::Resident));
            }
        }
    }

    #[test]
    fn doctor_matches_the_receipt_of_the_saved_model_in_a_multi_model_launch() {
        let mut target = mac_target(true);
        target.profile.model = "qwen4-standard".into();
        let lookup = ReceiptLookup::Matched(receipt(&target, 196_608));
        let second = AppliedModel::new(
            &target.profile,
            &lookup,
            &target.resolve_lookup(lookup.clone()),
            1,
        );
        let primary = mac_target(true);
        let launch = AppliedCapacity::new(
            &primary.profile,
            &ReceiptLookup::Missing,
            &primary.resolve_lookup(ReceiptLookup::Missing),
            2,
            MEASURED_AT,
        );
        let health = |applied| {
            view(
                target.clone(),
                lookup.clone(),
                Parts {
                    applied: Some(applied),
                    ..Parts::default()
                },
            )
            .json(None)["health"]
                .clone()
        };
        assert!(health(launch.clone()).is_null());
        let mut both = launch.serving(vec![second.clone()]);
        let data = health(both.clone());
        assert_eq!(data["context_tokens"], 196_608);
        assert_eq!(data["receipt_applied"], true);
        assert_eq!(data["instances"], 1);
        assert_eq!(data["reason"], second.reason);
        assert_eq!(data["launched_at"], MEASURED_AT);
        both.backend = "llama.cpp".into();
        assert!(health(both).is_null());
    }

    /// The suspect receipt's notice says the GPU, or the GPUs when the
    /// last launch split the model across several.
    #[test]
    fn the_suspect_notice_names_the_gpus_of_a_split() {
        let target = mac_target(true);
        let mut health = HealthRecord::new(&target.profile.backend, &target.profile.model, None);
        health.suspect_at_ms = Some(MEASURED_AT);
        let mut applied = AppliedCapacity::new(
            &target.profile,
            &ReceiptLookup::Missing,
            &target.resolve_lookup(ReceiptLookup::Missing),
            1,
            MEASURED_AT,
        );
        let notices = |applied: &AppliedCapacity| {
            view(
                target.clone(),
                ReceiptLookup::Missing,
                Parts {
                    applied: Some(applied.clone()),
                    health: Some(health.clone()),
                    ..Parts::default()
                },
            )
            .health_notices(MEASURED_AT)
        };
        assert_eq!(
            notices(&applied),
            [
                "3 llama.cpp loads in 24 hours did not land entirely on the GPU while no other GPU \
              job ran, so the measured capacity may no longer fit this GPU; a driver or desktop \
              change may have taken GPU memory. Run /probe to measure it again."
            ]
        );
        applied.gpus = vec![
            "gpu-ce7fc115-a5a0-e854-7230-66f5e1a81583".into(),
            "gpu-e97ced9a-8975-3c69-2ee4-b5506c58b591".into(),
        ];
        assert_eq!(
            notices(&applied),
            [
                "3 llama.cpp loads in 24 hours did not land entirely on the GPUs while no other GPU \
              job ran, so the measured capacity may no longer fit these GPUs; a driver or desktop \
              change may have taken GPU memory. Run /probe to measure it again."
            ]
        );
    }

    #[test]
    fn update_names_the_conservative_ceiling_and_the_compaction_it_causes() {
        let notice = view(mac_target(true), ReceiptLookup::Missing, Parts::default())
            .update_notice()
            .expect("an unmeasured automatic Mac context");
        assert_eq!(
            notice,
            "Capacity: It has no capacity measurement for this host. The engine uses a \
             conservative 262,144-token context until it is measured. A chat longer than \
             262,144 tokens compacts at its next turn, which replaces older messages with a \
             summary. The optional `quip probe` command \
             stops the model to test a stable context size."
        );

        // A stale receipt names what changed.
        let target = mac_target(true);
        let stale = ReceiptLookup::Stale {
            receipt: receipt(&target, 589_824),
            changed: ProfileChanges::default(),
        };
        let notice = view(
            target.clone(),
            stale,
            Parts {
                changes: vec![Change {
                    label: "backend revision".into(),
                    before: "omlx 0.3.3".into(),
                    after: "omlx 0.3.4".into(),
                }],
                ..Parts::default()
            },
        )
        .update_notice()
        .unwrap();
        assert!(
            notice.starts_with(
                "Capacity: The saved measurement of 589,824 tokens from 2026-12-09 is for \
                 another profile: backend revision omlx 0.3.3 → omlx 0.3.4. The engine uses a \
                 conservative 262,144-token context"
            ),
            "{notice}"
        );

        // A matching receipt, a context pin and an external endpoint say
        // nothing.
        let matched = ReceiptLookup::Matched(receipt(&target, 589_824));
        assert_eq!(
            view(target, matched, Parts::default()).update_notice(),
            None
        );
        let pinned = mac_target(false);
        assert_eq!(
            view(pinned, ReceiptLookup::Missing, Parts::default()).update_notice(),
            None
        );
        // `off` leaves it to doctor; `idle` says the daemon measures it.
        let off = Parts {
            auto_probe: quip_types::AutoProbe::Off,
            ..Parts::default()
        };
        assert_eq!(
            view(mac_target(true), ReceiptLookup::Missing, off).update_notice(),
            None
        );
        let idle = Parts {
            auto_probe: quip_types::AutoProbe::Idle,
            ..Parts::default()
        };
        assert!(
            view(mac_target(true), ReceiptLookup::Missing, idle)
                .update_notice()
                .unwrap()
                .ends_with(AUTO_PROBE_IDLE_NOTE)
        );
        let mut external = mac_target(false);
        external.profile.backend = "external".into();
        assert_eq!(
            view(external, ReceiptLookup::Missing, Parts::default()).update_notice(),
            None
        );
    }

    #[test]
    fn status_names_the_ceiling_or_the_running_probe() {
        use quip_types::{CapacityProgress, CapacitySummary, EngineBackend};
        let measured = CapacityStatus {
            backend: EngineBackend::Omlx,
            probe_model: None,
            current: Some(CapacitySummary {
                context_tokens: 589_824,
                instances: 1,
                automatic: true,
                measured_at: Some(MEASURED_AT),
                reason: "measured on 2026-12-09".into(),
                memory: Vec::new(),
                gpus: Vec::new(),
            }),
            run: None,
            work: None,
            other_health: Default::default(),
            health: None,
            auto_probe: Default::default(),
        };
        assert_eq!(
            status_line(Some(&measured), None).unwrap(),
            "Capacity: 589,824 tokens (measured 2026-12-09) · 1 instance · no probe running"
        );
        // A daemon that reports its memory mode names it.
        let mut offloaded = measured.clone();
        offloaded.current.as_mut().unwrap().memory = vec![quip_types::MemoryMode::SsdPle];
        assert_eq!(
            status_line(Some(&offloaded), None).unwrap(),
            "Capacity: 589,824 tokens (measured 2026-12-09) · 1 instance · memory: SSD-backed \
             embeddings · no probe running"
        );
        // The daemon's capacity health shows beside the ceiling; a suspect
        // receipt's suggestion follows auto_probe.
        let mut unhealthy = measured.clone();
        unhealthy.health = Some(quip_types::CapacityHealth {
            cap_tokens: Some(387_000),
            cap_notice: Some("Capacity errors at 430,000 tokens (2 in 24 h)".into()),
            suspect: Some("3 llama.cpp loads".into()),
            degraded: Some("kept".into()),
            pool_notice: None,
            pipeline_off: None,
        });
        assert_eq!(
            status_line(Some(&unhealthy), None).unwrap(),
            "Capacity: 589,824 tokens (measured 2026-12-09) · 1 instance · held to 387,000 \
             tokens after capacity errors · partly on the CPU · re-probe suggested · no probe \
             running"
        );
        unhealthy.auto_probe = quip_types::AutoProbe::Off;
        assert_eq!(
            status_line(Some(&unhealthy), None).unwrap(),
            "Capacity: 589,824 tokens (measured 2026-12-09) · 1 instance · held to 387,000 \
             tokens after capacity errors · partly on the CPU · no probe running"
        );
        let mut second = measured.clone();
        second.other_health.insert(
            "qwen4-standard".into(),
            quip_types::CapacityHealth {
                cap_tokens: Some(135_000),
                ..Default::default()
            },
        );
        assert!(
            status_line(Some(&second), None)
                .unwrap()
                .contains("qwen4-standard · held to 135,000 tokens after capacity errors")
        );
        let mut shared = measured.clone();
        shared.health = Some(quip_types::CapacityHealth {
            pool_notice: Some("Waiting for the engine to release cancelled work.".into()),
            ..Default::default()
        });
        let line = status_line(Some(&shared), None).unwrap();
        assert!(line.contains("release cancelled work"));
        assert!(!line.contains("held to"));
        let mut fell_back = measured.clone();
        fell_back.health = Some(quip_types::CapacityHealth {
            pipeline_off: Some("llama.cpp turned pipeline parallelism off".into()),
            ..quip_types::CapacityHealth::default()
        });
        assert_eq!(
            status_line(Some(&fell_back), None).unwrap(),
            "Capacity: 589,824 tokens (measured 2026-12-09) · 1 instance · pipeline parallelism \
             off · no probe running"
        );
        let running = CapacityStatus {
            run: Some(CapacityRun {
                run_id: "r1".into(),
                phase: CapacityPhase::Measuring,
                started_at: MEASURED_AT,
                updated_at: MEASURED_AT,
                detail: None,
                deferred: None,
                progress: Some(CapacityProgress {
                    step: 5,
                    steps: 5,
                    detail: "Validating 589,824 tokens".into(),
                    eta_seconds: Some(102),
                    probe_eta: Some(quip_types::CapacityProbeEta {
                        seconds: 540,
                        with_retries_seconds: 1560,
                    }),
                    prefill: Some(quip_types::CapacityPrefill {
                        processed: 147_456,
                        total: 589_824,
                        last_update_seconds: 1,
                    }),
                    notice: None,
                }),
                before: None,
                after: None,
                proposal: None,
                applies_at_next_start: false,
                automatic: false,
            }),
            ..measured.clone()
        };
        assert_eq!(
            status_line(Some(&running), None).unwrap(),
            "Capacity: probe validating 589,824 tokens, prompt 25% (147,456/589,824 tokens), \
             prompt ETA 1:42 · Probe ~9m · ~26m with retries"
        );
        // Without an answer from the daemon, the saved settings and
        // receipts give the line.
        let saved = view(mac_target(true), ReceiptLookup::Missing, Parts::default());
        assert_eq!(
            status_line(None, Some(&saved)).unwrap(),
            "Capacity: 262,144 tokens (conservative default; not measured) · 1 instance \
             (automatic) · memory: Resident · no probe running"
        );
        assert_eq!(status_line(None, None), None);
    }

    /// Managed llama.cpp on two RTX 4090s of a host that lists both, with
    /// an automatic context.
    pub(crate) fn split_target() -> CapacityTarget {
        use quip_runtime::capacity::host::{GpuFacts, GpuSetFacts};
        let mut target = mac_target(true);
        target.profile.backend = "llama.cpp".into();
        target.profile.backend_revision = "b9000 preset:01234567 gpus:2-01d2998b".into();
        target.fallback = 32_768;
        target.instances = InstancePolicy::Pinned(1);
        target.gpus = GpuFacts::Known(GpuSetFacts {
            limits: None,
            listed: 2,
            legacy: Some("GPU-e97ced9a-0000-0000-0000-000000000000".into()),
            used: vec![
                "GPU-e97ced9a-0000-0000-0000-000000000000".into(),
                "GPU-f3a81c52-0000-0000-0000-000000000000".into(),
            ],
            memory_total_mib: vec![Some(24_564); 2],
        });
        target
    }

    /// A measurement on 1 of the 2 GPUs.
    pub(crate) fn subset_floor() -> Parts {
        Parts {
            floor: Some(SubsetFloor {
                tokens: 184_320,
                measured_at_ms: MEASURED_AT,
                gpus: 1,
            }),
            ..Parts::default()
        }
    }

    /// A measurement on fewer of the GPUs stands in for the conservative
    /// fallback, and the doctor and `quip update` say it is provisional.
    #[test]
    fn a_measurement_on_fewer_gpus_reads_as_a_provisional_ceiling() {
        let floored = view(split_target(), ReceiptLookup::Missing, subset_floor());
        assert_eq!(
            floored.ceiling(),
            "184,320 tokens (measured on 2026-12-09 on 1 GPU; provisional across 2 GPUs until a \
             probe measures them)"
        );
        assert_eq!(
            floored.update_notice().unwrap(),
            "Capacity: It has no capacity measurement for this host. The engine uses a \
             provisional 184,320-token context measured on 1 GPU until a probe measures the 2 \
             GPUs it uses now. A chat longer than 184,320 tokens compacts at its next turn, \
             which replaces older messages with a summary. The optional `quip probe` command \
             stops the model to test a stable context size."
        );
        let fallback = view(split_target(), ReceiptLookup::Missing, Parts::default());
        assert_eq!(
            fallback.ceiling(),
            "32,768 tokens (conservative default; not measured)"
        );
    }

    /// A split launch names its GPU count after the instances, from the
    /// daemon or the files; a measurement on fewer of the GPUs reads as
    /// provisional, not as the conservative default.
    #[test]
    fn status_names_the_gpus_a_split_runs_on() {
        use quip_types::{CapacitySummary, EngineBackend};
        let split = CapacityStatus {
            backend: EngineBackend::LlamaCpp,
            probe_model: None,
            current: Some(CapacitySummary {
                context_tokens: 765_952,
                instances: 1,
                automatic: true,
                // 2026-12-12
                measured_at: Some(MEASURED_AT + 3 * 86_400_000),
                reason: "measured on 2026-12-12 across 2 GPUs; configured 1,048,576".into(),
                memory: Vec::new(),
                gpus: vec![
                    "GPU 0 (GPU-e97ced9a…)".into(),
                    "GPU 1 (GPU-f3a81c52…)".into(),
                ],
            }),
            run: None,
            work: None,
            other_health: Default::default(),
            health: None,
            auto_probe: Default::default(),
        };
        assert_eq!(
            status_line(Some(&split), None).unwrap(),
            "Capacity: 765,952 tokens (measured 2026-12-12) · 1 instance · 2 GPUs · no probe \
             running"
        );
        // One GPU named, of several listed, is no split.
        let mut one = split.clone();
        one.current.as_mut().unwrap().gpus.truncate(1);
        assert_eq!(
            status_line(Some(&one), None).unwrap(),
            "Capacity: 765,952 tokens (measured 2026-12-12) · 1 instance · no probe running"
        );

        // Without a daemon the files give the line. A running daemon's
        // floored ceiling has no measurement, so the status reads the files
        // for the floor; a measured one reads none.
        let floored_view = || Some(view(split_target(), ReceiptLookup::Missing, subset_floor()));
        assert_eq!(
            status_from(None, floored_view).unwrap(),
            "Capacity: 184,320 tokens (measured on 2026-12-09 on 1 GPU; provisional across 2 \
             GPUs until a probe measures them) · 1 instance · 2 GPUs · memory: SSD-backed \
             embeddings · no probe running"
        );
        let mut live = split.clone();
        let current = live.current.as_mut().unwrap();
        (current.context_tokens, current.measured_at) = (184_320, None);
        current.memory = vec![MemoryMode::SsdPle];
        current.reason = "measured on 2026-12-09 on 1 GPU; provisional across 2 GPUs until a \
                          probe measures them; configured 1,048,576"
            .into();
        assert_eq!(
            status_from(Some(&live), floored_view).unwrap(),
            "Capacity: 184,320 tokens (provisional; measured 2026-12-09 on 1 GPU) · 1 instance \
             · 2 GPUs · memory: SSD-backed embeddings · no probe running"
        );
        assert_eq!(
            status_from(Some(&split), || panic!("a measured ceiling reads no files")).unwrap(),
            "Capacity: 765,952 tokens (measured 2026-12-12) · 1 instance · 2 GPUs · no probe \
             running"
        );
        let fallback = view(split_target(), ReceiptLookup::Missing, Parts::default());
        assert_eq!(
            status_line(None, Some(&fallback)).unwrap(),
            "Capacity: 32,768 tokens (conservative default; not measured) · 1 instance · 2 GPUs \
             · memory: SSD-backed embeddings · no probe running"
        );
    }

    #[test]
    fn gpu_uuids_keep_only_their_last_four_characters() {
        assert_eq!(
            gpu_uuid_tail("GPU-0b3c56a1-1111-2222-3333-444455556789"),
            "…6789"
        );
        assert_eq!(gpu_uuid_tail("abc"), "abc");
        assert_eq!(
            redact_gpu_uuids(
                "GPU-0b3c56a1-1111-2222-3333-444455556789 was in use; GPU-12 too; no GPU here"
            ),
            "GPU …6789 was in use; GPU-12 too; no GPU here"
        );
        assert_eq!(clock(102), "1:42");
        assert_eq!(clock(3_723), "1:02:03");
    }
}
