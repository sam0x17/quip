//! Which of the eligible GPUs managed llama.cpp may use: the `[capacity]
//! gpus` setting.
//!
//! The file holds either nothing, which means every eligible GPU, or a list
//! of NVIDIA GPU UUIDs. Validation is static, because the file cannot see
//! the host: the writers, `/settings` and `quip settings set`, add the check
//! that a choice keeps at least one present, eligible GPU. Every message
//! names the key and never the value.

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::IgnoredAny};

/// At most this many GPUs can be listed.
pub const MAX_CHOSEN_GPUS: usize = 16;

const NOT_A_LIST: &str = "capacity.gpus must be \"all\" or a list of GPU UUIDs";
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
}

impl GpuChoice {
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

    /// Whether the choice includes the GPU with `uuid`. UUIDs compare
    /// without regard to case.
    pub fn includes(&self, uuid: &str) -> bool {
        match self {
            Self::All => true,
            Self::Listed(uuids) => uuids.iter().any(|listed| listed.eq_ignore_ascii_case(uuid)),
        }
    }

    /// Every eligible GPU: the default, which files leave out.
    pub fn is_all(&self) -> bool {
        *self == Self::All
    }

    /// Why the file cannot hold this choice: an empty list, more than
    /// [`MAX_CHOSEN_GPUS`] entries, an entry that is not a GPU UUID in
    /// lowercase, or one listed twice.
    pub fn validate(&self) -> Result<(), &'static str> {
        let Self::Listed(uuids) = self else {
            return Ok(());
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

/// The text of a refusal [`GpuChoice`]'s deserializer reported, so a
/// settings reader can show it: these name only the key, never the value.
pub(crate) fn refusal(message: &str) -> Option<&'static str> {
    [NOT_A_LIST, EMPTY, NOT_A_UUID, REPEATED, TOO_MANY]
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
            Self::Listed(uuids) => uuids.serialize(serializer),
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
            Other(IgnoredAny),
        }
        let choice = match Raw::deserialize(deserializer)? {
            Raw::Text(text) if text == "all" => Self::All,
            Raw::List(uuids) => Self::Listed(uuids),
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
                GpuChoice::All => 0,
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
