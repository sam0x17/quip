//! When each saved setting takes effect. One table classifies every settings
//! path. The CLI receipts, `settings show --json`, the settings editor's save
//! message and the daemon's restart report all read it.

use super::{AppliedSettings, Settings, SettingsResult, SettingsStamp, store::settings_for_merge};
use quip_types::{LifecycleStatus, SettingsRevision};
use serde::Serialize;
use toml_edit::{Item, Value};

/// Ordered from the class that needs the least to the slowest, so the largest
/// class among a save's changes says when all of them apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApplyClass {
    /// Accepted and saved. Nothing reads it yet.
    Unused,
    /// Read by clients. The terminal that saved it applies it.
    Client,
    /// Read by the daemon at every check: each tool dispatch and the tool
    /// list of each model request, including a request already waiting for
    /// an inference slot. Work that waits for a permission is checked again
    /// when it changes, and the settings editor writes it before any change
    /// that waits for a restart.
    Immediate,
    /// Read by the daemon each time it is used, such as before a tool
    /// dispatch or a prompt lookup.
    NextUse,
    /// Read when a turn starts. A running turn keeps the values it started
    /// with.
    NextTurn,
    /// Read only when the daemon starts.
    #[serde(rename = "next_daemon_start")]
    DaemonStart,
}

impl ApplyClass {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unused => "unused",
            Self::Client => "client",
            Self::Immediate => "immediate",
            Self::NextUse => "next_use",
            Self::NextTurn => "next_turn",
            Self::DaemonStart => "next_daemon_start",
        }
    }
}

/// Settings paths and their classes. A path's class is the class of the
/// longest entry that is a prefix of it, compared key by key. Every settings
/// field has an entry; a path no entry covers is treated as `DaemonStart`.
pub const APPLY_CLASSES: &[(&str, ApplyClass)] = &[
    ("auto_update", ApplyClass::Client),
    ("external_editor", ApplyClass::Client),
    ("appearance", ApplyClass::Client),
    ("theme_paths", ApplyClass::Client),
    ("lightpanda", ApplyClass::Immediate),
    // Every tool call and the tool list of every model request read it.
    ("tools", ApplyClass::Immediate),
    // The longest entry wins, so the rest of `[agents]` keeps its own class.
    ("agents.permissions", ApplyClass::Immediate),
    // A project-trust read takes it from the file each time.
    ("default_project_trust", ApplyClass::Immediate),
    // Read before each model request, also one that waited for an
    // inference slot, and before each tool dispatch.
    ("security", ApplyClass::Immediate),
    ("agents", ApplyClass::NextUse),
    // Each model request reads the default for chats without an override.
    ("agents.encourage_side_agents", ApplyClass::NextUse),
    // Recompute the deadline for running jobs on the next scheduler pass.
    ("agents.job_reminder_minutes", ApplyClass::NextUse),
    // The agent scheduler and every mail view read it at each decision, so
    // mail that arrives after a save follows the saved value.
    ("agents.mail", ApplyClass::NextUse),
    ("mcp", ApplyClass::NextUse),
    ("extensions", ApplyClass::NextUse),
    ("prompt_paths", ApplyClass::NextUse),
    ("providers", ApplyClass::NextUse),
    // Every model download reads it when it starts.
    ("pirate_face_fallback", ApplyClass::NextUse),
    ("system_prompt", ApplyClass::NextTurn),
    ("skills", ApplyClass::NextTurn),
    ("execution", ApplyClass::DaemonStart),
    ("execution.os_reserve_percent", ApplyClass::DaemonStart),
    ("execution.dflash", ApplyClass::DaemonStart),
    // The engine plan, the probe and the idle probe timer read it when the
    // daemon starts.
    ("capacity", ApplyClass::DaemonStart),
    // Each engine launch reads it.
    ("capacity.gpus", ApplyClass::NextUse),
    ("capacity.plan", ApplyClass::NextUse),
    ("model_storage", ApplyClass::DaemonStart),
    ("lightpanda_executable", ApplyClass::DaemonStart),
    ("lightpanda_idle_timeout_seconds", ApplyClass::DaemonStart),
    ("context", ApplyClass::NextTurn),
    ("context.reconstruction_tokens", ApplyClass::NextTurn),
    ("context.recent_tool_tokens", ApplyClass::NextTurn),
    ("thinking", ApplyClass::NextTurn),
    ("reasoning", ApplyClass::NextUse),
    // Goal recovery reads it when the daemon starts. That is a use, not a
    // restart the save waits for, so no restart is reported for it.
    ("goals", ApplyClass::NextUse),
    // The terminal reads it when it starts.
    ("ui", ApplyClass::Client),
    // Runs read it before each model request.
    ("images", ApplyClass::NextUse),
    // A run reads it at each failed model request.
    ("retry", ApplyClass::NextUse),
    // A run reads them at each point where it takes queued input, also
    // within a turn.
    ("steering_mode", ApplyClass::NextUse),
    ("follow_up_mode", ApplyClass::NextUse),
    // Quip has no image resizer, so nothing reads it.
    ("images.auto_resize", ApplyClass::Unused),
];

/// Rows that apply only while the execution settings before and after a
/// change use one mode, named as `[execution] mode` names it. Each replaces
/// the class `APPLY_CLASSES` gives its path and the keys below it.
pub const MODE_CLASSES: &[(&str, &str, ApplyClass)] = &[
    // Managed engines serve installed models. A new default takes effect
    // for chats without their own model at the next turn.
    ("managed_llama_cpp", "execution.model", ApplyClass::NextTurn),
    ("managed_omlx", "execution.model", ApplyClass::NextTurn),
];

/// The table entry for `path`, if one covers it.
fn explicit_class(path: &[String]) -> Option<ApplyClass> {
    APPLY_CLASSES
        .iter()
        .filter(|(prefix, _)| {
            let prefix: Vec<&str> = prefix.split('.').collect();
            prefix.len() <= path.len() && prefix.iter().zip(path).all(|(key, part)| key == part)
        })
        .max_by_key(|(prefix, _)| prefix.split('.').count())
        .map(|(_, class)| *class)
}

/// The class of a settings path given as keys, whatever the execution mode.
pub fn class_of(path: &[String]) -> ApplyClass {
    explicit_class(path).unwrap_or(ApplyClass::DaemonStart)
}

/// The class of a settings path given as keys, when the execution settings
/// on both sides of the change use `mode`: a row of [`MODE_CLASSES`] for
/// that mode that covers the path, else [`class_of`]'s.
pub fn class_in(path: &[String], mode: Option<&str>) -> ApplyClass {
    let covers = |prefix: &str| {
        let prefix: Vec<&str> = prefix.split('.').collect();
        prefix.len() <= path.len() && prefix.iter().zip(path).all(|(key, part)| key == part)
    };
    mode.and_then(|mode| {
        MODE_CLASSES
            .iter()
            .filter(|(row, prefix, _)| *row == mode && covers(prefix))
            .max_by_key(|(_, prefix, _)| prefix.split('.').count())
            .map(|(_, _, class)| *class)
    })
    .unwrap_or_else(|| class_of(path))
}

/// The execution mode both settings use, as `[execution] mode` names it,
/// or `None` when a change moves to another mode.
fn shared_mode(before: &Settings, after: &Settings) -> Option<&'static str> {
    let (before, after) = (before.execution.mode(), after.execution.mode());
    (before == after).then_some(before)
}

/// One changed leaf. `path` is a dotted TOML key, quoted where needed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SettingsChange {
    pub path: String,
    pub class: ApplyClass,
}

/// Every leaf that differs between two settings, in document order. Settings
/// are compared after defaults are filled in, so writing a default explicitly
/// is not a change. `schema_version` and `revision` are never changes.
pub fn changes(before: &Settings, after: &Settings) -> SettingsResult<Vec<SettingsChange>> {
    // A new settings field fails to compile here, as a reminder to give it a
    // row in `APPLY_CLASSES`. A test fails until it has a row, a documented
    // class, and a value in the test's populated settings.
    let Settings {
        schema_version: _,
        revision: _,
        auto_update: _,
        execution: _,
        capacity:
            crate::settings::CapacitySettings {
                auto_probe: _,
                allow_partial_offload: _,
                gpus: _,
                plan: _,
            },
        system_prompt: _,
        prompt_paths: _,
        theme_paths: _,
        external_editor: _,
        appearance: _,
        skills: _,
        agents:
            quip_types::AgentSettings {
                max_fan_out: _,
                root_fan_out: _,
                max_depth: _,
                permissions: _,
                default_workspace: _,
                encourage_side_agents: _,
                job_reminder_minutes: _,
                mail: _,
            },
        model_storage: _,
        mcp: _,
        extensions: _,
        tools: _,
        context:
            quip_types::ContextPreferences {
                auto_compaction: _,
                reserve_tokens: _,
                keep_recent_tokens: _,
                reconstruction_tokens: _,
                recent_tool_tokens: _,
            },
        thinking: _,
        reasoning: _,
        goals: _,
        ui: _,
        images: _,
        retry: _,
        steering_mode: _,
        follow_up_mode: _,
        providers: _,
        security: _,
        lightpanda: _,
        lightpanda_executable: _,
        lightpanda_idle_timeout_seconds: _,
        pirate_face_fallback: _,
        default_project_trust: _,
    } = after;
    let mode = shared_mode(before, after);
    let before = settings_for_merge(before)?;
    let after = settings_for_merge(after)?;
    let mut changes = Vec::new();
    diff(
        &mut Vec::new(),
        Some(before.as_item()),
        Some(after.as_item()),
        &mut |path| {
            changes.push(SettingsChange {
                path: render(path),
                class: class_in(path, mode),
            });
        },
    );
    Ok(changes)
}

/// The changed paths that take effect only at the next daemon start. A
/// daemon reports these and nothing else as waiting for a restart, so
/// `immediate`, `next_use` and `next_turn` changes saved since it started,
/// such as the agent permissions, never make it look out of date.
pub fn restart_pending(before: &Settings, after: &Settings) -> SettingsResult<Vec<String>> {
    Ok(changes(before, after)?
        .into_iter()
        .filter(|change| change.class == ApplyClass::DaemonStart)
        .map(|change| change.path)
        .collect())
}

/// The label of the slowest class among `changes`, or `none`.
pub fn activation(changes: &[SettingsChange]) -> &'static str {
    changes
        .iter()
        .map(|change| change.class)
        .max()
        .map_or("none", ApplyClass::label)
}

/// Whether the settings editor writes `change` in its live part, before the
/// changes that wait for a restart: every change below `next_turn`, and the
/// prompt and skills when the daemon reads them at each turn (`reads_turn`).
pub fn applies_live(change: &SettingsChange, reads_turn: bool) -> bool {
    change.class < ApplyClass::NextTurn || (change.class == ApplyClass::NextTurn && reads_turn)
}

fn diff(
    path: &mut Vec<String>,
    before: Option<&Item>,
    after: Option<&Item>,
    record: &mut impl FnMut(&[String]),
) {
    let tables = (
        before.map(Item::as_table_like),
        after.map(Item::as_table_like),
    );
    // All, a list and a per-card map are alternative values of one setting.
    // Removing the map one UUID at a time would leave an invalid empty choice.
    if path.as_slice() == ["capacity", "gpus"]
        || matches!(tables, (Some(None), _) | (_, Some(None)))
    {
        if before.map(rendered) != after.map(rendered) {
            record(path);
        }
        return;
    }
    let (before_table, after_table) = (tables.0.flatten(), tables.1.flatten());
    let mut keys: Vec<&str> = before_table
        .into_iter()
        .chain(after_table)
        .flat_map(|table| table.iter().map(|(key, _)| key))
        .collect();
    let mut seen = std::collections::HashSet::new();
    keys.retain(|key| seen.insert(*key));
    for key in keys {
        if path.is_empty() && matches!(key, "schema_version" | "revision") {
            continue;
        }
        path.push(key.to_owned());
        diff(
            path,
            before_table.and_then(|table| table.get(key)),
            after_table.and_then(|table| table.get(key)),
            record,
        );
        path.pop();
    }
}

/// Whether two dotted keys name the same setting, however each quotes its
/// keys, such as `thinking.models."qwen4"` and `thinking.models.qwen4`. A
/// key that does not parse names none.
pub fn same_path(first: &str, second: &str) -> bool {
    let keys = |path: &str| {
        toml_edit::Key::parse(path).ok().map(|keys| {
            keys.iter()
                .map(|key| key.get().to_owned())
                .collect::<Vec<_>>()
        })
    };
    keys(first).is_some_and(|first| Some(first) == keys(second))
}

/// A dotted key, quoting each key that is not bare.
pub fn render(path: &[String]) -> String {
    path.iter()
        .map(|key| {
            toml_edit::Key::new(key.as_str())
                .display_repr()
                .into_owned()
        })
        .collect::<Vec<_>>()
        .join(".")
}

/// A value's text without the formatting around it or its elements.
fn rendered(item: &Item) -> String {
    match item.as_value() {
        Some(value) => {
            let mut value = value.clone();
            normalize(&mut value);
            value.to_string()
        }
        None => item.to_string(),
    }
}

fn normalize(value: &mut Value) {
    value.decor_mut().clear();
    match value {
        Value::Array(array) => {
            array.iter_mut().for_each(normalize);
            array.fmt();
        }
        Value::InlineTable(table) => {
            table.iter_mut().for_each(|(_, value)| normalize(value));
            table.fmt();
        }
        _ => {}
    }
}

impl SettingsStamp {
    /// This stamp as it crosses the client protocol.
    pub fn to_revision(&self) -> SettingsRevision {
        SettingsRevision {
            revision: self.revision,
            digest: self.digest.clone(),
        }
    }
}

/// How the running daemon relates to the saved settings. A daemon has two
/// applied revisions: the one it started from, which fixes the settings it
/// reads only at startup, and the newest one whose other settings are in
/// effect.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AppliedState {
    /// The daemon started from the saved settings.
    Started,
    /// Every change saved since the daemon started is in effect without a
    /// restart.
    AppliedLive,
    /// These saved changes take effect at the next daemon start.
    RestartRequired { paths: Vec<String> },
    /// The daemon runs with command-line overrides of `[execution]`, so the
    /// saved execution settings apply only when it starts without them. It
    /// reads the rest of the file as any daemon does, and `changes_applied`
    /// says whether every change saved since it started is in effect, as a
    /// change to the agent permissions always is.
    Overrides { changes_applied: bool },
    /// The daemon cannot read the saved settings and keeps the last valid
    /// ones. The message names keys, never values.
    Invalid { error: String },
    /// The daemon has not reported the saved settings, for example because it
    /// predates live settings or the file changed after it was inspected.
    Pending,
    /// No applied-settings record belongs to this daemon.
    Unrecorded,
}

impl AppliedState {
    /// Whether the saved settings are all in effect.
    pub fn is_applied(&self) -> bool {
        matches!(self, Self::Started | Self::AppliedLive)
    }
}

/// Compares the saved settings with the startup record a daemon wrote and the
/// live status it reported. `desired` is `None` when there is no saved file
/// or this build cannot read it.
pub fn applied_state(
    desired: Option<&SettingsStamp>,
    record: Option<&AppliedSettings>,
    status: &LifecycleStatus,
) -> AppliedState {
    let Some(record) = record.filter(|record| record.daemon == status.identity) else {
        return AppliedState::Unrecorded;
    };
    let saved = saved_state(desired, record, status);
    if record.ran_with_overrides() {
        return AppliedState::Overrides {
            changes_applied: saved.is_applied(),
        };
    }
    saved
}

/// [`applied_state`] for the daemon that wrote `record`, apart from its
/// overrides.
fn saved_state(
    desired: Option<&SettingsStamp>,
    record: &AppliedSettings,
    status: &LifecycleStatus,
) -> AppliedState {
    let invalid = || {
        let error = status.settings.as_ref()?.error.clone()?;
        Some(AppliedState::Invalid { error })
    };
    // Without a readable saved file, the daemon's own error says why.
    if desired.is_none()
        && let Some(invalid) = invalid()
    {
        return invalid;
    }
    // Both started without a file count as started from it.
    if record.captured.as_ref() == desired {
        return AppliedState::Started;
    }
    let Some(live) = &status.settings else {
        return AppliedState::Pending;
    };
    if let Some(invalid) = invalid() {
        return invalid;
    }
    let Some(desired) = desired else {
        return AppliedState::Pending;
    };
    if live.hot.as_ref() != Some(&desired.to_revision()) {
        return AppliedState::Pending;
    }
    if !live.restart_pending.is_empty() {
        return AppliedState::RestartRequired {
            paths: live.restart_pending.clone(),
        };
    }
    AppliedState::AppliedLive
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_names_one_setting_however_it_quotes_its_keys() {
        assert!(same_path(
            "thinking.models.\"qwen4\"",
            "thinking.models.qwen4"
        ));
        assert!(same_path(
            "thinking.models.\"qwen3.5\"",
            &render(&["thinking".into(), "models".into(), "qwen3.5".into()])
        ));
        assert!(!same_path("thinking.models.qwen4", "thinking.models"));
        assert!(!same_path("ui.tui_mode", "ui.tui_mode."));
        assert!(!same_path("ui.", "ui."));
    }

    fn paths(changes: &[SettingsChange]) -> Vec<(&str, ApplyClass)> {
        changes
            .iter()
            .map(|change| (change.path.as_str(), change.class))
            .collect()
    }

    /// Every field set away from its default.
    fn populated() -> Settings {
        let tables = include_str!("../../tests/fixtures/settings/v1-preferences.toml");
        let document = tables.replace(
            "revision = 4\n",
            r#"revision = 4
auto_update = false
system_prompt = "prompt"
prompt_paths = ["prompts"]
theme_paths = ["themes"]
external_editor = "editor"
lightpanda = false
lightpanda_executable = "/bin/lightpanda"
lightpanda_idle_timeout_seconds = 120
pirate_face_fallback = false
default_project_trust = "never"
steering_mode = "one-at-a-time"
follow_up_mode = "one-at-a-time"
"#,
        ) + r#"
[appearance]
hide_thinking = false

[reasoning]
budget_percent = 0
loop_guard = false
loop_window_bytes = 4096

[skills]
codex = false

[agents.permissions]
files = "read_write"
shell = false
browser = true
spawn = true

[agents]
max_depth = 5
encourage_side_agents = false
job_reminder_minutes = 0

[agents.mail]
paused_root = "one_turn"

[capacity]
auto_probe = "idle"
gpus = ["GPU-e97ced9a-8975-3c69-2ee4-b5506c58b591"]

[model_storage.locations]
qwen4-standard = "/models/qwen"

[mcp.servers.tools]
transport = "streamable_http"
url = "http://127.0.0.1:1/mcp"
connection_scope = "chat"

[extensions.example]
command = "/bin/true"

[tools]
default = ["read", "grep"]
exclude = ["mcp__github__*"]

[providers.claude]
enabled = "off"

[security]
untrusted_content = "prompt"
"#;
        let mut settings = Settings::from_toml(&document).unwrap();
        let mut managed = crate::settings::ManagedOmlxSettings::new("/bin/python".into());
        managed.os_reserve_percent = 30;
        managed
            .dflash
            .insert("muse-glimmer-1-5-qad-abliterated".into(), false);
        settings.execution = crate::settings::ExecutionSettings::ManagedOmlx(managed);
        settings.capacity.plan = Some(crate::capacity::elastic::CapacityPlanSettings::rows(
            4, 131_072,
        ));
        settings.context.reconstruction_tokens = Some(24_576);
        settings.context.recent_tool_tokens = Some(4_096);
        settings
    }

    /// The fields serde's derive lists for `Settings`, so the test below sees
    /// a new field even when nothing else names it.
    fn settings_fields() -> &'static [&'static str] {
        use serde::de::{Deserialize, Error, Visitor, value::Error as Failure};
        struct Fields(std::cell::Cell<&'static [&'static str]>);
        impl<'de> serde::Deserializer<'de> for &Fields {
            type Error = Failure;
            fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Failure> {
                Err(Failure::custom("only the settings struct is read"))
            }
            fn deserialize_struct<V: Visitor<'de>>(
                self,
                _: &'static str,
                fields: &'static [&'static str],
                _: V,
            ) -> Result<V::Value, Failure> {
                self.0.set(fields);
                Err(Failure::custom("fields recorded"))
            }
            serde::forward_to_deserialize_any! {
                bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
                bytes byte_buf option unit unit_struct newtype_struct seq tuple
                tuple_struct map enum identifier ignored_any
            }
        }
        let fields = Fields(std::cell::Cell::new(&[]));
        assert!(Settings::deserialize(&fields).is_err());
        fields.0.get()
    }

    /// The class docs/development.md gives each settings field. Swapping a
    /// class in `APPLY_CLASSES` must fail a test, so this list repeats it.
    const DOCUMENTED: &[(&str, ApplyClass)] = &[
        ("auto_update", ApplyClass::Client),
        ("external_editor", ApplyClass::Client),
        ("appearance", ApplyClass::Client),
        ("theme_paths", ApplyClass::Client),
        ("lightpanda", ApplyClass::Immediate),
        ("tools", ApplyClass::Immediate),
        ("default_project_trust", ApplyClass::Immediate),
        ("security", ApplyClass::Immediate),
        ("agents", ApplyClass::NextUse),
        ("mcp", ApplyClass::NextUse),
        ("extensions", ApplyClass::NextUse),
        ("prompt_paths", ApplyClass::NextUse),
        ("providers", ApplyClass::NextUse),
        ("pirate_face_fallback", ApplyClass::NextUse),
        ("system_prompt", ApplyClass::NextTurn),
        ("skills", ApplyClass::NextTurn),
        ("execution", ApplyClass::DaemonStart),
        ("capacity", ApplyClass::DaemonStart),
        ("model_storage", ApplyClass::DaemonStart),
        ("lightpanda_executable", ApplyClass::DaemonStart),
        ("lightpanda_idle_timeout_seconds", ApplyClass::DaemonStart),
        ("context", ApplyClass::NextTurn),
        ("thinking", ApplyClass::NextTurn),
        ("reasoning", ApplyClass::NextUse),
        ("goals", ApplyClass::NextUse),
        ("ui", ApplyClass::Client),
        ("images", ApplyClass::NextUse),
        ("retry", ApplyClass::NextUse),
        ("steering_mode", ApplyClass::NextUse),
        ("follow_up_mode", ApplyClass::NextUse),
    ];

    /// Keys inside a field that have a row of their own, with the class
    /// docs/development.md gives them.
    const DOCUMENTED_NESTED: &[(&str, ApplyClass)] = &[
        ("agents.encourage_side_agents", ApplyClass::NextUse),
        ("agents.job_reminder_minutes", ApplyClass::NextUse),
        ("agents.mail", ApplyClass::NextUse),
        ("agents.permissions", ApplyClass::Immediate),
        ("capacity.gpus", ApplyClass::NextUse),
        ("capacity.plan", ApplyClass::NextUse),
        ("context.reconstruction_tokens", ApplyClass::NextTurn),
        ("context.recent_tool_tokens", ApplyClass::NextTurn),
        ("execution.os_reserve_percent", ApplyClass::DaemonStart),
        ("execution.dflash", ApplyClass::DaemonStart),
        ("images.auto_resize", ApplyClass::Unused),
    ];

    #[test]
    fn every_settings_field_has_a_row_with_its_documented_class() {
        let mut fields: Vec<&str> = settings_fields()
            .iter()
            .copied()
            .filter(|field| !matches!(*field, "schema_version" | "revision"))
            .collect();
        fields.sort_unstable();
        let (nested, top): (Vec<&str>, Vec<&str>) = APPLY_CLASSES
            .iter()
            .map(|(path, _)| *path)
            .partition(|path| path.contains('.'));
        let mut rows = top;
        rows.sort_unstable();
        assert_eq!(rows, fields, "every field needs exactly one row");
        let mut documented: Vec<&str> = DOCUMENTED.iter().map(|(path, _)| *path).collect();
        documented.sort_unstable();
        assert_eq!(documented, fields, "every field needs a documented class");
        for (field, class) in DOCUMENTED.iter().chain(DOCUMENTED_NESTED) {
            let path: Vec<String> = field.split('.').map(str::to_owned).collect();
            assert_eq!(class_of(&path), *class, "{field}");
        }
        let mut nested = nested;
        nested.sort_unstable();
        let mut documented: Vec<&str> = DOCUMENTED_NESTED.iter().map(|(key, _)| *key).collect();
        documented.sort_unstable();
        assert_eq!(
            nested, documented,
            "every nested row needs a documented class"
        );

        // `populated` changes every field, and each change has the class of
        // the longest documented entry that covers it.
        let changes = changes(&Settings::default(), &populated()).unwrap();
        let mut changed = Vec::new();
        let mut changed_nested = Vec::new();
        for change in &changes {
            let keys = toml_edit::Key::parse(&change.path).unwrap();
            let keys: Vec<&str> = keys.iter().map(|key| key.get()).collect();
            let field = keys[0];
            let (entry, class) = DOCUMENTED
                .iter()
                .chain(DOCUMENTED_NESTED)
                .filter(|(entry, _)| {
                    let entry: Vec<&str> = entry.split('.').collect();
                    entry.len() <= keys.len() && entry.iter().zip(&keys).all(|(a, b)| a == b)
                })
                .max_by_key(|(entry, _)| entry.split('.').count())
                .unwrap();
            assert_eq!(change.class, *class, "{}", change.path);
            if entry.contains('.') {
                changed_nested.push(*entry);
            }
            changed.push(field.to_owned());
        }
        changed_nested.sort_unstable();
        changed_nested.dedup();
        assert_eq!(
            changed_nested, nested,
            "populated() must set every nested row"
        );
        changed.sort_unstable();
        changed.dedup();
        assert_eq!(changed, fields, "populated() must set every field");
    }

    #[test]
    fn classes_follow_the_longest_entry_and_unknown_paths_wait_for_a_restart() {
        let path = |text: &str| -> Vec<String> { text.split('.').map(str::to_owned).collect() };
        assert_eq!(class_of(&path("skills.codex")), ApplyClass::NextTurn);
        assert_eq!(class_of(&path("system_prompt")), ApplyClass::NextTurn);
        assert_eq!(
            class_of(&path("mcp.servers.x.enabled")),
            ApplyClass::NextUse
        );
        assert_eq!(
            class_of(&path("mcp.servers.x.connection_scope")),
            ApplyClass::NextUse
        );
        assert_eq!(class_of(&path("ui.tui_mode")), ApplyClass::Client);
        assert_eq!(class_of(&path("images.block_images")), ApplyClass::NextUse);
        assert_eq!(class_of(&path("images.auto_resize")), ApplyClass::Unused);
        assert_eq!(class_of(&path("steering_mode")), ApplyClass::NextUse);
        assert_eq!(class_of(&path("follow_up_mode")), ApplyClass::NextUse);
        assert_eq!(
            class_of(&path("context.reserve_tokens")),
            ApplyClass::NextTurn
        );
        assert_eq!(class_of(&path("thinking.default")), ApplyClass::NextTurn);
        assert_eq!(
            class_of(&path("goals.resume_after_restart")),
            ApplyClass::NextUse
        );
        assert_eq!(
            class_of(&path("thinking.models.local-qwen4")),
            ApplyClass::NextTurn
        );
        assert_eq!(class_of(&path("appearance.theme")), ApplyClass::Client);
        assert_eq!(class_of(&path("theme_paths")), ApplyClass::Client);
        assert_eq!(
            class_of(&path("lightpanda_executable")),
            ApplyClass::DaemonStart
        );
        assert_eq!(class_of(&path("lightpanda")), ApplyClass::Immediate);
        assert_eq!(class_of(&path("unknown_table.x")), ApplyClass::DaemonStart);
        // A chat reads `[providers]` again at every model request.
        assert_eq!(
            class_of(&path("providers.claude.enabled")),
            ApplyClass::NextUse
        );
        assert!(ApplyClass::DaemonStart > ApplyClass::NextTurn);
        assert!(ApplyClass::NextTurn > ApplyClass::NextUse);
        assert!(ApplyClass::NextUse > ApplyClass::Immediate);
        assert!(ApplyClass::Immediate > ApplyClass::Client);
        assert!(ApplyClass::Client > ApplyClass::Unused);
    }

    #[test]
    fn a_rows_pin_applies_on_the_next_launch() {
        let before = Settings {
            execution: crate::settings::ExecutionSettings::ManagedOmlx(
                crate::settings::ManagedOmlxSettings::new("/bin/python".into()),
            ),
            ..Settings::default()
        };
        let mut after = before.clone();
        after.capacity.plan = Some(crate::capacity::elastic::CapacityPlanSettings::rows(
            4, 131_072,
        ));
        let found = changes(&before, &after).unwrap();
        assert!(!found.is_empty());
        assert!(
            found
                .iter()
                .all(|change| change.path.starts_with("capacity.plan.")
                    && change.class == ApplyClass::NextUse
                    && applies_live(change, false))
        );
        assert!(restart_pending(&before, &after).unwrap().is_empty());
    }

    /// Choosing GPUs takes effect at the next engine launch, so it is saved
    /// live and no restart is pending, while the rest of `[capacity]`
    /// still waits for the daemon to start.
    #[test]
    fn the_gpu_choice_applies_at_the_next_use_and_the_rest_of_capacity_at_a_restart() {
        let path = |text: &str| -> Vec<String> { text.split('.').map(str::to_owned).collect() };
        assert_eq!(class_of(&path("capacity.gpus")), ApplyClass::NextUse);
        assert_eq!(
            class_of(&path("capacity.auto_probe")),
            ApplyClass::DaemonStart
        );
        let before = Settings::default();
        let mut after = before.clone();
        after.capacity.gpus =
            crate::capacity::host::GpuChoice::listed(["GPU-e97ced9a-8975-3c69-2ee4-b5506c58b591"]);
        let found = changes(&before, &after).unwrap();
        assert_eq!(paths(&found), [("capacity.gpus", ApplyClass::NextUse)]);
        assert!(restart_pending(&before, &after).unwrap().is_empty());
        assert!(applies_live(&found[0], false));
        after.capacity.auto_probe = quip_types::AutoProbe::Idle;
        assert_eq!(
            restart_pending(&before, &after).unwrap(),
            ["capacity.auto_probe"]
        );
    }

    #[test]
    fn gpu_limits_change_as_one_setting_in_both_directions() {
        use crate::capacity::host::GpuChoice;
        let first = "GPU-e97ced9a-8975-3c69-2ee4-b5506c58b591";
        let second = "GPU-f3a81c52-1d2e-4f7a-9c11-2e5d6f708192";
        let mut before = Settings::default();
        for choice in [
            GpuChoice::budgets([(first.to_owned(), 75), (second.to_owned(), 100)].into()),
            GpuChoice::budgets([(first.to_owned(), 60), (second.to_owned(), 100)].into()),
            GpuChoice::listed([second]),
            GpuChoice::budgets([(second.to_owned(), 70)].into()),
            GpuChoice::All,
        ] {
            let mut after = before.clone();
            after.capacity.gpus = choice;
            let changed = changes(&before, &after).unwrap();
            assert_eq!(paths(&changed), [("capacity.gpus", ApplyClass::NextUse)]);
            assert_eq!(
                before.with_changes(&before, &after, |_| true).unwrap(),
                after
            );
            assert!(changes(&after, &after).unwrap().is_empty());
            before = after;
        }
    }

    #[test]
    fn blocking_images_applies_at_the_next_request_and_auto_resize_is_only_saved() {
        let before = Settings::default();
        let mut after = before.clone();
        after.images.block_images = true;
        let found = changes(&before, &after).unwrap();
        assert_eq!(
            paths(&found),
            [("images.block_images", ApplyClass::NextUse)]
        );
        assert_eq!(activation(&found), "next_use");
        assert!(restart_pending(&before, &after).unwrap().is_empty());

        after.images.auto_resize = false;
        let found = changes(&before, &after).unwrap();
        assert_eq!(
            paths(&found),
            [
                ("images.auto_resize", ApplyClass::Unused),
                ("images.block_images", ApplyClass::NextUse),
            ]
        );
        assert!(restart_pending(&before, &after).unwrap().is_empty());
    }

    /// The slash menu's skill switch and copy on select are the terminal's,
    /// under the `ui` row.
    #[test]
    fn the_menus_skill_switch_and_copy_on_select_apply_in_the_terminal() {
        let before = Settings::default();
        let mut after = before.clone();
        after.ui.skill_commands = false;
        after.ui.copy_on_select = false;
        let found = changes(&before, &after).unwrap();
        assert_eq!(
            paths(&found),
            [
                ("ui.skill_commands", ApplyClass::Client),
                ("ui.copy_on_select", ApplyClass::Client),
            ]
        );
        assert_eq!(activation(&found), "client");
        assert!(restart_pending(&before, &after).unwrap().is_empty());
    }

    /// The terminal applies its capability overrides and how it draws
    /// inline images.
    #[test]
    fn terminal_overrides_and_the_image_keys_apply_in_the_terminal() {
        let before = Settings::default();
        let mut after = before.clone();
        after.ui.terminal.hyperlinks = quip_types::AutoBool::On;
        after.ui.terminal.true_color = quip_types::AutoBool::Off;
        after.ui.terminal.images = quip_types::ImageProtocolPreference::Kitty;
        let found = changes(&before, &after).unwrap();
        assert_eq!(
            paths(&found),
            [
                ("ui.terminal.images", ApplyClass::Client),
                ("ui.terminal.hyperlinks", ApplyClass::Client),
                ("ui.terminal.true_color", ApplyClass::Client),
            ]
        );
        assert_eq!(activation(&found), "client");
        assert!(restart_pending(&before, &after).unwrap().is_empty());

        let mut after = before.clone();
        after.ui.terminal.show_images = false;
        after.ui.terminal.image_width_cells = 80;
        let found = changes(&before, &after).unwrap();
        assert_eq!(
            paths(&found),
            [
                ("ui.terminal.show_images", ApplyClass::Client),
                ("ui.terminal.image_width_cells", ApplyClass::Client),
            ]
        );
        assert_eq!(activation(&found), "client");
        assert!(restart_pending(&before, &after).unwrap().is_empty());
    }

    #[test]
    fn a_prompt_change_applies_at_the_next_turn_and_execution_at_the_next_start() {
        let before = Settings::default();
        let mut after = before.clone();
        after.system_prompt = "new".into();
        after.thinking.models.insert("qwen3.5".into(), "low".into());
        let found = changes(&before, &after).unwrap();
        assert_eq!(
            paths(&found),
            [
                ("system_prompt", ApplyClass::NextTurn),
                ("thinking.models.\"qwen3.5\"", ApplyClass::NextTurn),
            ]
        );
        assert_eq!(activation(&found), "next_turn");
        assert!(restart_pending(&before, &after).unwrap().is_empty());

        after.lightpanda_idle_timeout_seconds = 5;
        after.revision = 9;
        let found = changes(&before, &after).unwrap();
        assert_eq!(activation(&found), "next_daemon_start");
        assert_eq!(
            restart_pending(&before, &after).unwrap(),
            ["lightpanda_idle_timeout_seconds"]
        );
        assert!(changes(&after, &after).unwrap().is_empty());
        assert_eq!(activation(&[]), "none");
    }

    /// The default changes live only within a single managed backend.
    #[test]
    fn the_default_model_applies_at_the_next_turn_only_on_managed_engines() {
        use crate::settings::{
            ExecutionSettings, ExternalQwenSettings, ManagedLlamaSettings, ManagedOmlxSettings,
        };
        let path = |text: &str| -> Vec<String> { text.split('.').map(str::to_owned).collect() };
        assert_eq!(
            class_in(&path("execution.model"), Some("managed_omlx")),
            ApplyClass::NextTurn
        );
        for mode in [None, Some("external_qwen")] {
            assert_eq!(
                class_in(&path("execution.model"), mode),
                ApplyClass::DaemonStart,
                "{mode:?}"
            );
        }
        assert_eq!(
            class_in(&path("execution.instances"), Some("managed_omlx")),
            ApplyClass::DaemonStart
        );
        assert_eq!(
            class_in(&path("system_prompt"), Some("managed_omlx")),
            ApplyClass::NextTurn
        );
        assert_eq!(class_of(&path("execution.model")), ApplyClass::DaemonStart);

        let omlx = |model: &str, instances: Option<u32>| {
            let mut managed = ManagedOmlxSettings::new("/venv/bin/python".into());
            managed.model = model.into();
            managed.instances = instances.and_then(std::num::NonZeroU32::new);
            Settings {
                execution: ExecutionSettings::ManagedOmlx(managed),
                ..Settings::default()
            }
        };
        let before = omlx("qwen4-abliterated", None);
        let after = omlx("qwen4-standard", None);
        let found = changes(&before, &after).unwrap();
        assert_eq!(paths(&found), [("execution.model", ApplyClass::NextTurn)]);
        assert_eq!(activation(&found), "next_turn");
        assert!(restart_pending(&before, &after).unwrap().is_empty());
        assert!(applies_live(&found[0], true));
        assert!(!applies_live(&found[0], false));
        // The instance count still waits for the daemon to start.
        let both = omlx("qwen4-standard", Some(2));
        assert_eq!(
            restart_pending(&before, &both).unwrap(),
            ["execution.instances"]
        );

        let llama = |model: &str| Settings {
            execution: ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings {
                model: model.into(),
                ..ManagedLlamaSettings::default()
            }),
            ..Settings::default()
        };
        let linux = llama("qwen4-abliterated");
        let new_default = llama("qwen4-standard");
        let found = changes(&linux, &new_default).unwrap();
        assert_eq!(paths(&found), [("execution.model", ApplyClass::NextTurn)]);
        assert!(restart_pending(&linux, &new_default).unwrap().is_empty());
        assert!(
            restart_pending(&before, &new_default)
                .unwrap()
                .iter()
                .any(|path| path == "execution.model")
        );
        let external = |model: &str| Settings {
            execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
                model: model.into(),
                ..ExternalQwenSettings::default()
            }),
            ..Settings::default()
        };
        assert_eq!(
            restart_pending(&external("local-qwen4"), &external("other")).unwrap(),
            ["execution.model"]
        );
        // Moving to managed oMLX restarts, the model with the rest.
        let moved = changes(&external("local-qwen4"), &after).unwrap();
        assert!(
            moved
                .iter()
                .all(|change| change.class == ApplyClass::DaemonStart)
        );
        assert!(moved.iter().any(|change| change.path == "execution.model"));
    }

    #[test]
    fn a_tools_change_applies_at_the_next_check_without_a_restart() {
        let before = Settings::default();
        let mut after = before.clone();
        after.tools.exclude = vec!["bash".into()];
        let found = changes(&before, &after).unwrap();
        assert_eq!(paths(&found), [("tools.exclude", ApplyClass::Immediate)]);
        assert_eq!(activation(&found), "immediate");
        assert!(applies_live(&found[0], false));
        assert!(restart_pending(&before, &after).unwrap().is_empty());
        // Back to the defaults, the table is left out again: one change.
        let found = changes(&after, &before).unwrap();
        assert_eq!(paths(&found), [("tools.exclude", ApplyClass::Immediate)]);
    }

    /// The entries match whole keys, so `agents.permissions` covers its
    /// leaves and no other `[agents]` key.
    #[test]
    fn agent_permissions_have_their_own_class_within_agents() {
        let path = |text: &str| -> Vec<String> { text.split('.').map(str::to_owned).collect() };
        assert_eq!(
            class_of(&path("agents.permissions.shell")),
            ApplyClass::Immediate
        );
        assert_eq!(class_of(&path("agents.permissions")), ApplyClass::Immediate);
        for other in [
            "agents.max_depth",
            "agents.max_fan_out",
            "agents.root_fan_out",
            "agents.default_workspace",
            "agents.permissionsx",
        ] {
            assert_eq!(class_of(&path(other)), ApplyClass::NextUse, "{other}");
        }
    }

    /// T29. One save changes leaves of every live class and one read at
    /// startup. Each keeps its class, the slowest names the activation, and
    /// the settings editor's live part leaves the startup leaf for the rest,
    /// with the prompt when the daemon reads it only at startup.
    #[test]
    fn a_save_splits_into_its_live_leaves_and_those_read_at_startup() {
        let before = Settings::default();
        let mut after = before.clone();
        after.agents.permissions.shell = false;
        after.lightpanda = false;
        after.agents.max_depth = 5u16.try_into().unwrap();
        after.system_prompt = "new".into();
        after.lightpanda_idle_timeout_seconds = 5;
        let found = changes(&before, &after).unwrap();
        let mut sorted = paths(&found);
        sorted.sort_unstable();
        assert_eq!(
            sorted,
            [
                ("agents.max_depth", ApplyClass::NextUse),
                ("agents.permissions.shell", ApplyClass::Immediate),
                ("lightpanda", ApplyClass::Immediate),
                ("lightpanda_idle_timeout_seconds", ApplyClass::DaemonStart),
                ("system_prompt", ApplyClass::NextTurn),
            ]
        );
        assert_eq!(activation(&found), "next_daemon_start");
        assert_eq!(
            restart_pending(&before, &after).unwrap(),
            ["lightpanda_idle_timeout_seconds"]
        );

        // The live part the editor writes first, for a daemon that reads the
        // prompt at each turn and for one that reads it only at startup, and
        // the rest it saves after it.
        let restart = ("lightpanda_idle_timeout_seconds", ApplyClass::DaemonStart);
        for (reads_turn, slowest, rest) in [
            (true, "next_turn", vec![restart]),
            (
                false,
                "next_use",
                vec![restart, ("system_prompt", ApplyClass::NextTurn)],
            ),
        ] {
            let live = before
                .with_changes(&before, &after, |change| applies_live(change, reads_turn))
                .unwrap();
            assert_eq!(
                activation(&changes(&before, &live).unwrap()),
                slowest,
                "{reads_turn}"
            );
            assert!(restart_pending(&before, &live).unwrap().is_empty());
            let left = changes(&live, &after).unwrap();
            let mut left = paths(&left);
            left.sort_unstable();
            assert_eq!(left, rest, "{reads_turn}");
        }
    }

    /// T29. A daemon reports a restart only for the saved leaves it reads at
    /// startup, so live changes saved since it started leave it applied.
    #[test]
    fn only_leaves_read_at_startup_wait_for_a_restart() {
        let root = tempfile::tempdir().unwrap();
        let store = crate::settings::SettingsStore::open(root.path().join("config")).unwrap();
        let startup = store.initialize(Settings::default()).unwrap();
        let daemon = crate::settings::LiveSettings::new(crate::settings::SettingsBaseline::new(
            store.clone(),
            Some(startup.clone()),
            startup.settings.clone(),
        ));
        let state_of = |saved: &crate::settings::SettingsSnapshot| {
            let current = status(Some(daemon.status()));
            let started = record(&current, Some(startup.stamp.clone()));
            applied_state(Some(&saved.stamp), Some(&started), &current)
        };

        let mut settings = startup.settings.clone();
        settings.agents.permissions.shell = false;
        settings.lightpanda = false;
        settings.agents.max_depth = 5u16.try_into().unwrap();
        settings.system_prompt = "new".into();
        settings.lightpanda_idle_timeout_seconds = 5;
        let saved = store.update(&startup.stamp, settings.clone()).unwrap();
        assert_eq!(
            state_of(&saved),
            AppliedState::RestartRequired {
                paths: vec!["lightpanda_idle_timeout_seconds".into()]
            }
        );

        settings.lightpanda_idle_timeout_seconds = startup.settings.lightpanda_idle_timeout_seconds;
        let saved = store.update(&saved.stamp, settings).unwrap();
        assert_ne!(saved.settings.agents, startup.settings.agents);
        assert_eq!(state_of(&saved), AppliedState::AppliedLive);
    }

    /// A daemon run with overrides of `[execution]` reads the agent
    /// permissions from the file as any other does, so it reports them in
    /// effect, and still names its overrides.
    #[test]
    fn a_daemon_run_with_overrides_says_whether_the_changes_saved_since_are_in_effect() {
        let root = tempfile::tempdir().unwrap();
        let store = crate::settings::SettingsStore::open(root.path().join("config")).unwrap();
        let startup = store.initialize(Settings::default()).unwrap();
        let daemon = crate::settings::LiveSettings::new(crate::settings::SettingsBaseline::new(
            store.clone(),
            Some(startup.clone()),
            startup.settings.clone(),
        ));
        let state_of = |saved: &crate::settings::SettingsSnapshot| {
            let current = status(Some(daemon.status()));
            let started = AppliedSettings {
                has_overrides: true,
                ..record(&current, Some(startup.stamp.clone()))
            };
            assert!(started.ran_with_overrides());
            applied_state(Some(&saved.stamp), Some(&started), &current)
        };
        let applied = AppliedState::Overrides {
            changes_applied: true,
        };
        assert_eq!(state_of(&startup), applied);
        assert!(
            !applied.is_applied(),
            "the saved execution settings are not"
        );

        let mut settings = startup.settings.clone();
        settings.agents.permissions.shell = false;
        let saved = store.update(&startup.stamp, settings.clone()).unwrap();
        assert_eq!(state_of(&saved), applied);

        settings.lightpanda_idle_timeout_seconds = 5;
        let saved = store.update(&saved.stamp, settings).unwrap();
        assert_eq!(
            state_of(&saved),
            AppliedState::Overrides {
                changes_applied: false
            }
        );
    }

    #[test]
    fn a_daemon_started_without_a_file_has_no_overrides_unless_it_ran_with_them() {
        let defaults = super::super::digest(Settings::default().to_toml().unwrap().as_bytes());
        let stamp = SettingsStamp {
            revision: 0,
            digest: format!("sha256:{:064}", 0),
        };
        let current = status(Some(quip_types::LiveSettingsStatus {
            structural: None,
            hot: Some(stamp.to_revision()),
            restart_pending: Vec::new(),
            error: None,
        }));
        let plain = AppliedSettings {
            effective_digest: defaults,
            ..record(&current, None)
        };
        assert!(!plain.ran_with_overrides());
        // A file saved since startup, and no file then or now.
        assert_eq!(
            applied_state(Some(&stamp), Some(&plain), &current),
            AppliedState::AppliedLive
        );
        let older = status(None);
        let plain = AppliedSettings {
            daemon: older.identity.clone(),
            ..plain
        };
        assert_eq!(
            applied_state(None, Some(&plain), &older),
            AppliedState::Started
        );
        let overridden = record(&current, None);
        assert!(overridden.ran_with_overrides());
        assert_eq!(
            applied_state(Some(&stamp), Some(&overridden), &current),
            AppliedState::Overrides {
                changes_applied: true
            }
        );
    }

    #[test]
    fn writing_a_default_explicitly_is_not_a_change() {
        let root = tempfile::tempdir().unwrap();
        let store = crate::settings::SettingsStore::open(root.path().join("config")).unwrap();
        let before = store.initialize(Settings::default()).unwrap();
        let explicit = before.toml.replace(
            "revision = 0\n",
            "revision = 0\nauto_update = true\nlightpanda = true\nlightpanda_idle_timeout_seconds = 60\n",
        ) + "\n[ui]\nautocomplete_max_visible = 5\n\n[context]\nauto_compaction = true\n\n[agents]\n";
        let after = store.update_document(&before.stamp, &explicit).unwrap();
        assert!(after.toml.contains("autocomplete_max_visible = 5"));
        assert!(after.toml.contains("lightpanda = true"));
        assert!(
            changes(&before.settings, &after.settings)
                .unwrap()
                .is_empty()
        );

        // The same document with one value away from its default changes it.
        let moved = store
            .update_document(
                &after.stamp,
                &explicit.replace(
                    "autocomplete_max_visible = 5",
                    "autocomplete_max_visible = 6",
                ),
            )
            .unwrap();
        assert_eq!(
            paths(&changes(&after.settings, &moved.settings).unwrap()),
            [("ui.autocomplete_max_visible", ApplyClass::Client)]
        );
    }

    fn status(settings: Option<quip_types::LiveSettingsStatus>) -> LifecycleStatus {
        LifecycleStatus {
            identity: quip_types::DaemonIdentity {
                instance_id: quip_types::CommandId::new(),
                pid: 7,
                state_dir: "/state".into(),
                config_dir: "/config".into(),
                executable: "/bin/quip".into(),
                service_id: None,
            },
            generation: 0,
            admission_open: true,
            operation: None,
            settings,
            goals_paused_at_startup: 0,
            update_busy: false,
        }
    }

    fn record(status: &LifecycleStatus, captured: Option<SettingsStamp>) -> AppliedSettings {
        AppliedSettings {
            application: "strapon".into(),
            schema_version: crate::settings::APPLIED_RECORD_VERSION,
            state_dir: "/state".into(),
            config_dir: "/config".into(),
            daemon: status.identity.clone(),
            has_overrides: captured.is_none(),
            captured,
            effective_digest: format!("sha256:{}", "0".repeat(64)),
            applied_at_ms: 1,
        }
    }

    #[test]
    fn the_applied_state_reads_both_the_startup_and_the_live_revision() {
        let stamp = |revision: u64| SettingsStamp {
            revision,
            digest: format!("sha256:{revision:064}"),
        };
        let live = |hot: u64, restart: &[&str], error: Option<&str>| {
            Some(quip_types::LiveSettingsStatus {
                structural: Some(stamp(1).to_revision()),
                hot: Some(stamp(hot).to_revision()),
                restart_pending: restart.iter().map(|path| (*path).to_owned()).collect(),
                error: error.map(str::to_owned),
            })
        };
        let older = status(None);
        let started = record(&older, Some(stamp(1)));
        assert_eq!(
            applied_state(Some(&stamp(1)), Some(&started), &older),
            AppliedState::Started
        );
        // A daemon without live settings applies a later save only at start.
        assert_eq!(
            applied_state(Some(&stamp(2)), Some(&started), &older),
            AppliedState::Pending
        );
        let current = status(live(2, &[], None));
        let started = record(&current, Some(stamp(1)));
        let state = applied_state(Some(&stamp(2)), Some(&started), &current);
        assert_eq!(state, AppliedState::AppliedLive);
        assert!(state.is_applied());
        assert_eq!(
            applied_state(Some(&stamp(3)), Some(&started), &current),
            AppliedState::Pending
        );
        let restart = status(live(2, &["execution.model"], None));
        let started = record(&restart, Some(stamp(1)));
        assert_eq!(
            applied_state(Some(&stamp(2)), Some(&started), &restart),
            AppliedState::RestartRequired {
                paths: vec!["execution.model".into()]
            }
        );
        let invalid = status(live(1, &[], Some("invalid settings: x")));
        let started = record(&invalid, Some(stamp(1)));
        assert!(matches!(
            applied_state(Some(&stamp(2)), Some(&started), &invalid),
            AppliedState::Invalid { .. }
        ));
        let overrides = record(&current, None);
        assert_eq!(
            applied_state(Some(&stamp(1)), Some(&overrides), &current),
            AppliedState::Overrides {
                changes_applied: false
            }
        );
        // Without a readable saved file, the daemon's error explains it.
        let removed = status(live(1, &[], Some("the settings file was removed")));
        let started = record(&removed, Some(stamp(1)));
        assert_eq!(
            applied_state(None, Some(&started), &removed),
            AppliedState::Invalid {
                error: "the settings file was removed".into()
            }
        );
        // A daemon without live settings reports no error to show.
        assert_eq!(
            applied_state(None, Some(&record(&older, Some(stamp(1)))), &older),
            AppliedState::Pending
        );
        let other = status(live(2, &[], None));
        assert_eq!(
            applied_state(Some(&stamp(2)), Some(&started), &other),
            AppliedState::Unrecorded
        );
        assert_eq!(
            applied_state(Some(&stamp(2)), None, &other),
            AppliedState::Unrecorded
        );
    }
}
