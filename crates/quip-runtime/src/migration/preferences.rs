use super::{
    ImportInventory, InventoryError, QwenPiSource, SettingsSourceKind, SourceProblem,
    canonical_future, changed_source, import_destination,
};
use crate::{
    RuntimePaths,
    engine::omlx::validate_preferences,
    settings::{ManagedOmlxSettings, Settings, SettingsError},
};
use quip_models::catalog::catalog_entry;
use quip_types::{BUILTIN_TOOL_NAMES, ToolSettings};
use serde::{Deserialize, Serialize};
use std::{
    io,
    num::NonZeroU32,
    path::{Path, PathBuf},
};
use toml_edit::DocumentMut;

#[derive(Debug, thiserror::Error)]
pub enum SettingsImportError {
    #[error(transparent)]
    Inventory(#[from] InventoryError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Settings(#[from] SettingsError),
    #[error("Quip state and config must be outside both qwen-pi source directories")]
    OverlappingSource,
    #[error("choose a Quip model download destination outside the qwen-pi source directories")]
    SourceModelDestination,
    #[error("{0:?} contains malformed settings or invalid preference types")]
    InvalidSettings(SettingsSourceKind),
    #[error("qwen-pi settings specify a model outside the Quip catalog")]
    UnknownModel,
}

/// Reviewed source metadata and names of preferences Quip can apply. Values,
/// prompts, and unrecognized payloads stay private.
#[derive(Serialize)]
pub struct SettingsImportReview {
    pub inventory: ImportInventory,
    pub mapped_fields: Vec<&'static str>,
    pub unmapped_fields: Vec<String>,
}

/// Holds imported values separately from the report so serialization cannot
/// accidentally include a system prompt or editor command.
pub struct QwenPiPreferences {
    qwen: LegacySettings,
    editor: Option<String>,
    /// `tools.default` for a `defaultTools` list that leaves out a built-in
    /// tool. A list that keeps them all maps to no value, so built-in tools
    /// a later Quip adds stay on.
    tools_default: Option<Vec<String>>,
    source_config: PathBuf,
    pub review: SettingsImportReview,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct LegacySettings {
    model: Option<String>,
    instances: Option<NonZeroU32>,
    idle_timeout_seconds: Option<u32>,
    lightpanda: Option<bool>,
    system_prompt: Option<String>,
    skills: LegacySkills,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct LegacySkills {
    codex: Option<bool>,
    claude: Option<bool>,
    additional_dirs: Option<Vec<PathBuf>>,
}

impl QwenPiSource {
    /// Parse the exact settings snapshots reported by inventory before offering
    /// the activation review. Changes during recapture fail closed.
    pub fn review_preferences(
        &self,
        inventory: ImportInventory,
    ) -> Result<QwenPiPreferences, SettingsImportError> {
        let mut qwen = LegacySettings::default();
        let mut editor = None;
        let mut default_tools = None;
        let mut unmapped_fields = Vec::new();
        for reviewed in &inventory.settings {
            let kind = reviewed.kind;
            let bytes = self.capture_settings(reviewed)?;
            let text = std::str::from_utf8(&bytes).map_err(|_| InventoryError::Source {
                path: reviewed.path.clone(),
                problem: SourceProblem::InvalidUtf8,
            })?;
            match kind {
                SettingsSourceKind::QwenPi => {
                    qwen = parse_qwen(text, &mut unmapped_fields)?;
                }
                SettingsSourceKind::Pi => {
                    let value: serde_json::Value = serde_json::from_str(text)
                        .map_err(|_| SettingsImportError::InvalidSettings(kind))?;
                    let fields = value
                        .as_object()
                        .ok_or(SettingsImportError::InvalidSettings(kind))?;
                    if let Some(value) = fields.get("externalEditor")
                        && !value.is_null()
                    {
                        let value = value
                            .as_str()
                            .ok_or(SettingsImportError::InvalidSettings(kind))?;
                        editor = Some(value.to_owned());
                    }
                    if let Some(value) = fields.get("defaultTools") {
                        default_tools = Some(pi_default_tools(value, &mut unmapped_fields));
                    }
                    unmapped_fields.extend(
                        fields
                            .keys()
                            .filter(|name| {
                                !matches!(name.as_str(), "externalEditor" | "defaultTools")
                            })
                            .map(|name| report_name("pi", name)),
                    );
                }
            }
        }
        let mut mapped_fields = qwen.fields();
        if editor.is_some() {
            mapped_fields.push("pi.externalEditor");
        }
        if default_tools.is_some() {
            mapped_fields.push("pi.defaultTools");
        }
        unmapped_fields.sort_unstable();
        unmapped_fields.dedup();
        let source_config = match inventory
            .settings
            .iter()
            .find(|settings| settings.kind == SettingsSourceKind::QwenPi)
        {
            Some(settings) => settings
                .path
                .parent()
                .expect("reviewed settings have a parent directory")
                .to_owned(),
            None => canonical_future(&self.config)?,
        };
        let preferences = QwenPiPreferences {
            qwen,
            editor,
            tools_default: default_tools.flatten(),
            source_config,
            review: SettingsImportReview {
                inventory,
                mapped_fields,
                unmapped_fields,
            },
        };
        preferences.apply_global(&mut Settings::default())?;
        Ok(preferences)
    }
}

impl QwenPiPreferences {
    /// Establish the source exclusion before service or settings writes.
    pub fn destination(&self, paths: &RuntimePaths) -> Result<RuntimePaths, SettingsImportError> {
        let paths = import_destination(paths, &self.review.inventory.runtime, &self.source_config)?
            .ok_or(SettingsImportError::OverlappingSource)?;
        if self.review.inventory.models.iter().any(|model| {
            overlaps(&paths.state, &model.canonical_directory)
                || overlaps(&paths.config, &model.canonical_directory)
        }) {
            return Err(SettingsImportError::OverlappingSource);
        }
        Ok(paths)
    }

    /// Keep downloads out of source locations, including symlinked legacy weights.
    pub fn protect_source_model(&self, path: &Path) -> Result<(), SettingsImportError> {
        let destination = canonical_future(path)?;
        let sources = [
            self.review.inventory.runtime.as_path(),
            self.source_config.as_path(),
        ]
        .into_iter()
        .chain(
            self.review
                .inventory
                .models
                .iter()
                .map(|model| model.canonical_directory.as_path()),
        );
        if sources
            .into_iter()
            .any(|source| overlaps(&destination, source))
        {
            Err(SettingsImportError::SourceModelDestination)
        } else {
            Ok(())
        }
    }

    /// Recheck the reviewed preferences immediately before activation.
    pub fn verify_sources(&self, source: &QwenPiSource) -> Result<(), SettingsImportError> {
        let runtime = &self.review.inventory.runtime;
        if canonical_future(&source.runtime)? != *runtime {
            return Err(changed_source(runtime).into());
        }
        if canonical_future(&source.config)? != self.source_config {
            return Err(changed_source(&self.source_config).into());
        }
        for reviewed in &self.review.inventory.settings {
            source.capture_settings(reviewed)?;
        }
        Ok(())
    }

    pub fn model(&self) -> Option<&str> {
        self.qwen.model.as_deref()
    }

    pub fn idle_timeout_seconds(&self) -> Option<u32> {
        self.qwen.idle_timeout_seconds
    }

    pub fn instances(&self) -> Option<NonZeroU32> {
        self.qwen.instances
    }

    /// Overlay only the reviewed fields. Existing Quip-only settings and
    /// model storage overrides take precedence over source paths.
    pub fn apply_global(&self, settings: &mut Settings) -> Result<(), SettingsImportError> {
        let qwen = &self.qwen;
        if let Some(lightpanda) = qwen.lightpanda {
            settings.lightpanda = lightpanda;
        }
        if let Some(prompt) = &qwen.system_prompt {
            settings.system_prompt.clone_from(prompt);
        }
        if let Some(editor) = &self.editor {
            settings.external_editor = Some(editor.clone());
        }
        if let Some(default) = &self.tools_default {
            settings.tools.default = Some(default.clone());
        }
        if let Some(codex) = qwen.skills.codex {
            settings.skills.codex = codex;
        }
        if let Some(claude) = qwen.skills.claude {
            settings.skills.claude = claude;
        }
        if let Some(directories) = &qwen.skills.additional_dirs {
            settings.skills.additional_dirs.clone_from(directories);
        }
        settings.validate()?;
        Ok(())
    }

    pub fn apply_engine(&self, settings: &mut ManagedOmlxSettings) {
        if let Some(instances) = self.instances() {
            settings.instances = instances;
        }
        if let Some(timeout) = self.qwen.idle_timeout_seconds {
            settings.idle_timeout_seconds = timeout;
        }
    }
}

impl LegacySettings {
    fn fields(&self) -> Vec<&'static str> {
        [
            (self.model.is_some(), "qwen_pi.model"),
            (self.instances.is_some(), "qwen_pi.instances"),
            (
                self.idle_timeout_seconds.is_some(),
                "qwen_pi.idle_timeout_seconds",
            ),
            (self.lightpanda.is_some(), "qwen_pi.lightpanda"),
            (self.system_prompt.is_some(), "qwen_pi.system_prompt"),
            (self.skills.codex.is_some(), "qwen_pi.skills.codex"),
            (self.skills.claude.is_some(), "qwen_pi.skills.claude"),
            (
                self.skills.additional_dirs.is_some(),
                "qwen_pi.skills.additional_dirs",
            ),
        ]
        .into_iter()
        .filter_map(|(present, name)| present.then_some(name))
        .collect()
    }
}

fn parse_qwen(
    text: &str,
    unmapped: &mut Vec<String>,
) -> Result<LegacySettings, SettingsImportError> {
    let invalid = || SettingsImportError::InvalidSettings(SettingsSourceKind::QwenPi);
    let document: DocumentMut = text.parse().map_err(|_| invalid())?;
    let mut values: LegacySettings = toml_edit::de::from_str(text).map_err(|_| invalid())?;
    if values
        .model
        .as_deref()
        .is_some_and(|id| catalog_entry(id).is_none())
    {
        return Err(SettingsImportError::UnknownModel);
    }
    let defaults = ManagedOmlxSettings::new(PathBuf::new());
    validate_preferences(
        values.instances.unwrap_or(defaults.instances),
        values
            .idle_timeout_seconds
            .unwrap_or(defaults.idle_timeout_seconds),
    )
    .map_err(SettingsError::from)?;
    if let Some(directories) = &mut values.skills.additional_dirs {
        for directory in directories {
            if directory == Path::new("~") {
                *directory = PathBuf::from("~/");
            }
        }
    }
    for (name, item) in document.iter() {
        match name {
            "model" | "instances" | "idle_timeout_seconds" | "lightpanda" | "system_prompt" => {}
            "skills" => {
                for (name, _) in item.as_table_like().ok_or_else(invalid)?.iter() {
                    if !matches!(name, "codex" | "claude" | "additional_dirs") {
                        unmapped.push(report_name("qwen_pi.skills", name));
                    }
                }
            }
            _ => unmapped.push(report_name("qwen_pi", name)),
        }
    }
    Ok(values)
}

/// The `tools.default` for a Pi `defaultTools` value, read as Pi's
/// `getDefaultTools` reads it: a value that is not a list, `null` included,
/// is an empty list, and entries that are not text are skipped. Names in it
/// other than built-in tools are reported in `unmapped`.
fn pi_default_tools(value: &serde_json::Value, unmapped: &mut Vec<String>) -> Option<Vec<String>> {
    let entries: Vec<String> = value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.as_str().map(str::to_owned))
        .collect();
    unmapped.extend(
        entries
            .iter()
            .map(|entry| {
                entry
                    .strip_prefix('+')
                    .or_else(|| entry.strip_prefix('-'))
                    .unwrap_or(entry)
            })
            .filter(|name| !name.is_empty() && !BUILTIN_TOOL_NAMES.contains(name))
            .map(|name| report_name("pi.defaultTools", name)),
    );
    built_in_default(entries)
}

/// The `tools.default` that keeps the built-in tools a `defaultTools`
/// list enables, or `None` when it enables all of them. A list of only
/// `+name` and `-name` entries keeps those that name a built-in tool, as
/// they are, so built-in tools a later Quip adds stay on; any other list
/// becomes the built-in tools it resolves to. Other names in it are agent,
/// MCP or extension tools, which Quip enables whatever `tools.default` says.
fn built_in_default(entries: Vec<String>) -> Option<Vec<String>> {
    let settings = ToolSettings {
        default: Some(entries),
        exclude: Vec::new(),
    };
    let mut built_in: Vec<String> = Vec::new();
    for name in settings.default_tools() {
        if BUILTIN_TOOL_NAMES.contains(&name.as_str()) && !built_in.contains(&name) {
            built_in.push(name);
        }
    }
    if built_in.len() == BUILTIN_TOOL_NAMES.len() {
        return None;
    }
    let entries = settings.default.unwrap_or_default();
    if !entries.is_empty()
        && entries
            .iter()
            .all(|entry| entry.starts_with('+') || entry.starts_with('-'))
    {
        // Modifiers of other names add or remove no built-in tool, so the
        // rest resolve to the same built-in tools.
        let modifiers = ToolSettings {
            default: Some(
                entries
                    .into_iter()
                    .filter(|entry| BUILTIN_TOOL_NAMES.contains(&&entry[1..]))
                    .collect(),
            ),
            exclude: Vec::new(),
        };
        if modifiers.validate().is_ok() {
            return modifiers.default;
        }
    }
    Some(built_in)
}

fn report_name(section: &str, name: &str) -> String {
    if name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_$-".contains(&byte))
    {
        format!("{section}.{name}")
    } else {
        format!("{section}.<nonstandard field name>")
    }
}

fn overlaps(first: &Path, second: &Path) -> bool {
    first.starts_with(second) || second.starts_with(first)
}
