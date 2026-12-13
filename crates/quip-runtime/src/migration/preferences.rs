use super::{
    ImportInventory, InventoryError, LegacySource, SettingsSourceKind, SourceProblem,
    canonical_future, changed_source, import_destination,
};
use crate::{
    RuntimePaths,
    engine::omlx::validate_preferences,
    settings::{ManagedOmlxSettings, RetrySettings, Settings, SettingsError},
};
use quip_models::catalog::{MODEL_CATALOG, catalog_entry};
use quip_types::{
    AutoBool, BUILTIN_TOOL_NAMES, DoubleEscapeAction, ImageProtocolPreference,
    MAX_CONTEXT_OVERRIDE_TOKENS, QueueMode, QuietStartup, TerminalPreferences, ThinkingLevel,
    ToolSettings, TreeFilterMode, TuiMode, UiPreferences,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, btree_map::Entry},
    io,
    num::NonZeroU32,
    ops::RangeInclusive,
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
    #[error("Quip state and config must be outside both directories of your previous setup")]
    OverlappingSource,
    #[error(
        "choose a Quip model download destination outside the directories of your previous setup"
    )]
    SourceModelDestination,
    #[error("{} contains malformed settings or invalid preference types", .0.file_name())]
    InvalidSettings(SettingsSourceKind),
    /// An agent `settings.json` value of the wrong JSON type, named as the
    /// review names it, such as `agent.tuiMode`.
    #[error("settings.json: {0} has the wrong JSON type")]
    WrongJsonType(String),
    #[error("the settings of your previous setup specify a model outside the Quip catalog")]
    UnknownModel,
}

/// Reviewed source metadata and names of preferences Quip can apply. Values,
/// prompts, and unrecognized payloads stay private, and so do the provider
/// and model names of the per-model levels in `settings.json`, except Quip's own models. An
/// unmapped agent value that Quip cannot take is named with the reason, such as
/// `agent.editorPaddingX (out of range)`.
#[derive(Serialize)]
pub struct SettingsImportReview {
    pub inventory: ImportInventory,
    pub mapped_fields: Vec<String>,
    pub unmapped_fields: Vec<String>,
}

/// Holds imported values separately from the report so serialization cannot
/// accidentally include a system prompt or editor command.
pub struct LegacyPreferences {
    qwen: LegacySettings,
    agent: AgentPreferences,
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

impl LegacySource {
    /// Parse the exact settings snapshots reported by inventory before offering
    /// the activation review. Changes during recapture fail closed.
    pub fn review_preferences(
        &self,
        inventory: ImportInventory,
    ) -> Result<LegacyPreferences, SettingsImportError> {
        let mut qwen = LegacySettings::default();
        let mut agent = AgentPreferences::default();
        let mut agent_fields = Vec::new();
        let mut unmapped_fields = Vec::new();
        for reviewed in &inventory.settings {
            let kind = reviewed.kind;
            let bytes = self.capture_settings(reviewed)?;
            let text = std::str::from_utf8(&bytes).map_err(|_| InventoryError::Source {
                path: reviewed.kind.shown_path().into(),
                problem: SourceProblem::InvalidUtf8,
            })?;
            match kind {
                SettingsSourceKind::Launcher => {
                    qwen = parse_qwen(text, &mut unmapped_fields)?;
                }
                SettingsSourceKind::Agent => {
                    let value: serde_json::Value = serde_json::from_str(text)
                        .map_err(|_| SettingsImportError::InvalidSettings(kind))?;
                    let fields = value
                        .as_object()
                        .ok_or(SettingsImportError::InvalidSettings(kind))?;
                    agent =
                        AgentPreferences::read(fields, &mut agent_fields, &mut unmapped_fields)?;
                }
            }
        }
        agent_fields.sort_unstable();
        let mapped_fields = qwen
            .fields()
            .into_iter()
            .map(str::to_owned)
            .chain(agent_fields)
            .collect();
        unmapped_fields.sort_unstable();
        unmapped_fields.dedup();
        let source_config = match inventory
            .settings
            .iter()
            .find(|settings| settings.kind == SettingsSourceKind::Launcher)
        {
            Some(settings) => settings
                .path
                .parent()
                .expect("reviewed settings have a parent directory")
                .to_owned(),
            None => canonical_future(&self.config)?,
        };
        let preferences = LegacyPreferences {
            qwen,
            agent,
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

impl LegacyPreferences {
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
    pub fn verify_sources(&self, source: &LegacySource) -> Result<(), SettingsImportError> {
        let runtime = &self.review.inventory.runtime;
        if canonical_future(&source.runtime)? != *runtime {
            return Err(source.relabel(changed_source(runtime)).into());
        }
        if canonical_future(&source.config)? != self.source_config {
            return Err(source.relabel(changed_source(&self.source_config)).into());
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
        self.agent.apply(settings);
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
            settings.instances = Some(instances);
        }
        if let Some(timeout) = self.qwen.idle_timeout_seconds {
            settings.idle_timeout_seconds = timeout;
        }
    }
}

impl LegacySettings {
    fn fields(&self) -> Vec<&'static str> {
        [
            (self.model.is_some(), "launcher.model"),
            (self.instances.is_some(), "launcher.instances"),
            (
                self.idle_timeout_seconds.is_some(),
                "launcher.idle_timeout_seconds",
            ),
            (self.lightpanda.is_some(), "launcher.lightpanda"),
            (self.system_prompt.is_some(), "launcher.system_prompt"),
            (self.skills.codex.is_some(), "launcher.skills.codex"),
            (self.skills.claude.is_some(), "launcher.skills.claude"),
            (
                self.skills.additional_dirs.is_some(),
                "launcher.skills.additional_dirs",
            ),
        ]
        .into_iter()
        .filter_map(|(present, name)| present.then_some(name))
        .collect()
    }
}

/// The agent `settings.json` values the review mapped. [`AgentPreferences::apply`]
/// lays each one over Quip's settings; a value the file leaves out, or
/// one the review reported unmapped, keeps Quip's own. The one exception is
/// a saved retry delay that cannot hold with an imported one (see
/// [`RetryImport::over`]).
#[derive(Default)]
struct AgentPreferences {
    external_editor: Option<String>,
    thinking_default: Option<ThinkingLevel>,
    thinking_models: BTreeMap<String, String>,
    auto_compaction: Option<bool>,
    reserve_tokens: Option<u64>,
    keep_recent_tokens: Option<u64>,
    hide_thinking: Option<bool>,
    quiet_startup: Option<QuietStartup>,
    double_escape_action: Option<DoubleEscapeAction>,
    tree_filter_mode: Option<TreeFilterMode>,
    editor_padding_x: Option<u8>,
    autocomplete_max_visible: Option<u8>,
    tui_mode: Option<TuiMode>,
    auto_resize: Option<bool>,
    block_images: Option<bool>,
    steering: Option<QueueMode>,
    follow_up: Option<QueueMode>,
    skill_commands: Option<bool>,
    copy_on_select: Option<bool>,
    show_images: Option<bool>,
    image_width_cells: Option<u16>,
    image_protocol: Option<ImageProtocolPreference>,
    hyperlinks: Option<AutoBool>,
    true_color: Option<AutoBool>,
    /// `tools.default` for a `defaultTools` list that leaves out a built-in
    /// tool. A list that keeps them all maps to no value, so built-in tools
    /// a later Quip adds stay on.
    tools_default: Option<Vec<String>>,
    retry: RetryImport,
}

/// The agent's `retry` values that map to `[retry]`. The review checks them
/// as one table, Quip's defaults with these values laid over them, and maps
/// them only when Quip accepts the whole table, so absent values count as
/// Quip's defaults, not the agent's own. Applying them lays them over the
/// saved `[retry]` instead (see [`RetryImport::over`]).
#[derive(Default)]
struct RetryImport {
    enabled: Option<bool>,
    max_retries: Option<u64>,
    base_delay_ms: Option<u64>,
    max_delay_ms: Option<u64>,
    /// A count or delay that is not a whole number, such as `-1` or `1.5`.
    invalid: bool,
}

/// The review names of the `retry` values that map to `[retry]`.
const RETRY_FIELDS: [&str; 4] = [
    "agent.retry.baseDelayMs",
    "agent.retry.enabled",
    "agent.retry.maxAgentDelayMs",
    "agent.retry.maxRetries",
];

impl RetryImport {
    /// `[retry]` as the values give it, or `None` when they give no value
    /// or Quip cannot take the table they give.
    fn table(&self) -> Option<RetrySettings> {
        let given = self.enabled.is_some()
            || self.max_retries.is_some()
            || self.base_delay_ms.is_some()
            || self.max_delay_ms.is_some();
        if !given || self.invalid {
            return None;
        }
        let defaults = RetrySettings::default();
        let table = RetrySettings {
            enabled: self.enabled.unwrap_or(defaults.enabled),
            max_retries: match self.max_retries {
                Some(count) => u32::try_from(count).ok()?,
                None => defaults.max_retries,
            },
            base_delay_ms: self.base_delay_ms.unwrap_or(defaults.base_delay_ms),
            max_delay_ms: self.max_delay_ms.unwrap_or(defaults.max_delay_ms),
        };
        table.validate().is_ok().then_some(table)
    }

    /// `saved` with the values laid over it, or `None` when [`Self::table`]
    /// is `None`. A value the file leaves out keeps the saved one, except a
    /// saved delay that cannot hold with a given one, such as a saved
    /// 1-second cap under a given 2-second first delay. Both delays then
    /// come from [`Self::table`], the given one and Quip's default for the
    /// other, as the review checked them, so every mapped value applies and
    /// nothing is clamped.
    fn over(&self, saved: &RetrySettings) -> Option<RetrySettings> {
        let reviewed = self.table()?;
        let mut table = *saved;
        if self.enabled.is_some() {
            table.enabled = reviewed.enabled;
        }
        if self.max_retries.is_some() {
            table.max_retries = reviewed.max_retries;
        }
        if self.base_delay_ms.is_some() {
            table.base_delay_ms = reviewed.base_delay_ms;
        }
        if self.max_delay_ms.is_some() {
            table.max_delay_ms = reviewed.max_delay_ms;
        }
        if table.validate().is_err() {
            table.base_delay_ms = reviewed.base_delay_ms;
            table.max_delay_ms = reviewed.max_delay_ms;
        }
        Some(table)
    }
}

/// An agent value of the wrong JSON type, such as a string for
/// `editorPaddingX`. The source is malformed, so the import stops with
/// [`SettingsImportError::WrongJsonType`] naming the key, as it stops for a
/// source that is not JSON.
struct WrongType;

/// What the import does with one agent value of the right type.
enum Mapping {
    /// Quip applies it.
    Mapped,
    /// Quip keeps its own setting, for this reason. Nothing is clamped.
    Unmapped(&'static str),
    /// Quip applies it, except the entries named here, which the review
    /// reports unmapped.
    MappedExcept(Vec<String>),
}

/// A number outside the range Quip accepts, or a name Quip does not know.
const OUT_OF_RANGE: &str = "out of range";
/// A `modelThinkingLevels` key whose model is not in Quip's catalog.
const NOT_A_QUIP_MODEL: &str = "not a Quip model";
/// A second `modelThinkingLevels` level for a model that already has one.
const CONFLICTING_LEVEL: &str = "conflicting level";
/// A `compaction` budget equal to the earlier install's bundled one, for which Quip
/// keeps its own budget.
const LEGACY_DEFAULT: &str = "previous setup's default";

/// The earlier install's bundled `compaction` budgets. They equal Quip's automatic
/// reserve and recent tail at its 1,048,576-token context, so the import
/// leaves the automatic budgets, or a budget saved in Quip, in place for
/// them and a stock install keeps sizing them from the backend's capacity.
const LEGACY_RESERVE_TOKENS: u64 = 65_536;
const LEGACY_KEEP_RECENT_TOKENS: u64 = 16_384;

/// Reads one agent value given its key into the imported preferences.
type AgentReader = fn(&str, &Value, &mut AgentPreferences) -> Result<Mapping, WrongType>;

/// The agent `settings.json` keys Quip imports and how each one is read. A key
/// inside an object is `object.key`, at any depth, such as
/// `retry.provider.maxRetries`, and `object.*` reads every entry of a map.
/// Every other key is reported unmapped. Imports of later settings add their
/// rows here.
const AGENT_SETTINGS: &[(&str, AgentReader)] = &[
    ("externalEditor", |_, value, agent| {
        agent.external_editor = Some(text(value)?.to_owned());
        Ok(Mapping::Mapped)
    }),
    ("defaultThinkingLevel", |_, value, agent| {
        named(value, &mut agent.thinking_default)
    }),
    ("modelThinkingLevels.*", model_thinking_level),
    ("compaction.enabled", |_, value, agent| {
        flag(value, &mut agent.auto_compaction)
    }),
    ("compaction.reserveTokens", |_, value, agent| {
        tokens(value, LEGACY_RESERVE_TOKENS, &mut agent.reserve_tokens)
    }),
    ("compaction.keepRecentTokens", |_, value, agent| {
        tokens(
            value,
            LEGACY_KEEP_RECENT_TOKENS,
            &mut agent.keep_recent_tokens,
        )
    }),
    ("hideThinkingBlock", |_, value, agent| {
        flag(value, &mut agent.hide_thinking)
    }),
    ("quietStartup", |_, value, agent| {
        if value.is_boolean() || value.is_string() {
            Ok(decode(value, &mut agent.quiet_startup))
        } else {
            Err(WrongType)
        }
    }),
    ("doubleEscapeAction", |_, value, agent| {
        named(value, &mut agent.double_escape_action)
    }),
    ("treeFilterMode", |_, value, agent| {
        named(value, &mut agent.tree_filter_mode)
    }),
    ("editorPaddingX", |_, value, agent| {
        within(
            value,
            0..=UiPreferences::MAX_EDITOR_PADDING_X,
            &mut agent.editor_padding_x,
        )
    }),
    ("autocompleteMaxVisible", |_, value, agent| {
        within(
            value,
            UiPreferences::MIN_AUTOCOMPLETE_MAX_VISIBLE
                ..=UiPreferences::MAX_AUTOCOMPLETE_MAX_VISIBLE,
            &mut agent.autocomplete_max_visible,
        )
    }),
    ("tuiMode", |_, value, agent| {
        named(value, &mut agent.tui_mode)
    }),
    ("images.autoResize", |_, value, agent| {
        flag(value, &mut agent.auto_resize)
    }),
    ("images.blockImages", |_, value, agent| {
        flag(value, &mut agent.block_images)
    }),
    ("steeringMode", |_, value, agent| {
        Ok(queue_mode(value, &mut agent.steering))
    }),
    ("queueMode", |_, value, agent| {
        Ok(queue_mode(value, &mut agent.steering))
    }),
    ("followUpMode", |_, value, agent| {
        Ok(queue_mode(value, &mut agent.follow_up))
    }),
    ("enableSkillCommands", |_, value, agent| {
        Ok(decode(value, &mut agent.skill_commands))
    }),
    ("skills.enableSkillCommands", |_, value, agent| {
        Ok(decode(value, &mut agent.skill_commands))
    }),
    ("fullscreenCopyOnSelect", |_, value, agent| {
        Ok(decode(value, &mut agent.copy_on_select))
    }),
    ("terminal.showImages", |_, value, agent| {
        Ok(decode(value, &mut agent.show_images))
    }),
    ("terminal.imageWidthCells", |_, value, agent| {
        let Some(width) = value.as_f64().map(|number| number.floor().max(1.0)) else {
            return Ok(Mapping::Unmapped(OUT_OF_RANGE));
        };
        if width > f64::from(TerminalPreferences::MAX_IMAGE_WIDTH_CELLS) {
            return Ok(Mapping::Unmapped(OUT_OF_RANGE));
        }
        agent.image_width_cells = Some(width as u16);
        Ok(Mapping::Mapped)
    }),
    ("terminal.images", |_, value, agent| {
        if matches!(value.as_str(), Some("kitty" | "iterm2")) || value.as_bool() == Some(false) {
            Ok(decode(value, &mut agent.image_protocol))
        } else {
            Ok(Mapping::Unmapped(OUT_OF_RANGE))
        }
    }),
    ("terminal.hyperlinks", |_, value, agent| {
        Ok(terminal_flag(value, &mut agent.hyperlinks))
    }),
    ("terminal.trueColor", |_, value, agent| {
        Ok(terminal_flag(value, &mut agent.true_color))
    }),
    ("defaultTools", default_tools),
    ("retry.enabled", |_, value, agent| {
        flag(value, &mut agent.retry.enabled)
    }),
    ("retry.maxRetries", |_, value, agent| {
        retry_number(
            value,
            &mut agent.retry.max_retries,
            &mut agent.retry.invalid,
        )
    }),
    ("retry.baseDelayMs", |_, value, agent| {
        retry_number(
            value,
            &mut agent.retry.base_delay_ms,
            &mut agent.retry.invalid,
        )
    }),
    ("retry.maxAgentDelayMs", |_, value, agent| {
        retry_number(
            value,
            &mut agent.retry.max_delay_ms,
            &mut agent.retry.invalid,
        )
    }),
    // Quip retries only whole model requests, with no retry layer inside
    // the provider, which is what `0` asks for.
    ("retry.provider.maxRetries", |_, value, _| {
        Ok(match whole(value)? {
            Some(0) => Mapping::Mapped,
            _ => Mapping::Unmapped(OUT_OF_RANGE),
        })
    }),
];

/// The keys whose `null` the agent reads as a value rather than as unset:
/// `defaultTools`, which it reads as an empty list.
const NULL_READ: &[&str] = &["defaultTools"];

impl AgentPreferences {
    /// Read the agent settings through [`AGENT_SETTINGS`]. Each key Quip applies is
    /// added to `mapped`, and every other key to `unmapped`, with the reason
    /// when Quip cannot take its value. A JSON `null` is an unset key. A
    /// row can report an unsupported value or stop the read on a type error,
    /// naming the key as the review would.
    fn read(
        fields: &Map<String, Value>,
        mapped: &mut Vec<String>,
        unmapped: &mut Vec<String>,
    ) -> Result<Self, SettingsImportError> {
        let mut agent = Self::default();
        agent.read_object(None, "agent", fields, fields, mapped, unmapped)?;
        // The retry values map as one table. When Quip cannot take it, each
        // of them is out of range and Quip keeps its own table.
        if agent.retry.table().is_none() {
            agent.retry = RetryImport::default();
            mapped.retain(|name| {
                let retry = RETRY_FIELDS.contains(&name.as_str());
                if retry {
                    unmapped.push(format!("{name} ({OUT_OF_RANGE})"));
                }
                !retry
            });
        }
        Ok(agent)
    }

    /// Reads the entries of the object at `parent`, a row path such as
    /// `retry.provider`, or of the top level for `None`. The review names
    /// them under `section`.
    fn read_object(
        &mut self,
        parent: Option<&str>,
        section: &str,
        root: &Map<String, Value>,
        fields: &Map<String, Value>,
        mapped: &mut Vec<String>,
        unmapped: &mut Vec<String>,
    ) -> Result<(), SettingsImportError> {
        for (key, value) in fields {
            let path = parent.map_or_else(|| key.clone(), |parent| format!("{parent}.{key}"));
            if value.is_null() && !NULL_READ.contains(&path.as_str()) {
                continue;
            }
            // Only absence enables a legacy spelling, even when the
            // current key is null or invalid. Do not depend on map order.
            if (parent.is_none() && key == "queueMode" && root.contains_key("steeringMode"))
                || (parent == Some("skills")
                    && key == "enableSkillCommands"
                    && root.contains_key("enableSkillCommands"))
            {
                unmapped.push(format!("{section}.{key} (superseded)"));
                continue;
            }
            if parent.is_none()
                && matches!(key.as_str(), "skills" | "terminal")
                && !value.is_object()
            {
                // These previously unmapped keys may have other shapes,
                // including a list of skill paths. Keep their siblings.
                unmapped.push(format!("{section}.{key}"));
                continue;
            }
            if let Some(read) = agent_reader(parent, key) {
                let mapping = read(key, value, self);
                report(format!("{section}.{key}"), Some(mapping), mapped, unmapped)?;
            } else if object_row(parent, key) {
                let section = format!("{section}.{key}");
                let Some(entries) = value.as_object() else {
                    return Err(SettingsImportError::WrongJsonType(section));
                };
                self.read_object(Some(&path), &section, root, entries, mapped, unmapped)?;
            } else if let Some(read) = parent.and_then(|parent| legacy_row(&format!("{parent}.*")))
            {
                let mapping = read(key, value, self);
                report(report_model(section, key), Some(mapping), mapped, unmapped)?;
            } else {
                report(report_name(section, key), None, mapped, unmapped)?;
            }
        }
        Ok(())
    }

    /// Lay the mapped values over `settings`. A per-model level replaces
    /// Quip's level for the same model and keeps the others. Mapped retry
    /// values are laid over the saved `[retry]` by [`RetryImport::over`].
    fn apply(&self, settings: &mut Settings) {
        fn overlay<T: Copy>(setting: &mut T, imported: Option<T>) {
            if let Some(value) = imported {
                *setting = value;
            }
        }
        if let Some(editor) = &self.external_editor {
            settings.external_editor = Some(editor.clone());
        }
        if let Some(level) = self.thinking_default {
            settings.thinking.default = Some(level);
        }
        for (model, level) in &self.thinking_models {
            settings
                .thinking
                .models
                .insert(model.clone(), level.clone());
        }
        let context = &mut settings.context;
        overlay(&mut context.auto_compaction, self.auto_compaction);
        if let Some(tokens) = self.reserve_tokens {
            context.reserve_tokens = Some(tokens);
        }
        if let Some(tokens) = self.keep_recent_tokens {
            context.keep_recent_tokens = Some(tokens);
        }
        overlay(&mut settings.appearance.hide_thinking, self.hide_thinking);
        let ui = &mut settings.ui;
        overlay(&mut ui.quiet_startup, self.quiet_startup);
        overlay(&mut ui.double_escape_action, self.double_escape_action);
        overlay(&mut ui.tree_filter_mode, self.tree_filter_mode);
        overlay(&mut ui.editor_padding_x, self.editor_padding_x);
        overlay(
            &mut ui.autocomplete_max_visible,
            self.autocomplete_max_visible,
        );
        overlay(&mut ui.tui_mode, self.tui_mode);
        overlay(&mut settings.steering_mode, self.steering);
        overlay(&mut settings.follow_up_mode, self.follow_up);
        overlay(&mut ui.skill_commands, self.skill_commands);
        overlay(&mut ui.copy_on_select, self.copy_on_select);
        overlay(&mut ui.terminal.show_images, self.show_images);
        overlay(&mut ui.terminal.image_width_cells, self.image_width_cells);
        overlay(&mut ui.terminal.images, self.image_protocol);
        overlay(&mut ui.terminal.hyperlinks, self.hyperlinks);
        overlay(&mut ui.terminal.true_color, self.true_color);
        overlay(&mut settings.images.auto_resize, self.auto_resize);
        overlay(&mut settings.images.block_images, self.block_images);
        if let Some(default) = &self.tools_default {
            settings.tools.default = Some(default.clone());
        }
        if let Some(retry) = self.retry.over(&settings.retry) {
            settings.retry = retry;
        }
    }
}

/// Adds `name` to the mapped or unmapped values as `mapping` says, with
/// `None` for a key without a row. A value of the wrong type stops the
/// read, naming the key as the review would.
fn report(
    name: String,
    mapping: Option<Result<Mapping, WrongType>>,
    mapped: &mut Vec<String>,
    unmapped: &mut Vec<String>,
) -> Result<(), SettingsImportError> {
    match mapping {
        Some(Ok(Mapping::Mapped)) => mapped.push(name),
        Some(Ok(Mapping::Unmapped(reason))) => unmapped.push(format!("{name} ({reason})")),
        Some(Ok(Mapping::MappedExcept(entries))) => {
            unmapped.extend(entries.iter().map(|entry| report_name(&name, entry)));
            mapped.push(name);
        }
        Some(Err(WrongType)) => return Err(SettingsImportError::WrongJsonType(name)),
        None => unmapped.push(name),
    }
    Ok(())
}

fn parse_qwen(
    text: &str,
    unmapped: &mut Vec<String>,
) -> Result<LegacySettings, SettingsImportError> {
    let invalid = || SettingsImportError::InvalidSettings(SettingsSourceKind::Launcher);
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
        values.instances.unwrap_or(defaults.instance_count()),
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
                        unmapped.push(report_name("launcher.skills", name));
                    }
                }
            }
            _ => unmapped.push(report_name("launcher", name)),
        }
    }
    Ok(values)
}

/// Reads `defaultTools` as the agent's `getDefaultTools` reads it: a value
/// that is not a list, `null` included, is an empty list, and entries that
/// are not text are skipped. Names in it other than built-in tools are
/// reported unmapped: Quip enables those tools whatever `tools.default`
/// says.
fn default_tools(
    _: &str,
    value: &Value,
    agent: &mut AgentPreferences,
) -> Result<Mapping, WrongType> {
    let entries: Vec<String> = value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.as_str().map(str::to_owned))
        .collect();
    let others = entries
        .iter()
        .map(|entry| {
            entry
                .strip_prefix('+')
                .or_else(|| entry.strip_prefix('-'))
                .unwrap_or(entry)
        })
        .filter(|name| !name.is_empty() && !BUILTIN_TOOL_NAMES.contains(name))
        .map(str::to_owned)
        .collect();
    agent.tools_default = built_in_default(entries);
    Ok(Mapping::MappedExcept(others))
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
    if plain_name(name) {
        format!("{section}.{name}")
    } else {
        format!("{section}.<nonstandard field name>")
    }
}

/// A name the review may show: at most 128 bytes of ASCII letters, digits,
/// `_`, `$` and `-`.
fn plain_name(name: &str) -> bool {
    name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_$-".contains(&byte))
}

/// The row that reads `name`, a key of the object `parent`, or a top-level
/// key for `None`. The agent reads each key by its own name, such as
/// `settings.compaction?.enabled`, so a name holding a dot never reaches a
/// row inside an object, and `*` is only a map's wildcard row.
fn agent_reader(parent: Option<&str>, name: &str) -> Option<AgentReader> {
    if name.contains('.') || name == "*" {
        return None;
    }
    match parent {
        Some(parent) => legacy_row(&format!("{parent}.{name}")),
        None => legacy_row(name),
    }
}

/// Whether `name`, a key of the object at `parent` or a top-level key for
/// `None`, is an object with rows for its keys. As for a row, a name
/// holding a dot, or `*`, is never one.
fn object_row(parent: Option<&str>, name: &str) -> bool {
    if name.contains('.') || name == "*" {
        return false;
    }
    let prefix = match parent {
        Some(parent) => format!("{parent}.{name}."),
        None => format!("{name}."),
    };
    AGENT_SETTINGS
        .iter()
        .any(|(path, _)| path.starts_with(&prefix))
}

fn legacy_row(path: &str) -> Option<AgentReader> {
    AGENT_SETTINGS
        .iter()
        .find(|(row, _)| *row == path)
        .map(|(_, read)| *read)
}

/// `modelThinkingLevels["provider/id"]` becomes `[thinking.models][id]` when
/// `id` is in Quip's catalog: `quip setup` configures a daemon that offers
/// catalog models, whichever provider the agent reached the model through. The first
/// level given for a model applies.
fn model_thinking_level(
    key: &str,
    value: &Value,
    agent: &mut AgentPreferences,
) -> Result<Mapping, WrongType> {
    let level = text(value)?;
    let Some((_, model)) = key
        .split_once('/')
        .filter(|(_, model)| catalog_entry(model).is_some())
    else {
        return Ok(Mapping::Unmapped(NOT_A_QUIP_MODEL));
    };
    if ThinkingLevel::parse(level).is_none() {
        return Ok(Mapping::Unmapped(OUT_OF_RANGE));
    }
    Ok(match agent.thinking_models.entry(model.to_owned()) {
        Entry::Vacant(entry) => {
            entry.insert(level.to_owned());
            Mapping::Mapped
        }
        Entry::Occupied(entry) if entry.get() == level => Mapping::Mapped,
        Entry::Occupied(_) => Mapping::Unmapped(CONFLICTING_LEVEL),
    })
}

fn text(value: &Value) -> Result<&str, WrongType> {
    value.as_str().ok_or(WrongType)
}

// A JSON string only. Serde can also read a unit variant from an
// externally tagged object such as {"all": null}, which the source cannot.
fn queue_mode(value: &Value, setting: &mut Option<QueueMode>) -> Mapping {
    if value.is_string() {
        decode(value, setting)
    } else {
        Mapping::Unmapped(OUT_OF_RANGE)
    }
}

fn terminal_flag(value: &Value, setting: &mut Option<AutoBool>) -> Mapping {
    if value.is_boolean() {
        decode(value, setting)
    } else {
        Mapping::Unmapped(OUT_OF_RANGE)
    }
}

fn flag(value: &Value, setting: &mut Option<bool>) -> Result<Mapping, WrongType> {
    *setting = Some(value.as_bool().ok_or(WrongType)?);
    Ok(Mapping::Mapped)
}

/// A string naming one of Quip's values, which use the agent's spelling.
fn named<T: DeserializeOwned>(
    value: &Value,
    setting: &mut Option<T>,
) -> Result<Mapping, WrongType> {
    text(value)?;
    Ok(decode(value, setting))
}

fn decode<T: DeserializeOwned>(value: &Value, setting: &mut Option<T>) -> Mapping {
    match T::deserialize(value) {
        Ok(decoded) => {
            *setting = Some(decoded);
            Mapping::Mapped
        }
        Err(_) => Mapping::Unmapped(OUT_OF_RANGE),
    }
}

/// A whole number in `range`, which Quip validates rather than clamps.
fn within(
    value: &Value,
    range: RangeInclusive<u8>,
    setting: &mut Option<u8>,
) -> Result<Mapping, WrongType> {
    let number = whole(value)?
        .and_then(|number| u8::try_from(number).ok())
        .filter(|number| range.contains(number));
    Ok(match number {
        Some(number) => {
            *setting = Some(number);
            Mapping::Mapped
        }
        None => Mapping::Unmapped(OUT_OF_RANGE),
    })
}

/// A `[context]` token budget. The earlier install's bundled value keeps Quip's budget
/// and is reported unmapped; any other must be one `[context]` accepts.
fn tokens(value: &Value, bundled: u64, setting: &mut Option<u64>) -> Result<Mapping, WrongType> {
    Ok(match whole(value)? {
        Some(tokens) if tokens == bundled => Mapping::Unmapped(LEGACY_DEFAULT),
        Some(tokens) if (1..=MAX_CONTEXT_OVERRIDE_TOKENS).contains(&tokens) => {
            *setting = Some(tokens);
            Mapping::Mapped
        }
        _ => Mapping::Unmapped(OUT_OF_RANGE),
    })
}

/// A `retry` count or delay. A number that is not a whole number, such as
/// `-1`, marks the table as one Quip cannot take: the review then reports
/// every `retry` value that maps to `[retry]` as out of range.
fn retry_number(
    value: &Value,
    setting: &mut Option<u64>,
    invalid: &mut bool,
) -> Result<Mapping, WrongType> {
    match whole(value)? {
        Some(number) => *setting = Some(number),
        None => *invalid = true,
    }
    Ok(Mapping::Mapped)
}

/// A JSON number as a whole number, as JavaScript reads `16384` and
/// `16384.0` alike. `None` for a negative, fractional or unsafe number.
fn whole(value: &Value) -> Result<Option<u64>, WrongType> {
    const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
    if let Some(number) = value.as_u64() {
        return Ok(Some(number));
    }
    let number = value.as_f64().ok_or(WrongType)?;
    Ok(
        (number.fract() == 0.0 && (0.0..=MAX_SAFE_INTEGER).contains(&number))
            .then_some(number as u64),
    )
}

/// A `PROVIDER/ID` key of an agent map, such as `omlx/qwen4-standard`, in the
/// review. Only public names appear: `ID` when it is a public model name,
/// with `PROVIDER` when it is a plain name and `<provider>` otherwise. Any
/// other key, which can name a private provider, endpoint or model, appears
/// as `<model>`.
fn report_model(section: &str, key: &str) -> String {
    match key.split_once('/') {
        Some((provider, model)) if public_model(model) => {
            if !provider.is_empty() && plain_name(provider) {
                format!("{section}.{key}")
            } else {
                format!("{section}.<provider>/{model}")
            }
        }
        _ => format!("{section}.<model>"),
    }
}

/// An ID in Quip's catalog, or the alias Quip's oMLX serves a catalog model
/// as, by which the earlier install's agent knows it: `local-qwen4`, and `local-qwen4-N`
/// for another instance.
fn public_model(model: &str) -> bool {
    catalog_entry(model).is_some()
        || MODEL_CATALOG.iter().any(|entry| {
            model
                .strip_prefix(entry.mac_profile.model_alias)
                .is_some_and(|slot| {
                    slot.is_empty()
                        || slot.strip_prefix('-').is_some_and(|slot| {
                            (1..=3).contains(&slot.len())
                                && slot.bytes().all(|byte| byte.is_ascii_digit())
                        })
                })
        })
}

fn overlaps(first: &Path, second: &Path) -> bool {
    first.starts_with(second) || second.starts_with(first)
}
