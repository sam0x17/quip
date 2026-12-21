//! Which of the eligible GPUs managed llama.cpp may use: the `[capacity]
//! gpus` setting.
//!
//! The file holds either nothing, which means every eligible GPU, a list
//! of NVIDIA GPU UUIDs or a table of VRAM percentages by UUID. Validation is static, because the file cannot see
//! the host: the writers, `/settings` and `quip settings set`, add the check
//! that a choice keeps at least one present, eligible GPU. Every message
//! names the key and never the value.

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::IgnoredAny};
use std::collections::BTreeMap;

/// At most this many GPUs can be listed.
pub const MAX_CHOSEN_GPUS: usize = 16;

const NOT_A_LIST: &str = "capacity.gpus must be \"all\" or a list of GPU UUIDs";
const PERCENT: &str = "capacity.gpus percentages must be whole numbers from 0 to 100";
const EMPTY: &str = "capacity.gpus must name at least one GPU, or be \"all\"";
const NOT_A_UUID: &str = "capacity.gpus entries must be NVIDIA GPU UUIDs such as \
                          GPU-xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx";
const REPEATED: &str = "capacity.gpus lists a GPU more than once";
const TOO_MANY: &str = "capacity.gpus lists more than 16 GPUs";

/// Which of the eligible GPUs managed llama.cpp may use.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum GpuChoice {
    /// Every eligible GPU, including one added later. The settings file
    /// leaves it out, and also reads the string `"all"` as it.
    #[default]
    All,
    /// Only the GPUs with these UUIDs, which need not be listed now.
    Listed(Vec<String>),
    /// An explicit set with a maximum share of total VRAM per card.
    /// A missing or zero entry makes that device unavailable to Quip.
    Budgets(BTreeMap<String, u8>),
    /// A runtime ceiling on every eligible device, including later additions.
    /// Persist the reserve separately, never as an invented device list.
    #[doc(hidden)]
    AllCapped(u8),
}

impl GpuChoice {
    /// Apply the global reserve after per-device opt-outs and limits.
    pub fn with_reserve(&self, reserve: u8) -> Self {
        if reserve == 0 {
            return self.clone();
        }
        let ceiling = 100u8.saturating_sub(reserve);
        match self {
            Self::All => Self::AllCapped(ceiling),
            Self::AllCapped(limit) => Self::AllCapped((*limit).min(ceiling)),
            Self::Listed(ids) => {
                Self::Budgets(ids.iter().map(|id| (lowercase_uuid(id), ceiling)).collect())
            }
            Self::Budgets(limits) => Self::Budgets(
                limits
                    .iter()
                    .map(|(id, limit)| (id.clone(), (*limit).min(ceiling)))
                    .collect(),
            ),
        }
    }

    /// A list as the writers store it: each UUID in lowercase, sorted, each
    /// once.
    pub fn listed<Uuid: AsRef<str>>(uuids: impl IntoIterator<Item = Uuid>) -> Self {
        let mut uuids: Vec<String> = uuids
            .into_iter()
            .map(|uuid| lowercase_uuid(uuid.as_ref()))
            .collect();
        uuids.sort();
        uuids.dedup();
        Self::Listed(uuids)
    }

    /// Build the explicit selection saved by the settings editors.
    /// Preserve the list form when every selected GPU is unrestricted.
    pub fn budgets(limits: BTreeMap<String, u8>) -> Self {
        let limits: BTreeMap<_, _> = limits
            .into_iter()
            .filter(|(_, percent)| *percent > 0)
            .map(|(id, percent)| (lowercase_uuid(&id), percent))
            .collect();
        if limits.values().all(|percent| *percent == 100) {
            Self::Listed(limits.into_keys().collect())
        } else {
            Self::Budgets(limits)
        }
    }

    /// Whether the choice includes the GPU with `uuid`. UUIDs compare
    /// without regard to case.
    pub fn includes(&self, uuid: &str) -> bool {
        self.percent(uuid) > 0
    }

    pub(crate) fn has_limits(&self) -> bool {
        matches!(self, Self::AllCapped(_))
            || matches!(self, Self::Budgets(limits) if limits.values().any(|value| (1..100).contains(value)))
    }

    /// A two-card selection with one unrestricted and one capped GPU.
    /// Older settings may also list disabled devices at zero percent.
    pub(crate) fn has_capped_peer(&self, unrestricted: &str) -> bool {
        self.percent(unrestricted) == 100
            && self.has_limits()
            && self.chosen().is_some_and(|ids| ids.len() == 2)
    }

    /// Maximum share of physical memory, independent of current free VRAM.
    pub fn percent(&self, uuid: &str) -> u8 {
        match self {
            Self::All => 100,
            Self::AllCapped(limit) => *limit,
            Self::Listed(uuids) if uuids.iter().any(|id| id.eq_ignore_ascii_case(uuid)) => 100,
            Self::Listed(_) => 0,
            Self::Budgets(limits) => limits.get(&lowercase_uuid(uuid)).copied().unwrap_or(0),
        }
    }

    /// A finite limit in MiB. Never round up to the next MiB. A missing
    /// total on a capped device cannot authorize a load.
    pub fn limit_mib(&self, uuid: &str, total_mib: Option<u64>) -> Option<u64> {
        match self.percent(uuid) {
            100 => None,
            percent => Some(
                (u128::from(total_mib.unwrap_or(0)) * u128::from(percent.min(100)) / 100) as u64,
            ),
        }
    }

    /// UUIDs the user selected explicitly. None follows all eligible cards.
    pub fn chosen(&self) -> Option<Vec<&str>> {
        match self {
            Self::All | Self::AllCapped(_) => None,
            Self::Listed(ids) => Some(ids.iter().map(String::as_str).collect()),
            Self::Budgets(limits) => Some(
                limits
                    .iter()
                    .filter(|(_, value)| **value > 0)
                    .map(|(id, _)| id.as_str())
                    .collect(),
            ),
        }
    }

    /// Pin a replacement to the same physical devices and limits as the
    /// previous generation, even when a different edit is pending.
    pub(crate) fn restricted_to(&self, used: &[String]) -> Self {
        if matches!(self, Self::Budgets(_) | Self::AllCapped(_)) {
            Self::Budgets(
                used.iter()
                    .map(|id| (lowercase_uuid(id), self.percent(id)))
                    .collect(),
            )
        } else {
            Self::listed(used)
        }
    }

    /// Every eligible GPU: the default, which files leave out.
    pub fn is_all(&self) -> bool {
        matches!(self, Self::All | Self::AllCapped(_))
    }

    /// Why the file cannot hold this choice: an empty list, more than
    /// [`MAX_CHOSEN_GPUS`] entries, an entry that is not a GPU UUID in
    /// lowercase, or one listed twice.
    pub fn validate(&self) -> Result<(), &'static str> {
        let uuids = match self {
            Self::All | Self::AllCapped(1..=99) => return Ok(()),
            Self::AllCapped(_) => return Err(PERCENT),
            Self::Listed(ids) => ids,
            Self::Budgets(limits) => {
                if limits.len() > MAX_CHOSEN_GPUS {
                    return Err(TOO_MANY);
                }
                if limits.keys().any(|id| !canonical_uuid(id)) {
                    return Err(NOT_A_UUID);
                }
                if limits.values().any(|value| *value > 100) {
                    return Err(PERCENT);
                }
                return if limits.values().any(|value| *value > 0) {
                    Ok(())
                } else {
                    Err(EMPTY)
                };
            }
        };
        if uuids.is_empty() {
            return Err(EMPTY);
        }
        if uuids.len() > MAX_CHOSEN_GPUS {
            return Err(TOO_MANY);
        }
        if !uuids.iter().all(|uuid| canonical_uuid(uuid)) {
            return Err(NOT_A_UUID);
        }
        let mut sorted: Vec<&str> = uuids.iter().map(String::as_str).collect();
        sorted.sort_unstable();
        if sorted.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(REPEATED);
        }
        Ok(())
    }
}

/// `uuid` with its hexadecimal digits in lowercase and its `GPU-` prefix
/// kept, as the writers store it and the GPU-set digest hashes it.
pub fn lowercase_uuid(uuid: &str) -> String {
    match uuid.get(..4) {
        Some(prefix) if prefix.eq_ignore_ascii_case("GPU-") => {
            format!("GPU-{}", uuid[4..].to_ascii_lowercase())
        }
        _ => uuid.to_ascii_lowercase(),
    }
}

/// Join driver samples to daemon budgets without exposing full hardware
/// identifiers in the status output. Labels and indexes are not unique.
pub fn gpu_status_id(uuid: &str) -> String {
    crate::capacity::digest(&["gpu-status-v1", &lowercase_uuid(uuid)])
}

/// The text of a refusal [`GpuChoice`]'s deserializer reported, so a
/// settings reader can show it: these name only the key, never the value.
pub(crate) fn refusal(message: &str) -> Option<&'static str> {
    [NOT_A_LIST, EMPTY, NOT_A_UUID, REPEATED, TOO_MANY, PERCENT]
        .into_iter()
        .find(|known| *known == message)
}

/// `GPU-` and a UUID in the 8-4-4-4-12 form with lowercase hexadecimal
/// digits, as `nvidia-smi` prints them.
pub fn canonical_uuid(uuid: &str) -> bool {
    uuid.strip_prefix("GPU-").is_some_and(|value| {
        value.len() == 36
            && value
                .bytes()
                .enumerate()
                .all(|(position, byte)| match position {
                    8 | 13 | 18 | 23 => byte == b'-',
                    _ => byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte),
                })
    })
}

impl Serialize for GpuChoice {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::All => serializer.serialize_str("all"),
            Self::AllCapped(_) => Err(serde::ser::Error::custom(
                "the effective GPU reserve is not a saved device selection",
            )),
            Self::Listed(uuids) => uuids.serialize(serializer),
            Self::Budgets(limits) => limits.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for GpuChoice {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Text(String),
            List(Vec<String>),
            Limits(BTreeMap<String, i64>),
            Other(IgnoredAny),
        }
        let choice = match Raw::deserialize(deserializer)? {
            Raw::Text(text) if text == "all" => Self::All,
            Raw::List(uuids) => Self::Listed(uuids),
            Raw::Limits(limits) => Self::Budgets(
                limits
                    .into_iter()
                    .map(|(uuid, value)| {
                        u8::try_from(value)
                            .map(|value| (uuid, value))
                            .map_err(|_| serde::de::Error::custom(PERCENT))
                    })
                    .collect::<Result<_, D::Error>>()?,
            ),
            Raw::Text(_) | Raw::Other(_) => return Err(serde::de::Error::custom(NOT_A_LIST)),
        };
        choice.validate().map_err(serde::de::Error::custom)?;
        Ok(choice)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: &str = "GPU-e97ced9a-8975-3c69-2ee4-b5506c58b591";
    const SECOND: &str = "GPU-f3a81c52-1d2e-4f7a-9c11-2e5d6f708192";

    #[derive(Debug, Deserialize, Serialize, PartialEq)]
    struct Table {
        #[serde(default, skip_serializing_if = "GpuChoice::is_all")]
        gpus: GpuChoice,
    }

    fn read(document: &str) -> Result<GpuChoice, String> {
        toml_edit::de::from_str::<Table>(document)
            .map(|table| table.gpus)
            .map_err(|error| error.message().to_owned())
    }

    #[test]
    fn the_choice_reads_all_or_a_list_and_writes_nothing_for_all() {
        assert_eq!(read(""), Ok(GpuChoice::All));
        assert_eq!(read("gpus = \"all\""), Ok(GpuChoice::All));
        assert_eq!(
            read(&format!("gpus = [\"{SECOND}\", \"{FIRST}\"]")),
            Ok(GpuChoice::Listed(vec![SECOND.into(), FIRST.into()]))
        );
        let all = toml_edit::ser::to_string(&Table {
            gpus: GpuChoice::All,
        })
        .unwrap();
        assert_eq!(all, "");
        let listed = toml_edit::ser::to_string(&Table {
            gpus: GpuChoice::listed([SECOND, FIRST]),
        })
        .unwrap();
        assert_eq!(listed, format!("gpus = [\"{FIRST}\", \"{SECOND}\"]\n"));
    }

    #[test]
    fn linux_os_reserve_caps_each_gpu_and_preserves_tighter_choices() {
        let all = GpuChoice::All.with_reserve(25);
        assert_eq!(all.chosen(), None);
        assert_eq!(all.limit_mib(FIRST, Some(24_001)), Some(18_000));
        assert_eq!(all.limit_mib(SECOND, Some(48_000)), Some(36_000));
        assert_eq!(all.limit_mib(SECOND, None), Some(0));
        assert!(all.has_limits());
        let pinned = all.restricted_to(&[FIRST.into()]);
        assert_eq!(pinned.percent(FIRST), 75);
        assert_eq!(pinned.percent(SECOND), 0);
        let chosen = GpuChoice::budgets([(FIRST.into(), 90), (SECOND.into(), 50)].into());
        assert_eq!(chosen.with_reserve(0), chosen);
        let reduced = chosen.with_reserve(30);
        assert_eq!(reduced.percent(FIRST), 70);
        assert_eq!(reduced.percent(SECOND), 50);
        assert_eq!(chosen.percent(FIRST), 90);
        assert_eq!(
            GpuChoice::listed([FIRST]).with_reserve(1).percent(SECOND),
            0
        );
    }

    #[test]
    fn memory_limits_follow_the_device_and_round_down() {
        let choice = read(&format!("gpus = {{ {FIRST} = 75, {SECOND} = 0 }}")).unwrap();
        assert_eq!(choice.chosen(), Some(vec![FIRST]));
        assert_eq!(choice.percent(&FIRST.to_uppercase()), 75);
        assert_eq!(choice.limit_mib(FIRST, Some(24_567)), Some(18_425));
        assert_eq!(choice.limit_mib(FIRST, None), Some(0));
        assert_eq!(choice.limit_mib(SECOND, Some(24_576)), Some(0));
        assert_eq!(GpuChoice::All.limit_mib(FIRST, None), None);
        let pinned = choice.restricted_to(&[FIRST.to_uppercase()]);
        assert_eq!(pinned.percent(FIRST), 75);
        assert!(!pinned.includes(SECOND));
        let written = toml_edit::ser::to_string(&Table {
            gpus: choice.clone(),
        })
        .unwrap();
        assert_eq!(read(&written), Ok(choice));
        for value in [-1, 101, 256] {
            assert_eq!(
                read(&format!("gpus = {{ {FIRST} = {value} }}")),
                Err(PERCENT.into())
            );
        }
        assert_eq!(
            read(&format!("gpus = {{ {FIRST} = 0 }}")),
            Err(EMPTY.into())
        );
    }

    #[test]
    fn every_refusal_names_the_key_and_not_the_value() {
        let many: Vec<String> = (0..17)
            .map(|index| format!("\"GPU-{index:08x}-0000-0000-0000-000000000000\""))
            .collect();
        let cases = [
            ("gpus = \"every\"", NOT_A_LIST),
            ("gpus = 2", NOT_A_LIST),
            ("gpus = [1, 2]", NOT_A_LIST),
            ("gpus = { first = true }", NOT_A_LIST),
            ("gpus = []", EMPTY),
            ("gpus = [\"0\"]", NOT_A_UUID),
            (
                "gpus = [\"GPU-E97CED9A-8975-3C69-2EE4-B5506C58B591\"]",
                NOT_A_UUID,
            ),
            ("gpus = [\"GPU-e97ced9a\"]", NOT_A_UUID),
            (&format!("gpus = [\"{FIRST}\", \"{FIRST}\"]"), REPEATED),
            (&format!("gpus = [{}]", many.join(", ")), TOO_MANY),
        ];
        for (document, expected) in cases {
            let message = read(document).unwrap_err();
            assert_eq!(message, expected, "{document}");
            assert_eq!(refusal(&message), Some(expected));
            assert!(message.starts_with("capacity.gpus "), "{message}");
        }
        assert_eq!(refusal("invalid type: integer `2`"), None);
        // Sixteen GPUs are allowed.
        assert_eq!(
            read(&format!("gpus = [{}]", many[..16].join(", "))).map(|choice| match choice {
                GpuChoice::Listed(uuids) => uuids.len(),
                GpuChoice::All | GpuChoice::AllCapped(_) => 0,
                GpuChoice::Budgets(limits) => limits.len(),
            }),
            Ok(16)
        );
    }

    #[test]
    fn writers_store_lowercase_sorted_uuids_and_the_choice_matches_any_case() {
        let choice = GpuChoice::listed([SECOND.to_uppercase(), FIRST.into(), SECOND.into()]);
        assert_eq!(choice, GpuChoice::Listed(vec![FIRST.into(), SECOND.into()]));
        assert_eq!(choice.validate(), Ok(()));
        assert!(choice.includes(&FIRST.to_uppercase()));
        assert!(!choice.includes("GPU-00000000-0000-0000-0000-000000000000"));
        assert!(GpuChoice::All.includes(FIRST));
        assert!(canonical_uuid(FIRST));
        assert!(!canonical_uuid("GPU-e97ced9a-8975-3c69-2ee4-b5506c58b59"));
        assert!(!canonical_uuid("gpu-e97ced9a-8975-3c69-2ee4-b5506c58b591"));
    }
}
