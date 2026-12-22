//! ACP v1 configuration for a single native agent session, separate from replay.
//!
//! The caller handles bounded JSON-RPC framing, request correlation and session
//! consent. Feed matching results and notifications in receive order. Advertise
//! no optional boolean capability. This module sends nothing and infers no
//! context or output limits from labels, option IDs or metadata.

use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use unicode_normalization::UnicodeNormalization;

// Local UI and memory limits only.
const MAX_CONTROLS: usize = 64;
const MAX_GROUPS: usize = 64;
const MAX_CHOICES: usize = 512;
const MAX_ID_BYTES: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigError {
    InvalidSession,
    InvalidSnapshot,
    Busy,
    StaleSelection,
    UnexpectedResult,
    Unconfirmed,
}

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidSession => "Check the agent session before changing settings.",
            Self::InvalidSnapshot => "The agent returned an invalid list of settings.",
            Self::Busy => "Wait for the pending setting change.",
            Self::StaleSelection => "The available choices changed. Choose again.",
            Self::UnexpectedResult => "This response does not match the pending setting change.",
            Self::Unconfirmed => {
                "The agent did not confirm the change. Review the current settings."
            }
        })
    }
}

impl std::error::Error for ConfigError {}

/// Presentation hints. Never use a category to identify a setting on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    Model,
    ThoughtLevel,
    ModelConfig,
    Speed,
    Mode,
    Other,
}

pub struct Select {
    id: String,
    pub category: Category,
    pub name: String,
    pub description: Option<String>,
    pub groups: Vec<Group>,
}

pub struct Group {
    /// A flat select has one group with no heading.
    pub name: Option<String>,
    pub choices: Vec<Choice>,
}

pub struct Choice {
    value: String,
    pub name: String,
    pub description: Option<String>,
    pub current: bool,
    pub selection: Selection,
}

/// An opaque handle for a specific choice on a specific screen. Clone when
/// rendering. Every full replacement invalidates all previous handles.
#[derive(Clone)]
pub struct Selection(Arc<()>);

/// Retain with the outbound request until the dispatcher receives its result.
pub struct Change {
    selection: Selection,
    params: Value,
}

impl Change {
    /// Parameters for session/set_config_option. Private wire data, never log it.
    pub fn params(&self) -> &Value {
        &self.params
    }
}

#[derive(Default)]
struct Snapshot {
    controls: Vec<Select>,
    invalid: usize,
}

pub struct SessionOptions<F> {
    session_id: String,
    sensitive: F,
    snapshot: Snapshot,
    pending: Option<Selection>,
}

impl<F: Fn(&str) -> bool> SessionOptions<F> {
    /// Read the session/new result. Supply a local secret detector for all
    /// display strings. No credentials or state are discovered here.
    pub fn from_new(result: &Value, sensitive: F) -> Result<Self, ConfigError> {
        let session_id = identifier(&result["sessionId"]).ok_or(ConfigError::InvalidSession)?;
        let mut state = Self {
            session_id: session_id.into(),
            sensitive,
            snapshot: Snapshot::default(),
            pending: None,
        };
        if !result["configOptions"].is_null() {
            state.replace(result)?;
        }
        Ok(state)
    }

    /// Retains agent order, including repeated categories and custom settings.
    pub fn controls(&self) -> &[Select] {
        &self.snapshot.controls
    }

    /// Show a warning for omitted malformed selects. Unsupported types are skipped.
    pub fn invalid_controls(&self) -> usize {
        self.snapshot.invalid
    }

    pub fn pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Accept session/update parameters. Ignore unrelated update kinds.
    pub fn notify(&mut self, params: &Value) -> Result<bool, ConfigError> {
        if params["sessionId"].as_str() != Some(&self.session_id) {
            return Err(ConfigError::InvalidSession);
        }
        let update = &params["update"];
        // The legacy mode notification has no replacement options. Expire
        // selections and prompt approvals until the user can review again.
        if update["sessionUpdate"] == "current_mode_update" {
            self.snapshot = Snapshot::default();
            if identifier(&update["currentModeId"]).is_none() {
                return Err(ConfigError::InvalidSnapshot);
            }
            return Ok(true);
        }
        if update["sessionUpdate"] != "config_option_update" {
            return Ok(false);
        }
        self.replace(update)?;
        Ok(true)
    }

    /// Resolve a selection against the current snapshot immediately before send.
    pub fn begin(&mut self, selection: &Selection) -> Result<Change, ConfigError> {
        if self.pending() {
            return Err(ConfigError::Busy);
        }
        for control in &self.snapshot.controls {
            if let Some(choice) = control
                .choices()
                .find(|c| Arc::ptr_eq(&selection.0, &c.selection.0))
            {
                let params = json!({
                    "sessionId": self.session_id,
                    "configId": control.id,
                    "value": choice.value,
                });
                self.pending = Some(selection.clone());
                return Ok(Change {
                    selection: selection.clone(),
                    params,
                });
            }
        }
        Err(ConfigError::StaleSelection)
    }

    /// Pass the matching set result, or None on error or lost acknowledgement.
    /// A missing or malformed snapshot disables selection until a fresh update.
    /// A valid response is authoritative even if the requested value wasn't set.
    pub fn finish(&mut self, change: &Change, result: Option<&Value>) -> Result<(), ConfigError> {
        if !self
            .pending
            .as_ref()
            .is_some_and(|key| Arc::ptr_eq(&key.0, &change.selection.0))
        {
            return Err(ConfigError::UnexpectedResult);
        }
        self.pending = None;
        let Some(result) = result else {
            self.snapshot = Snapshot::default();
            return Err(ConfigError::Unconfirmed);
        };
        self.replace(result)?;
        if self.controls().iter().any(|control| {
            change.params["configId"] == control.id
                && control
                    .choices()
                    .any(|c| c.current && change.params["value"] == c.value)
        }) {
            Ok(())
        } else {
            Err(ConfigError::Unconfirmed)
        }
    }

    fn replace(&mut self, result: &Value) -> Result<(), ConfigError> {
        self.snapshot = Snapshot::default();
        let items = result["configOptions"]
            .as_array()
            .filter(|list| list.len() <= MAX_CONTROLS)
            .ok_or(ConfigError::InvalidSnapshot)?;
        let mut ids = HashSet::new();
        let mut duplicates = HashSet::new();
        for id in items.iter().filter_map(|item| identifier(&item["id"])) {
            if !ids.insert(id) {
                duplicates.insert(id);
            }
        }
        for item in items.iter().filter(|item| item["type"] == "select") {
            let Some(select) =
                parse_select(item, &self.sensitive).filter(|s| !duplicates.contains(s.id.as_str()))
            else {
                self.snapshot.invalid += 1;
                continue;
            };
            self.snapshot.controls.push(select);
        }
        Ok(())
    }
}

impl Select {
    fn choices(&self) -> impl Iterator<Item = &Choice> {
        self.groups.iter().flat_map(|g| &g.choices)
    }
}

fn identifier(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| {
        s.len() <= MAX_ID_BYTES && !s.trim().is_empty() && !s.chars().any(char::is_control)
    })
}

fn unsafe_char(c: char) -> bool {
    c.is_control()
        || matches!(c,
            '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{feff}'
        )
}

fn label(value: &Value, max: usize, sensitive: &impl Fn(&str) -> bool) -> Option<String> {
    let text = value.as_str()?;
    if text.len() > max || text.trim().is_empty() || text.chars().any(unsafe_char) {
        return None;
    }
    let display: String = text.trim().nfc().collect();
    if sensitive(text) || (display != text && sensitive(&display)) {
        return None;
    }
    Some(display)
}

fn name(item: &Value, sensitive: &impl Fn(&str) -> bool) -> Option<String> {
    if !matches!(item["_meta"], Value::Null | Value::Object(_)) {
        return None;
    }
    label(&item["name"], 256, sensitive)
}

fn description(item: &Value, sensitive: &impl Fn(&str) -> bool) -> Option<Option<String>> {
    match &item["description"] {
        Value::Null => Some(None),
        Value::String(text) if text.is_empty() => Some(None),
        value => label(value, 1024, sensitive).map(Some),
    }
}

fn parse_select(item: &Value, sensitive: &impl Fn(&str) -> bool) -> Option<Select> {
    let id = identifier(&item["id"])?;
    let current = identifier(&item["currentValue"])?;
    let category = match &item["category"] {
        Value::Null => Category::Other,
        value => match value.as_str()? {
            "model" => Category::Model,
            "thought_level" => Category::ThoughtLevel,
            "model_config" => Category::ModelConfig,
            "speed" => Category::Speed,
            "mode" => Category::Mode,
            _ => Category::Other,
        },
    };
    let mut values = HashSet::new();
    let mut read_choices = |array: &[Value]| -> Option<Vec<Choice>> {
        if array.is_empty() || values.len() + array.len() > MAX_CHOICES {
            return None;
        }
        let mut labels = HashSet::new();
        array
            .iter()
            .map(|entry| {
                let value = identifier(&entry["value"])?;
                let name = name(entry, sensitive)?;
                if entry.get("group").is_some()
                    || entry.get("options").is_some()
                    || !values.insert(value.to_owned())
                    || !labels.insert(name.clone())
                {
                    return None;
                }
                Some(Choice {
                    value: value.into(),
                    name,
                    description: description(entry, sensitive)?,
                    current: current == value,
                    selection: Selection(Arc::new(())),
                })
            })
            .collect()
    };
    let options = item["options"].as_array()?;
    let mut groups = Vec::new();
    if options.first()?.get("group").is_some() {
        if options.len() > MAX_GROUPS {
            return None;
        }
        let mut ids = HashSet::new();
        let mut headings = HashSet::new();
        for entry in options {
            let name = name(entry, sensitive)?;
            if entry.get("value").is_some()
                || !ids.insert(identifier(&entry["group"])?)
                || !headings.insert(name.clone())
            {
                return None;
            }
            groups.push(Group {
                name: Some(name),
                choices: read_choices(entry["options"].as_array()?)?,
            });
        }
    } else {
        groups.push(Group {
            name: None,
            choices: read_choices(options)?,
        });
    }
    values.contains(current).then_some(Select {
        id: id.into(),
        category,
        name: name(item, sensitive)?,
        description: description(item, sensitive)?,
        groups,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(selected: &str) -> Value {
        json!({
            "type":"select", "category":"model", "id":"vendor/model:2",
            "name":"Model", "currentValue":selected,
            "options":[
                {"group":"quick","name":"Quick","options":[
                    {"value":"quick:0","name":"Small","description":"Fast"}
                ]},
                {"group":"full","name":"Full","options":[
                    {"value":"code / β","name":"Large","description":null}
                ]}
            ]
        })
    }

    fn effort() -> Value {
        json!({
            "type":"select","category":"thought_level","id":"detail",
            "name":"Reasoning","currentValue":"lo",
            "options":[{"value":"lo","name":"Low"},{"value":"hi","name":"High"}]
        })
    }

    fn settings(items: Value) -> SessionOptions<impl Fn(&str) -> bool> {
        SessionOptions::from_new(
            &json!({"sessionId":"session:1", "configOptions":items}),
            |text| text.contains("sensitive"),
        )
        .unwrap()
    }

    fn notification(items: Value) -> Value {
        json!({"sessionId":"session:1","update":{
            "sessionUpdate":"config_option_update","configOptions":items
        }})
    }

    #[test]
    fn grouped_model_change_replaces_effort_and_uses_only_offered_ids() {
        let mut state = settings(json!([model("quick:0"), effort()]));
        let model_control = &state.controls()[0];
        assert_eq!(model_control.category, Category::Model);
        assert_eq!(model_control.groups[0].name.as_deref(), Some("Quick"));
        let small = &model_control.groups[0].choices[0];
        assert_eq!(small.description.as_deref(), Some("Fast"));
        assert!(small.current);
        let large = &model_control.groups[1].choices[0];
        assert!(!large.current);
        let pick = large.selection.clone();
        let old_effort = state.controls()[1].groups[0].choices[1].selection.clone();
        let change = state.begin(&pick).unwrap();
        assert_eq!(
            change.params(),
            &json!({
                "sessionId":"session:1", "configId":"vendor/model:2", "value":"code / β"
            })
        );
        assert!(state.pending());
        assert_eq!(state.begin(&old_effort).err(), Some(ConfigError::Busy));
        assert!(state.controls()[0].groups[0].choices[0].current);
        let mut reduced = effort();
        reduced["options"].as_array_mut().unwrap().pop();
        let reply = json!({"configOptions":[model("code / β"),reduced]});
        state.finish(&change, Some(&reply)).unwrap();
        assert!(!state.pending());
        assert!(state.controls()[0].groups[1].choices[0].current);
        assert_eq!(state.controls()[1].category, Category::ThoughtLevel);
        assert_eq!(state.controls()[1].groups[0].choices.len(), 1);
        assert_eq!(
            state.begin(&old_effort).err(),
            Some(ConfigError::StaleSelection)
        );
        assert_eq!(state.begin(&pick).err(), Some(ConfigError::StaleSelection));
        state
            .notify(&notification(json!([model("code / β")])))
            .unwrap();
        assert_eq!(state.controls().len(), 1);
    }

    #[test]
    fn controls_are_optional_and_never_inferred_from_other_fields() {
        for start in [
            json!({"sessionId":"s","models":{"availableModels":["unavailable"]},"modes":{}}),
            json!({"sessionId":"s","configOptions":null,"_meta":{"contextTokens":512000}}),
            json!({"sessionId":"s","configOptions":[]}),
        ] {
            let state = SessionOptions::from_new(&start, |_| false).unwrap();
            assert!(state.controls().is_empty());
            assert_eq!(state.invalid_controls(), 0);
        }
    }

    #[test]
    fn order_and_custom_selects_survive_unknown_types_and_categories() {
        let mut offered = vec![
            json!({"id":"ignored","type":"range"}),
            json!({
                "id":"ignored2","type":"boolean","name":"Switch","currentValue":true
            }),
        ];
        for (index, cat) in [
            "mode",
            "model_config",
            "model_config",
            "speed",
            "_future",
            "",
        ]
        .iter()
        .enumerate()
        {
            let mut item = effort();
            item["id"] = json!(format!("setting-{index}"));
            item["name"] = json!(format!("Setting {index}"));
            item["description"] = json!("");
            if cat.is_empty() {
                item.as_object_mut().unwrap().remove("category");
            } else {
                item["category"] = json!(cat);
            }
            offered.push(item);
        }
        let mut state = settings(json!(offered));
        let categories: Vec<_> = state.controls().iter().map(|c| c.category).collect();
        assert_eq!(
            categories,
            [
                Category::Mode,
                Category::ModelConfig,
                Category::ModelConfig,
                Category::Speed,
                Category::Other,
                Category::Other
            ]
        );
        assert_eq!(state.invalid_controls(), 0);
        let custom = &state.controls()[5];
        assert_eq!(custom.name, "Setting 5");
        assert_eq!(custom.groups[0].name, None);
        let key = custom.groups[0].choices[1].selection.clone();
        let request = state.begin(&key).unwrap();
        assert_eq!(
            request.params(),
            &json!({
                "sessionId":"session:1", "configId":"setting-5", "value":"hi"
            })
        );
    }

    #[test]
    fn duplicate_ids_never_produce_ambiguous_requests() {
        for other in [effort(), json!({"id":"detail","type":"future"})] {
            let state = settings(json!([other, model("quick:0"), effort()]));
            assert_eq!(state.controls().len(), 1);
            assert_eq!(state.controls()[0].category, Category::Model);
            assert!(state.invalid_controls() > 0);
        }
    }

    #[test]
    fn invalid_flat_selects_are_unselectable_and_valid_neighbors_survive() {
        for (pointer, bad) in [
            ("/id", json!(" ")),
            ("/id", json!("a".repeat(MAX_ID_BYTES + 1))),
            ("/name", json!("sensitive")),
            ("/description", json!("sensitive")),
            ("/currentValue", json!("not-listed")),
            ("/currentValue", json!(true)),
            ("/category", json!(22)),
            ("/options", json!([])),
            ("/options/0/name", json!("High")),
            ("/options/0/name", json!("Bad\u{1b}[H")),
            ("/options/0/name", json!("Bad\u{202e}")),
            ("/options/0/name", json!("a".repeat(257))),
            ("/options/0/value", json!("hi")),
            ("/options/0/value", json!(null)),
            ("/options/0/value", json!("bad\nid")),
            ("/options/0", model("quick:0")["options"][0].clone()),
            ("/options/1", model("quick:0")["options"][1].clone()),
        ] {
            let mut bad_control = effort();
            bad_control["description"] = Value::Null;
            *bad_control.pointer_mut(pointer).unwrap() = bad;
            let state = settings(json!([bad_control, model("quick:0")]));
            assert_eq!(state.invalid_controls(), 1, "field {pointer}");
            assert_eq!(state.controls().len(), 1);
            assert_eq!(state.controls()[0].category, Category::Model);
        }
    }

    #[test]
    fn group_headers_values_and_counts_are_checked_across_the_select() {
        for (pointer, bad) in [
            ("/options/1/group", json!("quick")),
            ("/options/1/group", json!(null)),
            ("/options/1/name", json!("Quick")),
            ("/options/1/options", json!([])),
            ("/options/1/options/0/value", json!("quick:0")),
            ("/options/1/options/0/description", json!("sensitive")),
            (
                "/options/1/options/0",
                model("quick:0")["options"][1].clone(),
            ),
            ("/options/1/options", json!(vec![json!({}); MAX_CHOICES])),
            (
                "/options",
                json!(vec![model("quick:0")["options"][0].clone(); MAX_GROUPS + 1]),
            ),
        ] {
            let mut bad_control = model("quick:0");
            *bad_control.pointer_mut(pointer).unwrap() = bad;
            let state = settings(json!([bad_control]));
            assert_eq!(state.invalid_controls(), 1, "field {pointer}");
            assert!(state.controls().is_empty());
        }
    }

    #[test]
    fn unrelated_notifications_and_foreign_handles_cannot_change_the_session() {
        let mut state = settings(json!([effort()]));
        let mut peer = settings(json!([effort()]));
        let peer_key = peer.controls()[0].groups[0].choices[1].selection.clone();
        let local_key = state.controls()[0].groups[0].choices[1].selection.clone();
        let mut foreign = notification(json!([]));
        foreign["sessionId"] = json!("different");
        assert_eq!(state.notify(&foreign), Err(ConfigError::InvalidSession));
        assert!(
            !state
                .notify(&json!({"sessionId":"session:1","update":{"sessionUpdate":"usage_update"}}))
                .unwrap()
        );
        assert_eq!(
            state.begin(&peer_key).err(),
            Some(ConfigError::StaleSelection)
        );
        let foreign_result = peer.begin(&peer_key).unwrap();
        let local = state.begin(&local_key).unwrap();
        assert_eq!(
            state.finish(&foreign_result, None),
            Err(ConfigError::UnexpectedResult)
        );
        assert!(state.pending());
        state
            .notify(&notification(json!([model("quick:0")])))
            .unwrap();
        assert!(state.pending());
        assert_eq!(state.controls()[0].category, Category::Model);
        let mut accepted = effort();
        accepted["currentValue"] = json!("hi");
        let reply = json!({"configOptions":[accepted]});
        state.finish(&local, Some(&reply)).unwrap();
        assert_eq!(state.controls()[0].category, Category::ThoughtLevel);
        assert_eq!(
            state.finish(&local, None),
            Err(ConfigError::UnexpectedResult)
        );
        assert!(!state.controls().is_empty());
    }

    #[test]
    fn rejected_or_lost_changes_are_never_assumed_applied() {
        let mut state = settings(json!([effort()]));
        let key = state.controls()[0].groups[0].choices[1].selection.clone();
        let change = state.begin(&key).unwrap();
        let unchanged = json!({"configOptions":[effort()]});
        assert_eq!(
            state.finish(&change, Some(&unchanged)),
            Err(ConfigError::Unconfirmed)
        );
        assert!(state.controls()[0].groups[0].choices[0].current);
        assert_eq!(state.begin(&key).err(), Some(ConfigError::StaleSelection));
        for reply in [
            None,
            Some(json!({"unexpected":"sensitive"})),
            Some(json!({"configOptions":null})),
        ] {
            let new_key = state.controls()[0].groups[0].choices[1].selection.clone();
            let change = state.begin(&new_key).unwrap();
            assert!(state.finish(&change, reply.as_ref()).is_err());
            assert!(!state.pending());
            assert!(state.controls().is_empty());
            assert_eq!(
                state.begin(&new_key).err(),
                Some(ConfigError::StaleSelection)
            );
            state.notify(&notification(json!([effort()]))).unwrap();
        }
    }

    #[test]
    fn malformed_or_oversized_snapshots_expire_identical_old_choices() {
        let mut state = settings(json!([effort()]));
        for items in [
            Value::Null,
            json!(false),
            json!(vec![Value::Null; MAX_CONTROLS + 1]),
        ] {
            let key = state.controls()[0].groups[0].choices[1].selection.clone();
            assert_eq!(
                state.notify(&notification(items)),
                Err(ConfigError::InvalidSnapshot)
            );
            assert!(state.controls().is_empty());
            state.notify(&notification(json!([effort()]))).unwrap();
            assert_eq!(state.begin(&key).err(), Some(ConfigError::StaleSelection));
        }
    }

    #[test]
    fn normalized_labels_and_bad_metadata_cannot_bypass_validation() {
        let mut item = effort();
        item["options"][0]["name"] = json!("e\u{301}");
        let state = SessionOptions::from_new(
            &json!({
                "sessionId":"session:1", "configOptions":[item]
            }),
            |s| s == "é",
        )
        .unwrap();
        assert_eq!(state.invalid_controls(), 1);
        item["options"][1]["name"] = json!(" é ");
        assert_eq!(settings(json!([item])).invalid_controls(), 1);
        let mut item = effort();
        item["options"][0]["_meta"] = json!(42);
        assert_eq!(settings(json!([item])).invalid_controls(), 1);
    }

    #[test]
    fn diagnostics_never_include_session_or_option_text() {
        for start in [
            json!({"sessionId":"sensitive\n"}),
            json!({"sessionId":"sensitive","configOptions":"sensitive"}),
            json!({"sessionId":"sensitive".repeat(MAX_ID_BYTES)}),
        ] {
            let err = SessionOptions::from_new(&start, |_| false).err().unwrap();
            assert!(!format!("{err} {err:?}").contains("sensitive"));
        }
    }
}
