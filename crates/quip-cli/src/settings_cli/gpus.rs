//! `quip settings set capacity.gpus`: GPU indexes, UUID prefixes or full
//! UUIDs become full UUIDs, checked against the GPUs this host lists.
//! An optional percentage limits VRAM per card, e.g. `0:70%,1:100%`.

use quip_runtime::{
    ExecutionSettings, RuntimePaths, Settings,
    capacity::{
        CapacityTarget, HostFact, ReceiptLookup, grouped,
        host::{
            DetectedGpus, Exclusion, GpuChoice, GpuFacts, GpuSetFacts, HostFacts, LLAMA_GPU,
            NvidiaSmi,
            choice::{canonical_uuid, lowercase_uuid},
        },
    },
};

use std::collections::BTreeMap;

const KEY: &str = "capacity.gpus";

/// What `quip settings set capacity.gpus` could learn about this host's
/// GPUs.
pub(crate) enum HostGpus {
    /// Managed llama.cpp does not run on this host, which is not x86_64
    /// Linux.
    Unsupported,
    /// The inventory `nvidia-smi` printed, or why it could not be read.
    Read(Result<DetectedGpus, String>),
}

impl HostGpus {
    /// This host's GPUs for `settings`, read with `nvidia-smi`, which also
    /// refreshes the inventory cache under the state directory.
    pub(crate) fn system(paths: &RuntimePaths, settings: &Settings, host: &HostFacts) -> Self {
        if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            return Self::Unsupported;
        }
        let ExecutionSettings::ManagedLlamaCpp(managed) = &settings.execution else {
            return Self::Unsupported;
        };
        Self::Read(
            GpuSetFacts::detect(
                &paths.state,
                host,
                &NvidiaSmi::system(),
                managed.gpu_options(),
                &GpuChoice::All,
            )
            .map_err(|error| error.to_string()),
        )
    }
}

/// The value to save for `capacity.gpus` and what the receipt says about
/// it.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Prepared {
    /// The TOML value, or `None` to remove the key, which means every GPU.
    pub(crate) value: Option<String>,
    /// Notes the receipt adds as they are.
    pub(crate) notes: Vec<String>,
    /// The GPUs the engine launches on with the saved choice, such as
    /// `GPU 0 (GPU-e97ced9a…) and GPU 1 (GPU-f3a81c52…)`, for the note that
    /// also gives the context the choice runs at.
    pub(crate) engine: Option<EngineChoice>,
}

/// Keep the selection used to validate the setting and label the GPUs.
/// A missing or stale disk cache must not change the receipt lookup.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct EngineChoice {
    label: String,
    gpus: GpuFacts,
}

/// How one entry of the value names a GPU.
enum Entry {
    Index(u32),
    Uuid(String),
    /// The start of a UUID, and the entry as given, for messages.
    Prefix {
        prefix: String,
        given: String,
    },
}

/// Turn the value given for `capacity.gpus` into the value to save.
/// `all` and `--unset` remove the key. Anything else needs managed
/// llama.cpp on Linux and becomes the full UUIDs, lowercase and sorted.
/// `gpus` is read only for a list.
pub(crate) fn prepare(
    settings: &Settings,
    value: Option<&str>,
    gpus: impl FnOnce() -> HostGpus,
) -> Result<Prepared, String> {
    let Some(value) = value.map(str::trim) else {
        return Ok(Prepared::default());
    };
    if value == "all" || value == "\"all\"" {
        return Ok(Prepared::default());
    }
    let ExecutionSettings::ManagedLlamaCpp(managed) = &settings.execution else {
        return Err(format!(
            "{KEY} applies to managed llama.cpp on Linux, which runs on NVIDIA GPUs; it \
             changes nothing for this backend"
        ));
    };
    let entries = entries(value)?;
    let inventory = match gpus() {
        HostGpus::Unsupported => {
            return Err(format!(
                "{KEY} applies to managed llama.cpp on Linux, which runs on NVIDIA GPUs; it \
                 changes nothing on this host"
            ));
        }
        HostGpus::Read(inventory) => inventory,
    };
    let inventory = match inventory {
        Ok(inventory) => inventory,
        Err(error) => {
            // Full UUIDs need no inventory; they are saved unchecked.
            let choice = resolve_choice(&entries, |entry| match entry {
                Entry::Uuid(uuid) => Ok(uuid.clone()),
                Entry::Index(_) | Entry::Prefix { .. } => Err(format!(
                    "{KEY}: could not list the GPUs ({error}); give full UUIDs, or all"
                )),
            })?;
            return Ok(Prepared {
                value: Some(toml_value(&choice)),
                notes: vec![format!(
                    "{KEY} was not checked against this host's GPUs, because they could not be \
                     listed ({error})."
                )],
                engine: None,
            });
        }
    };
    let saved = resolve_choice(&entries, |entry| resolve(entry, &inventory))?;
    let mut desired = settings.clone();
    desired.capacity.gpus = saved.clone();
    let choice = desired.effective_gpus();
    let selection = LLAMA_GPU.select_all(
        &inventory.devices,
        inventory.details.as_deref(),
        managed.gpu_options(),
        &choice,
    );
    if let Some(gpu) = selection.excluded.iter().find(|gpu| {
        choice.includes(&gpu.device.uuid) && matches!(gpu.reason, Exclusion::Ineligible(_))
    }) {
        return Err(format!(
            "{KEY}: {} cannot run the model: {}",
            short_label(&inventory, &gpu.device.uuid),
            gpu.reason.text()
        ));
    }
    if selection.used.is_empty() {
        desired.capacity.gpus = GpuChoice::All;
        let usable = LLAMA_GPU.select_all(
            &inventory.devices,
            inventory.details.as_deref(),
            managed.gpu_options(),
            &desired.effective_gpus(),
        );
        let labels: Vec<String> = usable.used.iter().map(|gpu| gpu.label()).collect();
        return Err(if labels.is_empty() {
            format!(
                "{KEY} must include at least one GPU this host can use, and this host lists \
                 none"
            )
        } else {
            format!(
                "{KEY} must include at least one GPU this host can use: {}",
                either(&labels)
            )
        });
    }
    let mut notes = Vec::new();
    if let Some(note) = crate::settings_tui::gpus::skipped_gpu_note(&selection, &choice) {
        notes.push(note);
    }
    if inventory
        .devices
        .iter()
        .all(|device| choice.includes(&device.uuid))
    {
        notes.push(format!(
            "{KEY} names every GPU this host lists; a GPU added later is not used until you \
             add it. Use all to include new GPUs automatically."
        ));
    }
    for uuid in &selection.missing {
        notes.push(format!(
            "{} is not listed by the NVIDIA driver; it is used when it appears.",
            HostFact::short_gpu_uuid(uuid)
        ));
    }
    let labels: Vec<String> = selection
        .launched()
        .iter()
        .map(|gpu| {
            let mut label = gpu.label();
            if matches!(choice, GpuChoice::Budgets(_) | GpuChoice::AllCapped(_)) {
                label.push_str(&format!(" at {}% VRAM", choice.percent(&gpu.device.uuid)));
            }
            label
        })
        .collect();
    let engine = join(&labels, "and");
    Ok(Prepared {
        value: Some(toml_value(&saved)),
        notes,
        engine: Some(EngineChoice {
            label: engine,
            gpus: GpuFacts::Known(GpuSetFacts::for_choice(&selection, &choice)),
        }),
    })
}

/// The receipt note for a saved choice the engine launches on `engine`:
/// when it applies and the estimated context for an unmeasured choice.
pub(crate) fn engine_note(
    paths: &RuntimePaths,
    settings: &Settings,
    choice: &EngineChoice,
    host: &HostFacts,
) -> String {
    let engine = &choice.label;
    let mut note = format!("{KEY}: the engine switches to {engine} when it is next idle");
    if let Some(preview) =
        CapacityTarget::gpu_preview_for_runtime(settings, paths, host, &choice.gpus)
    {
        // An earlier measurement can restore a receipt for the choice, or
        // give it a provisional floor.
        let (lookup, capacity) = preview
            .target
            .resolve_earlier(&paths.state, &host.fingerprint_facts());
        if preview.insufficient_budget && capacity.measured.is_none() {
            let warning = crate::settings_tui::gpus::insufficient_note(&capacity, &preview);
            return format!("{KEY}: {engine}. {warning}");
        }
        if !matches!(lookup, ReceiptLookup::Matched(_)) {
            let limit = capacity.limit;
            note.push_str(&format!(
                ". Quip uses a context of {} tokens",
                grouped(limit)
            ));
        }
    }
    note.push('.');
    note
}

/// The entries of `value`: a TOML array of strings, or a comma-separated
/// list. An entry may be a label as `quip doctor` and `quip probe --plan`
/// print it, `GPU 1 (GPU-f3a81c52…)` or `GPU-f3a81c52…`, which names the
/// GPU by the start of its UUID.
fn entries(value: &str) -> Result<Vec<(Entry, u8)>, String> {
    let texts: Vec<String> = match value.strip_prefix('[') {
        Some(list) => toml_strings(list)
            .ok_or_else(|| format!("{KEY} must be \"all\" or a list of GPU UUIDs"))?,
        None => value
            .split(',')
            .map(|text| text.trim().to_owned())
            .collect(),
    };
    if texts.is_empty() || texts.iter().all(String::is_empty) {
        return Err(format!("{KEY} must name at least one GPU, or be \"all\""));
    }
    texts
        .iter()
        .map(|text| {
            let (id, percent) = if let Some((id, value)) = text.split_once(':') {
                let value = value.trim();
                let limit = value.strip_suffix('%').unwrap_or(value);
                let limit = limit
                    .parse::<u8>()
                    .ok()
                    .filter(|&p| p <= 100)
                    .ok_or_else(|| {
                        format!("{KEY}: use a VRAM percentage from 0 to 100, e.g. 0:75%,1:100%")
                    })?;
                (id.trim(), limit)
            } else {
                (text.as_str(), 100)
            };
            Ok((entry(id)?, percent))
        })
        .collect()
}

fn entry(text: &str) -> Result<Entry, String> {
    if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) {
        return text
            .parse()
            .map(Entry::Index)
            .map_err(|_| format!("{KEY}: no GPU has index {text}"));
    }
    let uuid = lowercase_uuid(label_uuid(text));
    if canonical_uuid(&uuid) {
        Ok(Entry::Uuid(uuid))
    } else if uuid.starts_with("GPU-") {
        Ok(Entry::Prefix {
            prefix: uuid,
            given: text.to_owned(),
        })
    } else {
        Err(format!(
            "{KEY} takes all, nvidia-smi indexes such as 0,1, or GPU UUIDs such as \
             GPU-e97ced9a, not {text:?}"
        ))
    }
}

fn resolve_choice(
    entries: &[(Entry, u8)],
    resolve: impl Fn(&Entry) -> Result<String, String>,
) -> Result<GpuChoice, String> {
    let mut limits = BTreeMap::new();
    for (entry, percent) in entries {
        if let Some(previous) = limits.insert(resolve(entry)?, *percent)
            && previous != *percent
        {
            return Err(format!("{KEY}: conflicting VRAM limits for the same GPU"));
        }
    }
    limits.retain(|_, percent| *percent > 0);
    let choice = GpuChoice::budgets(limits);
    choice.validate()?;
    Ok(choice)
}

/// The UUID or UUID prefix `text` names: `text` itself, or the
/// parenthesized part of a label such as `GPU 1 (GPU-f3a81c52…)`, without
/// the ellipsis a shortened UUID ends with.
fn label_uuid(text: &str) -> &str {
    let uuid = text
        .strip_suffix(')')
        .and_then(|label| label.split_once(" ("))
        .filter(|(index, _)| {
            index.strip_prefix("GPU ").is_some_and(|digits| {
                !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
            })
        })
        .map_or(text, |(_, uuid)| uuid);
    uuid.strip_suffix('…')
        .or_else(|| uuid.strip_suffix("..."))
        .unwrap_or(uuid)
}

/// The strings of a TOML array of plain strings after its `[`, such as
/// `"GPU-…", 'GPU-…']`, which is all a list of GPUs needs: UUIDs and
/// indexes hold no commas, quotes or escapes.
fn toml_strings(list: &str) -> Option<Vec<String>> {
    let inner = list.trim_end().strip_suffix(']')?;
    let mut items: Vec<&str> = inner.split(',').map(str::trim).collect();
    // TOML allows a comma after the last item.
    if items.len() > 1 && items.last() == Some(&"") {
        items.pop();
    }
    if items == [""] {
        return Some(Vec::new());
    }
    items
        .into_iter()
        .map(|item| {
            ['"', '\'']
                .into_iter()
                .find_map(|quote| item.strip_prefix(quote)?.strip_suffix(quote))
                .filter(|text| !text.contains(['"', '\'', '\\']))
                .map(str::to_owned)
        })
        .collect()
}

/// The full UUID `entry` names among the listed GPUs, or as given for a
/// full UUID.
fn resolve(entry: &Entry, inventory: &DetectedGpus) -> Result<String, String> {
    match entry {
        Entry::Uuid(uuid) => Ok(uuid.clone()),
        Entry::Index(index) => {
            let Some(details) = &inventory.details else {
                return Err(format!(
                    "{KEY}: could not read the GPU indexes; give UUIDs, or all"
                ));
            };
            if let Some(row) = details.iter().find(|row| row.index == Some(*index)) {
                return Ok(lowercase_uuid(&row.uuid));
            }
            let mut indexes: Vec<u32> = details.iter().filter_map(|row| row.index).collect();
            indexes.sort_unstable();
            let listed: Vec<String> = indexes.iter().map(|index| format!("GPU {index}")).collect();
            Err(format!(
                "{KEY}: no GPU has index {index}; this host lists {}",
                if listed.is_empty() {
                    "no GPU".to_owned()
                } else {
                    join(&listed, "and")
                }
            ))
        }
        Entry::Prefix {
            prefix: wanted,
            given,
        } => {
            let digits = wanted["GPU-".len()..]
                .bytes()
                .filter(u8::is_ascii_hexdigit)
                .count();
            let matches: Vec<&str> = inventory
                .devices
                .iter()
                .map(|device| device.uuid.as_str())
                .filter(|uuid| lowercase_uuid(uuid).starts_with(wanted.as_str()))
                .collect();
            match matches.as_slice() {
                [only] if digits >= 8 => Ok(lowercase_uuid(only)),
                _ => Err(format!(
                    "{KEY}: {given} matches no listed GPU; give its full UUID to choose a GPU \
                     that is not installed now"
                )),
            }
        }
    }
}

/// `GPU 2`, or the UUID form when the index is unknown.
fn short_label(inventory: &DetectedGpus, uuid: &str) -> String {
    let index = inventory
        .details
        .iter()
        .flatten()
        .find(|row| row.uuid.eq_ignore_ascii_case(uuid))
        .and_then(|row| row.index);
    HostFact::gpu_short_label(index, uuid)
}

/// The identifiers are full, validated UUIDs before formatting TOML.
fn toml_value(choice: &GpuChoice) -> String {
    match choice {
        GpuChoice::All | GpuChoice::AllCapped(_) => "\"all\"".into(),
        GpuChoice::Listed(uuids) => {
            let quoted: Vec<_> = uuids.iter().map(|uuid| format!("\"{uuid}\"")).collect();
            format!("[{}]", quoted.join(", "))
        }
        GpuChoice::Budgets(limits) => {
            let pairs: Vec<_> = limits
                .iter()
                .map(|(uuid, percent)| format!("\"{uuid}\" = {percent}"))
                .collect();
            format!("{{ {} }}", pairs.join(", "))
        }
    }
}

/// `A`, `A or B`, `A, B or C`.
fn either(labels: &[String]) -> String {
    join(labels, "or")
}

fn join(labels: &[String], last: &str) -> String {
    match labels {
        [] => String::new(),
        [only] => only.clone(),
        [rest @ .., final_label] => format!("{} {last} {final_label}", rest.join(", ")),
    }
}

#[cfg(test)]
mod tests;
