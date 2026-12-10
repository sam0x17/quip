//! The Models API listing (EP §5.6.1 item 1): `GET /v1/models?limit=1000`.

use crate::{ErrorKind, ModelError, Result};
use serde_json::Value;

/// The most a listing may hold. A thousand models with their capability
/// trees fit with room to spare.
pub const MAX_MODELS_BODY_BYTES: usize = 4 * 1024 * 1024;

/// What the Models API said about one model. A capability the listing
/// leaves out counts as unsupported.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscoveredModel {
    pub id: String,
    pub display_name: Option<String>,
    pub max_input_tokens: Option<u64>,
    pub max_tokens: Option<u64>,
    /// `capabilities.thinking.types.adaptive.supported`.
    pub adaptive_thinking: bool,
    /// `capabilities.thinking.types.enabled.supported`.
    pub budget_thinking: bool,
    /// The `capabilities.effort.<level>` leaves that are supported, in the
    /// listing's order.
    pub efforts: Vec<String>,
    /// `capabilities.image_input.supported`.
    pub image_input: bool,
    /// `capabilities.context_management.clear_thinking_20251015.supported`.
    pub clear_thinking: bool,
}

impl DiscoveredModel {
    /// The entry for `id` in a listing, compared without case.
    pub fn find<'a>(models: &'a [Self], id: &str) -> Option<&'a Self> {
        models
            .iter()
            .find(|model| model.id.eq_ignore_ascii_case(id))
    }

    fn from_value(value: &Value) -> Option<Self> {
        let id = value.get("id")?.as_str()?.trim();
        if id.is_empty() {
            return None;
        }
        let capabilities = value.get("capabilities");
        let supported = |path: &[&str]| {
            capabilities
                .and_then(|root| path.iter().try_fold(root, |node, key| node.get(key)))
                .and_then(|node| node.get("supported"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        };
        let efforts = capabilities
            .and_then(|capabilities| capabilities.get("effort"))
            .and_then(Value::as_object)
            .map(|levels| {
                levels
                    .iter()
                    .filter(|(level, leaf)| {
                        level.as_str() != "supported"
                            && leaf.get("supported").and_then(Value::as_bool) == Some(true)
                    })
                    .map(|(level, _)| level.to_ascii_lowercase())
                    .collect()
            })
            .unwrap_or_default();
        let positive = |name: &str| value.get(name).and_then(Value::as_u64).filter(|n| *n > 0);
        Some(Self {
            id: id.to_owned(),
            display_name: value
                .get("display_name")
                .and_then(Value::as_str)
                .map(str::to_owned),
            max_input_tokens: positive("max_input_tokens"),
            max_tokens: positive("max_tokens"),
            adaptive_thinking: supported(&["thinking", "types", "adaptive"]),
            budget_thinking: supported(&["thinking", "types", "enabled"]),
            efforts,
            image_input: supported(&["image_input"]),
            clear_thinking: supported(&["context_management", "clear_thinking_20251015"]),
        })
    }
}

/// Parses a listing: its `data` array, skipping entries without an id.
pub fn parse_models(body: &[u8]) -> Result<Vec<DiscoveredModel>> {
    let value: Value = serde_json::from_slice(body).map_err(|_| {
        ModelError::new(
            ErrorKind::Protocol,
            "the Models API sent a listing that isn't JSON",
        )
    })?;
    let data = value.get("data").and_then(Value::as_array).ok_or_else(|| {
        ModelError::new(
            ErrorKind::Protocol,
            "the Models API listing has no data array",
        )
    })?;
    Ok(data
        .iter()
        .filter_map(DiscoveredModel::from_value)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn listings_read_limits_and_capability_leaves() {
        let body = json!({
            "data": [
                {
                    "id": "claude-opus-5-5",
                    "display_name": "Claude Opus 5.5",
                    "max_input_tokens": 1_000_000,
                    "max_tokens": 128_000,
                    "capabilities": {
                        "image_input": {"supported": true},
                        "thinking": {"supported": true, "types": {
                            "enabled": {"supported": false},
                            "adaptive": {"supported": true}}},
                        "effort": {"supported": true,
                            "low": {"supported": true}, "medium": {"supported": true},
                            "high": {"supported": true}, "xhigh": {"supported": false},
                            "max": {"supported": true}},
                        "context_management": {
                            "clear_thinking_20251015": {"supported": true}}
                    }
                },
                {"id": "gateway-model"},
                {"display_name": "no id"},
                {"id": "  "}
            ],
            "has_more": false
        });
        let models = parse_models(body.to_string().as_bytes()).unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(
            models[0],
            DiscoveredModel {
                id: "claude-opus-5-5".into(),
                display_name: Some("Claude Opus 5.5".into()),
                max_input_tokens: Some(1_000_000),
                max_tokens: Some(128_000),
                adaptive_thinking: true,
                budget_thinking: false,
                efforts: vec!["low".into(), "medium".into(), "high".into(), "max".into()],
                image_input: true,
                clear_thinking: true,
            }
        );
        assert_eq!(
            models[1],
            DiscoveredModel {
                id: "gateway-model".into(),
                ..DiscoveredModel::default()
            }
        );
        assert_eq!(
            DiscoveredModel::find(&models, "CLAUDE-OPUS-5-5").map(|model| model.id.as_str()),
            Some("claude-opus-5-5")
        );
        assert_eq!(
            parse_models(b"not json").unwrap_err().kind,
            ErrorKind::Protocol
        );
        assert_eq!(
            parse_models(br#"{"models": []}"#).unwrap_err().kind,
            ErrorKind::Protocol
        );
    }
}
