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
    ("lightpanda", ApplyClass::NextUse),
    ("agents", ApplyClass::NextUse),
    ("mcp", ApplyClass::NextUse),
    ("extensions", ApplyClass::NextUse),
    ("prompt_paths", ApplyClass::NextUse),
    ("system_prompt", ApplyClass::NextTurn),
    ("skills", ApplyClass::NextTurn),
    ("execution", ApplyClass::DaemonStart),
    ("model_storage", ApplyClass::DaemonStart),
    ("lightpanda_executable", ApplyClass::DaemonStart),
    ("lightpanda_idle_timeout_seconds", ApplyClass::DaemonStart),
    ("context", ApplyClass::Unused),
    ("thinking", ApplyClass::Unused),
    ("goals", ApplyClass::Unused),
    ("ui", ApplyClass::Unused),
    ("images", ApplyClass::Unused),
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

/// The class of a settings path given as keys.
pub fn class_of(path: &[String]) -> ApplyClass {
    explicit_class(path).unwrap_or(ApplyClass::DaemonStart)
}

/// One changed leaf. `path` is a dotted TOML key, quoted where needed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SettingsChange {
    pub path: String,
    pub class: ApplyClass,
}

/// Every leaf that differs between two settings, in document order. A value
/// equal to its default counts as set, so writing a default explicitly is not
/// a change. `schema_version` and `revision` are never changes.
pub fn changes(before: &Settings, after: &Settings) -> SettingsResult<Vec<SettingsChange>> {
    // A new settings field fails to compile here until it has an entry in
    // `APPLY_CLASSES`. A test checks that every entry names a field.
    let Settings {
        schema_version: _,
        revision: _,
        auto_update: _,
        execution: _,
        system_prompt: _,
        prompt_paths: _,
        external_editor: _,
        appearance: _,
        skills: _,
        agents: _,
        model_storage: _,
        mcp: _,
        extensions: _,
        context: _,
        thinking: _,
        goals: _,
        ui: _,
        images: _,
        lightpanda: _,
        lightpanda_executable: _,
        lightpanda_idle_timeout_seconds: _,
    } = after;
    let before = settings_for_merge(before)?;
    let after = settings_for_merge(after)?;
    let mut changes = Vec::new();
    diff(
        &mut Vec::new(),
        Some(before.as_item()),
        Some(after.as_item()),
        &mut changes,
    );
    Ok(changes)
}

/// The changed paths that take effect only at the next daemon start.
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

fn diff(
    path: &mut Vec<String>,
    before: Option<&Item>,
    after: Option<&Item>,
    changes: &mut Vec<SettingsChange>,
) {
    let tables = (
        before.map(Item::as_table_like),
        after.map(Item::as_table_like),
    );
    let (before_table, after_table) = match tables {
        (Some(None), _) | (_, Some(None)) => {
            if before.map(rendered) != after.map(rendered) {
                record(path, changes);
            }
            return;
        }
        (before, after) => (before.flatten(), after.flatten()),
    };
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
            changes,
        );
        path.pop();
    }
}

fn record(path: &[String], changes: &mut Vec<SettingsChange>) {
    changes.push(SettingsChange {
        path: render(path),
        class: class_of(path),
    });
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
    /// The daemon runs with command-line overrides of the saved settings.
    Overrides,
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
    if record.ran_with_overrides() {
        return AppliedState::Overrides;
    }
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
external_editor = "editor"
lightpanda = false
lightpanda_executable = "/bin/lightpanda"
lightpanda_idle_timeout_seconds = 120
"#,
        ) + r#"
[appearance]
hide_thinking = true

[skills]
codex = false

[agents]
max_depth = 5

[model_storage.locations]
qwen4-standard = "/models/qwen"

[mcp.servers.tools]
transport = "streamable_http"
url = "http://127.0.0.1:1/mcp"

[extensions.example]
command = "/bin/true"
"#;
        let mut settings = Settings::from_toml(&document).unwrap();
        settings.execution = crate::settings::ExecutionSettings::ExternalQwen(Default::default());
        settings
    }

    #[test]
    fn every_settings_field_has_exactly_the_class_its_entry_names() {
        let settings = populated();
        let changes = changes(&Settings::default(), &settings).unwrap();
        let mut fields: Vec<&str> = changes
            .iter()
            .map(|change| change.path.split('.').next().unwrap())
            .collect();
        fields.dedup();
        for change in &changes {
            let keys: Vec<String> = toml_edit::Key::parse(&change.path)
                .unwrap()
                .into_iter()
                .map(|key| key.get().to_owned())
                .collect();
            assert!(
                explicit_class(&keys).is_some(),
                "{} has no apply class",
                change.path
            );
        }
        let mut entries: Vec<&str> = APPLY_CLASSES.iter().map(|(path, _)| *path).collect();
        entries.sort_unstable();
        fields.sort_unstable();
        fields.dedup();
        assert_eq!(fields, entries, "every entry must name a settings field");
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
        assert_eq!(class_of(&path("ui.tui_mode")), ApplyClass::Unused);
        assert_eq!(class_of(&path("appearance.theme")), ApplyClass::Client);
        assert_eq!(
            class_of(&path("lightpanda_executable")),
            ApplyClass::DaemonStart
        );
        assert_eq!(class_of(&path("lightpanda")), ApplyClass::NextUse);
        assert_eq!(class_of(&path("providers.x")), ApplyClass::DaemonStart);
        assert!(ApplyClass::DaemonStart > ApplyClass::NextTurn);
        assert!(ApplyClass::NextTurn > ApplyClass::NextUse);
        assert!(ApplyClass::Client > ApplyClass::Unused);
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
                ("thinking.models.\"qwen3.5\"", ApplyClass::Unused),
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
            AppliedState::Overrides
        );
    }

    #[test]
    fn writing_a_default_explicitly_is_not_a_change() {
        let before = Settings::default();
        let mut after = before.clone();
        after.ui.autocomplete_max_visible = 5;
        after.context.auto_compaction = true;
        assert!(changes(&before, &after).unwrap().is_empty());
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
            AppliedState::Overrides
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
