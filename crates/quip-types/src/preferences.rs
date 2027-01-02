//! Preference tables of the global settings file that clients can read.
//!
//! Every table rejects unknown keys and fills missing keys with its default.
//! Defaults are never written, so a table equal to its default serializes as
//! empty. Validation returns static messages: a value can be a private path
//! or prompt, so it is never quoted.

use crate::ThinkingLevel;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use std::{collections::BTreeMap, fmt};

/// Saved exclusions can include skills that are no longer installed.
pub const MAX_DISABLED_SKILLS: usize = 1024;
/// Each disabled skill name is matched exactly as stored.
pub const MAX_DISABLED_SKILL_NAME_BYTES: usize = 256;
/// The largest `[context]` token override. Larger values are refused rather
/// than clamped, so a typo cannot silently mean "everything".
pub const MAX_CONTEXT_OVERRIDE_TOKENS: u64 = 1 << 24;
/// `[thinking.models]` holds at most this many per-model levels.
pub const MAX_THINKING_MODEL_OVERRIDES: usize = 64;
/// A `[thinking.models]` key names a model ID of at most this many bytes.
pub const MAX_THINKING_MODEL_ID_BYTES: usize = 256;
/// A `[thinking.models]` value is a level or provider effort of at most this
/// many bytes.
pub const MAX_THINKING_LEVEL_BYTES: usize = 32;
/// The custom system prompt (`system_prompt`) holds at most this many bytes.
/// A longer prompt is refused with its size, never truncated. This is the
/// earlier install's 1 MiB. A system section over
/// [`MAX_INLINE_SECTION_BYTES`](crate::MAX_INLINE_SECTION_BYTES) is stored
/// as a blob, so a prompt this long keeps compaction and replay working;
/// whether it fits a backend is decided by its measured cost.
pub const MAX_SYSTEM_PROMPT_BYTES: usize = 1024 * 1024;

/// A custom system prompt longer than [`MAX_SYSTEM_PROMPT_BYTES`]. It names
/// the prompt's size, never its text: `The custom prompt is 1,048,577
/// bytes; the limit is 1,048,576 bytes (1 MiB).` With `more`, the reader
/// stopped counting at `bytes`, and the prompt is longer still.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PromptTooLarge {
    pub bytes: usize,
    pub more: bool,
}

impl PromptTooLarge {
    /// Refuses `prompt` when it is longer than the limit.
    pub fn check(prompt: &str) -> Result<(), Self> {
        match prompt.len() {
            bytes if bytes > MAX_SYSTEM_PROMPT_BYTES => Err(Self { bytes, more: false }),
            _ => Ok(()),
        }
    }
}

impl fmt::Display for PromptTooLarge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let more = if self.more { "more than " } else { "" };
        let limit = MAX_SYSTEM_PROMPT_BYTES;
        let unit = if limit.is_multiple_of(1 << 20) {
            format!("{} MiB", limit >> 20)
        } else {
            format!("{} KiB", limit >> 10)
        };
        write!(
            f,
            "The custom prompt is {more}{} bytes; the limit is {} bytes ({unit}).",
            grouped(self.bytes),
            grouped(limit)
        )
    }
}

impl std::error::Error for PromptTooLarge {}

/// `1048576` as `1,048,576`.
fn grouped(value: usize) -> String {
    let digits = value.to_string();
    let mut text = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

pub(crate) fn is_true(value: &bool) -> bool {
    *value
}

fn enabled() -> bool {
    true
}

/// `[context]`: automatic compaction and the token budgets it keeps. `None`
/// sizes a budget from the backend's capacity, as Quip does without settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ContextPreferences {
    #[serde(skip_serializing_if = "is_true")]
    pub auto_compaction: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reserve_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keep_recent_tokens: Option<u64>,
    /// Hard limit on estimated history after compaction. Defaults to one
    /// eighth of the effective window and is capped at one quarter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reconstruction_tokens: Option<u64>,
    /// Share of the reconstruction target for recent tool calls and results.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recent_tool_tokens: Option<u64>,
}

impl Default for ContextPreferences {
    fn default() -> Self {
        Self {
            auto_compaction: true,
            reserve_tokens: None,
            keep_recent_tokens: None,
            reconstruction_tokens: None,
            recent_tool_tokens: None,
        }
    }
}

impl ContextPreferences {
    pub fn is_default(&self) -> bool {
        is_default(self)
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        let in_range = |tokens: Option<u64>| {
            tokens.is_none_or(|tokens| (1..=MAX_CONTEXT_OVERRIDE_TOKENS).contains(&tokens))
        };
        if !in_range(self.reserve_tokens)
            || !in_range(self.keep_recent_tokens)
            || !in_range(self.reconstruction_tokens)
            || !in_range(self.recent_tool_tokens)
        {
            return Err("context token overrides must be between 1 and 16,777,216");
        }
        Ok(())
    }
}

/// `[reasoning]` controls thinking limits for local Qwen requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReasoningSettings {
    /// Share of the request's output budget available for thinking.
    /// Zero disables this limit without disabling the loop guard.
    #[serde(skip_serializing_if = "ReasoningSettings::default_budget")]
    pub budget_percent: u8,
    #[serde(skip_serializing_if = "is_true")]
    pub loop_guard: bool,
    /// Bytes of recent thinking inspected for repetition.
    #[serde(skip_serializing_if = "ReasoningSettings::default_window")]
    pub loop_window_bytes: u32,
}

impl Default for ReasoningSettings {
    fn default() -> Self {
        Self {
            budget_percent: 75,
            loop_guard: true,
            loop_window_bytes: 8192,
        }
    }
}

impl ReasoningSettings {
    fn default_budget(value: &u8) -> bool {
        *value == Self::default().budget_percent
    }

    fn default_window(value: &u32) -> bool {
        *value == Self::default().loop_window_bytes
    }

    pub fn is_default(&self) -> bool {
        is_default(self)
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if self.budget_percent > 99 {
            return Err("reasoning.budget_percent must be 0 (unlimited) or between 1 and 99");
        }
        if !(4096..=32768).contains(&self.loop_window_bytes) {
            return Err("reasoning.loop_window_bytes must be between 4096 and 32768");
        }
        Ok(())
    }
}

/// `[thinking]`: the default reasoning level for new chats and per-model
/// levels. `default` is any of the seven [`ThinkingLevel`]s, stored as requested
/// and clamped to each model's levels where it applies, like the upstream
/// `defaultThinkingLevel`. Quip's own four levels have the same spelling.
/// `models` maps a model ID to a level or provider effort name, kept as a
/// string so external providers' efforts fit; a value a model does not
/// offer is ignored for that model.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ThinkingPreferences {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<ThinkingLevel>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, String>,
}

impl ThinkingPreferences {
    pub fn is_default(&self) -> bool {
        is_default(self)
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if self.models.len() > MAX_THINKING_MODEL_OVERRIDES {
            return Err("thinking.models holds at most 64 models");
        }
        for (model, level) in &self.models {
            if model.is_empty()
                || model.len() > MAX_THINKING_MODEL_ID_BYTES
                || model.trim() != model
                || model.chars().any(char::is_control)
            {
                return Err(
                    "thinking.models keys must be nonempty model IDs of at most 256 bytes without surrounding spaces or control characters",
                );
            }
            if level.is_empty()
                || level.len() > MAX_THINKING_LEVEL_BYTES
                || !level.bytes().all(|byte| {
                    byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || matches!(byte, b'-' | b'_')
                })
            {
                return Err(
                    "thinking.models values must be level names of lowercase letters, digits, hyphens or underscores",
                );
            }
        }
        Ok(())
    }
}

/// `[goals]`: goal behavior across daemon restarts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GoalPreferences {
    #[serde(skip_serializing_if = "is_true")]
    pub resume_after_restart: bool,
}

impl Default for GoalPreferences {
    fn default() -> Self {
        Self {
            resume_after_restart: enabled(),
        }
    }
}

impl GoalPreferences {
    pub fn is_default(&self) -> bool {
        is_default(self)
    }
}

/// How Quip marks data it reads before the model sees it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UntrustedContent {
    /// The `untrusted_data` system section, delimiters around data and
    /// neutralised control tokens.
    #[default]
    Mark,
    /// The system section only.
    Prompt,
    /// None of the defenses: the 0.1.0 request bytes.
    Off,
}

impl UntrustedContent {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mark => "mark",
            Self::Prompt => "prompt",
            Self::Off => "off",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "mark" => Some(Self::Mark),
            "prompt" => Some(Self::Prompt),
            "off" => Some(Self::Off),
            _ => None,
        }
    }
}

/// `[security]`: prompt-injection defenses. None of them asks for approval
/// or blocks a tool; read before each model request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SecurityPreferences {
    #[serde(skip_serializing_if = "is_default")]
    pub untrusted_content: UntrustedContent,
    /// Transcript notices for data that looks like instructions to the agent.
    #[serde(skip_serializing_if = "is_true")]
    pub instruction_notices: bool,
    /// Transcript notices for high-risk tool calls after data entered a turn.
    #[serde(skip_serializing_if = "is_true")]
    pub action_notices: bool,
    /// A `note=` attribute on wrappers whose data looks like instructions.
    #[serde(skip_serializing_if = "is_false")]
    pub wrapper_notes: bool,
    /// A short reminder of the user's request after the last message.
    #[serde(skip_serializing_if = "is_false")]
    pub reminder: bool,
    /// Datamarking of web, search and MCP text.
    #[serde(skip_serializing_if = "is_false")]
    pub datamark: bool,
}

impl Default for SecurityPreferences {
    fn default() -> Self {
        Self {
            untrusted_content: UntrustedContent::Mark,
            instruction_notices: enabled(),
            action_notices: enabled(),
            wrapper_notes: false,
            reminder: false,
            datamark: false,
        }
    }
}

impl SecurityPreferences {
    pub fn is_default(&self) -> bool {
        is_default(self)
    }

    /// Every defense off: the 0.1.0 behaviour.
    pub const OFF: Self = Self {
        untrusted_content: UntrustedContent::Off,
        instruction_notices: false,
        action_notices: false,
        wrapper_notes: false,
        reminder: false,
        datamark: false,
    };

    /// Whether data is wrapped in delimiters.
    pub fn marks(&self) -> bool {
        self.untrusted_content == UntrustedContent::Mark
    }

    /// Whether the `untrusted_data` system section is present.
    pub fn section(&self) -> bool {
        self.untrusted_content != UntrustedContent::Off
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// The terminal layout. Upstream `tuiMode`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TuiMode {
    #[default]
    Fullscreen,
    Regular,
}

/// What two Escapes on an idle, empty editor open. Upstream `doubleEscapeAction`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DoubleEscapeAction {
    #[default]
    Tree,
    Fork,
    None,
}

/// The filter `/tree` opens with. Upstream `treeFilterMode`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TreeFilterMode {
    #[default]
    Default,
    NoTools,
    UserOnly,
    LabeledOnly,
    All,
}

/// Upstream `quietStartup`: `false`, `"header"` or `true` in TOML.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum QuietStartup {
    /// The full startup header and resource listing.
    #[default]
    Off,
    /// The header only, without the resource listing.
    Header,
    /// No startup header.
    On,
}

impl Serialize for QuietStartup {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Off => serializer.serialize_bool(false),
            Self::Header => serializer.serialize_str("header"),
            Self::On => serializer.serialize_bool(true),
        }
    }
}

impl<'de> Deserialize<'de> for QuietStartup {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl de::Visitor<'_> for Visitor {
            type Value = QuietStartup;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("true, false or \"header\"")
            }

            fn visit_bool<E: de::Error>(self, value: bool) -> Result<QuietStartup, E> {
                Ok(if value {
                    QuietStartup::On
                } else {
                    QuietStartup::Off
                })
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<QuietStartup, E> {
                if value == "header" {
                    Ok(QuietStartup::Header)
                } else {
                    Err(E::custom("quiet_startup must be true, false or \"header\""))
                }
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// `[ui]`: terminal preferences. The theme belongs to `[appearance]`, owned
/// by the theme settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UiPreferences {
    #[serde(skip_serializing_if = "is_default")]
    pub tui_mode: TuiMode,
    #[serde(skip_serializing_if = "is_default")]
    pub double_escape_action: DoubleEscapeAction,
    #[serde(skip_serializing_if = "is_default")]
    pub tree_filter_mode: TreeFilterMode,
    #[serde(skip_serializing_if = "is_default")]
    pub quiet_startup: QuietStartup,
    /// Horizontal padding inside the editor, 0 to 3 cells.
    #[serde(skip_serializing_if = "is_default")]
    pub editor_padding_x: u8,
    /// Rows shown in the autocomplete menu, 3 to 20.
    #[serde(skip_serializing_if = "UiPreferences::is_default_autocomplete")]
    pub autocomplete_max_visible: u8,
    /// Whether the slash menu lists each skill as a `skill:<name>` command.
    /// A typed `/skill:<name>` works either way.
    #[serde(skip_serializing_if = "is_true")]
    pub skill_commands: bool,
    /// Whether releasing a fullscreen mouse selection copies it. Off, Ctrl+X
    /// copies the selection instead of the last assistant message.
    #[serde(skip_serializing_if = "is_true")]
    pub copy_on_select: bool,
    /// `[ui.terminal]`: what the terminal can show, over what Quip detects.
    #[serde(skip_serializing_if = "is_default")]
    pub terminal: TerminalPreferences,
}

impl Default for UiPreferences {
    fn default() -> Self {
        Self {
            tui_mode: TuiMode::default(),
            double_escape_action: DoubleEscapeAction::default(),
            tree_filter_mode: TreeFilterMode::default(),
            quiet_startup: QuietStartup::default(),
            editor_padding_x: 0,
            autocomplete_max_visible: Self::DEFAULT_AUTOCOMPLETE_MAX_VISIBLE,
            skill_commands: true,
            copy_on_select: true,
            terminal: TerminalPreferences::default(),
        }
    }
}

impl UiPreferences {
    pub const MAX_EDITOR_PADDING_X: u8 = 3;
    pub const DEFAULT_AUTOCOMPLETE_MAX_VISIBLE: u8 = 5;
    pub const MIN_AUTOCOMPLETE_MAX_VISIBLE: u8 = 3;
    pub const MAX_AUTOCOMPLETE_MAX_VISIBLE: u8 = 20;

    fn is_default_autocomplete(rows: &u8) -> bool {
        *rows == Self::DEFAULT_AUTOCOMPLETE_MAX_VISIBLE
    }

    pub fn is_default(&self) -> bool {
        is_default(self)
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if self.editor_padding_x > Self::MAX_EDITOR_PADDING_X {
            return Err("ui.editor_padding_x must be between 0 and 3");
        }
        if !(Self::MIN_AUTOCOMPLETE_MAX_VISIBLE..=Self::MAX_AUTOCOMPLETE_MAX_VISIBLE)
            .contains(&self.autocomplete_max_visible)
        {
            return Err("ui.autocomplete_max_visible must be between 3 and 20");
        }
        self.terminal.validate()
    }
}

/// `"auto"` or a boolean: whether a terminal feature is on. `Auto` leaves it
/// to what Quip detects about the terminal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum AutoBool {
    #[default]
    Auto,
    On,
    Off,
}

impl AutoBool {
    /// The value set, or `None` for `Auto`.
    pub fn value(self) -> Option<bool> {
        match self {
            Self::Auto => None,
            Self::On => Some(true),
            Self::Off => Some(false),
        }
    }
}

impl Serialize for AutoBool {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.value() {
            None => serializer.serialize_str("auto"),
            Some(value) => serializer.serialize_bool(value),
        }
    }
}

impl<'de> Deserialize<'de> for AutoBool {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl de::Visitor<'_> for Visitor {
            type Value = AutoBool;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("\"auto\", true or false")
            }

            fn visit_bool<E: de::Error>(self, value: bool) -> Result<AutoBool, E> {
                Ok(if value { AutoBool::On } else { AutoBool::Off })
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<AutoBool, E> {
                if value == "auto" {
                    Ok(AutoBool::Auto)
                } else {
                    Err(E::custom("the value must be \"auto\", true or false"))
                }
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// The inline image protocol: `"auto"`, `"kitty"`, `"iterm2"` or `false`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum ImageProtocolPreference {
    /// The protocol Quip detects, if any.
    #[default]
    Auto,
    /// The kitty graphics protocol, even where Quip detects none.
    Kitty,
    /// iTerm2's inline images, even where Quip detects none.
    Iterm2,
    /// No inline images.
    Off,
}

impl Serialize for ImageProtocolPreference {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Auto => serializer.serialize_str("auto"),
            Self::Kitty => serializer.serialize_str("kitty"),
            Self::Iterm2 => serializer.serialize_str("iterm2"),
            Self::Off => serializer.serialize_bool(false),
        }
    }
}

impl<'de> Deserialize<'de> for ImageProtocolPreference {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl de::Visitor<'_> for Visitor {
            type Value = ImageProtocolPreference;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("\"auto\", \"kitty\", \"iterm2\" or false")
            }

            fn visit_bool<E: de::Error>(self, value: bool) -> Result<ImageProtocolPreference, E> {
                if value {
                    Err(E::custom(
                        "images must be \"auto\", \"kitty\", \"iterm2\" or false",
                    ))
                } else {
                    Ok(ImageProtocolPreference::Off)
                }
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<ImageProtocolPreference, E> {
                match value {
                    "auto" => Ok(ImageProtocolPreference::Auto),
                    "kitty" => Ok(ImageProtocolPreference::Kitty),
                    "iterm2" => Ok(ImageProtocolPreference::Iterm2),
                    _ => Err(E::custom(
                        "images must be \"auto\", \"kitty\", \"iterm2\" or false",
                    )),
                }
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

/// `[ui.terminal]`: inline images and what the terminal can show. Each of
/// `images`, `hyperlinks` and `true_color` other than `auto` replaces what
/// Quip detects about the terminal and its environment overrides.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TerminalPreferences {
    /// Whether tool results show their images inline where the terminal can.
    #[serde(skip_serializing_if = "is_true")]
    pub show_images: bool,
    /// The widest an inline image is drawn, in cells, 1 to 512.
    #[serde(skip_serializing_if = "TerminalPreferences::is_default_image_width")]
    pub image_width_cells: u16,
    #[serde(skip_serializing_if = "is_default")]
    pub images: ImageProtocolPreference,
    /// OSC 8 hyperlinks.
    #[serde(skip_serializing_if = "is_default")]
    pub hyperlinks: AutoBool,
    /// 24-bit color; off, colors are drawn from the 256-color palette.
    #[serde(skip_serializing_if = "is_default")]
    pub true_color: AutoBool,
}

impl Default for TerminalPreferences {
    fn default() -> Self {
        Self {
            show_images: enabled(),
            image_width_cells: Self::DEFAULT_IMAGE_WIDTH_CELLS,
            images: ImageProtocolPreference::default(),
            hyperlinks: AutoBool::default(),
            true_color: AutoBool::default(),
        }
    }
}

impl TerminalPreferences {
    pub const DEFAULT_IMAGE_WIDTH_CELLS: u16 = 60;
    pub const MAX_IMAGE_WIDTH_CELLS: u16 = 512;

    fn is_default_image_width(cells: &u16) -> bool {
        *cells == Self::DEFAULT_IMAGE_WIDTH_CELLS
    }

    pub fn is_default(&self) -> bool {
        is_default(self)
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if !(1..=Self::MAX_IMAGE_WIDTH_CELLS).contains(&self.image_width_cells) {
            return Err("ui.terminal.image_width_cells must be between 1 and 512");
        }
        Ok(())
    }
}

/// `[images]`: how images reach the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ImagePreferences {
    #[serde(skip_serializing_if = "is_true")]
    pub auto_resize: bool,
    #[serde(skip_serializing_if = "is_default")]
    pub block_images: bool,
}

impl Default for ImagePreferences {
    fn default() -> Self {
        Self {
            auto_resize: enabled(),
            block_images: false,
        }
    }
}

impl ImagePreferences {
    pub fn is_default(&self) -> bool {
        is_default(self)
    }
}

/// How queued messages of one kind reach a running turn. Upstream
/// `steeringMode` and `followUpMode`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum QueueMode {
    /// One message at each delivery point; the turn answers it before the
    /// next one is delivered.
    OneAtATime,
    /// Every queued message of the kind at once, each its own user message.
    #[default]
    All,
}

impl QueueMode {
    pub fn is_default(&self) -> bool {
        is_default(self)
    }
}

/// The top-level `steering_mode` and `follow_up_mode` settings: how queued
/// steering messages and queued follow-ups reach a running turn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct QueueModes {
    pub steering: QueueMode,
    pub follow_up: QueueMode,
}

/// A saved settings revision and the SHA-256 digest of its exact document, as
/// it crosses the client protocol.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SettingsRevision {
    pub revision: u64,
    pub digest: String,
}
