//! The closed method set (CP §15.2): every request the client can send, with
//! typed parameters.

use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Serialize, Serializer, ser::SerializeMap};
use serde_json::Value;

use crate::error::Error;
use crate::rpc::{self, ThreadId, TurnId};
use crate::tools::ToolNamespace;
use crate::{CLIENT_NAME, CLIENT_TITLE};

/// Every method the client can send: the requests, then the one
/// notification.
pub const METHODS: [&str; 9] = [
    "initialize",
    "account/read",
    "modelProvider/list",
    "thread/start",
    "thread/inject_items",
    "turn/start",
    "turn/interrupt",
    "thread/unsubscribe",
    "initialized",
];

/// Notifications `initialize` asks the daemon not to send. Codex drops a
/// notification whose method is in this list, by exact name, for this
/// connection only; responses and the daemon's requests are never dropped
/// (CP §4.1, Codex 0.175.0 `app-server/src/transport.rs`). The list covers
/// the lifecycle broadcasts about every thread in the daemon, which carry the
/// user's own threads' previews and names, and per-item progress that the raw
/// item and response notifications already carry.
pub const OPTED_OUT_NOTIFICATIONS: &[&str] = &[
    "thread/started",
    "thread/status/changed",
    "thread/archived",
    "thread/unarchived",
    "thread/deleted",
    "thread/name/updated",
    "thread/section/changed",
    "thread/attachment/updated",
    "thread/goal/updated",
    "thread/goal/cleared",
    "thread/readState/changed",
    "thread/queue/changed",
    "thread/settings/updated",
    "thread/project/updated",
    "project/changed",
    "skills/changed",
    "app/list/updated",
    "fs/changed",
    "remoteControl/status/changed",
    "account/gatewayOAuth/changed",
    "item/started",
    "item/completed",
    "item/reasoning/summaryPartAdded",
    "item/plan/delta",
    "turn/diff/updated",
    "turn/plan/updated",
    "hook/started",
    "hook/completed",
];

/// A request. There is one variant per method, and no other way to put a
/// method name in a frame.
pub(crate) enum Request {
    Initialize {
        version: String,
        opt_out: Vec<String>,
    },
    AccountRead,
    ModelProviderList,
    ThreadStart(Box<ThreadStart>),
    InjectItems {
        thread_id: ThreadId,
        items: Vec<Value>,
    },
    TurnStart {
        thread_id: ThreadId,
    },
    TurnInterrupt {
        thread_id: ThreadId,
        turn_id: TurnId,
    },
    ThreadUnsubscribe {
        thread_id: ThreadId,
    },
}

impl Request {
    pub(crate) const fn method(&self) -> &'static str {
        match self {
            Self::Initialize { .. } => METHODS[0],
            Self::AccountRead => METHODS[1],
            Self::ModelProviderList => METHODS[2],
            Self::ThreadStart(_) => METHODS[3],
            Self::InjectItems { .. } => METHODS[4],
            Self::TurnStart { .. } => METHODS[5],
            Self::TurnInterrupt { .. } => METHODS[6],
            Self::ThreadUnsubscribe { .. } => METHODS[7],
        }
    }

    pub(crate) fn frame(&self, id: i64) -> Result<String, Error> {
        let method = self.method();
        let frame = match self {
            Self::Initialize { version, opt_out } => rpc::request_frame(
                id,
                method,
                &serde_json::json!({
                    "clientInfo": { "name": CLIENT_NAME, "title": CLIENT_TITLE, "version": version },
                    "capabilities": {
                        "experimentalApi": true,
                        "optOutNotificationMethods": opt_out,
                    },
                }),
            ),
            // `refreshToken` is the constant `false`: Codex refreshes only on
            // its own schedule, in the one process that holds the login.
            Self::AccountRead => {
                rpc::request_frame(id, method, &serde_json::json!({ "refreshToken": false }))
            }
            Self::ModelProviderList => rpc::request_frame(id, method, &serde_json::json!({})),
            Self::ThreadStart(params) => rpc::request_frame(id, method, &**params),
            Self::InjectItems { thread_id, items } => rpc::request_frame(
                id,
                method,
                &serde_json::json!({ "threadId": thread_id, "items": items }),
            ),
            // Empty input: the turn sends exactly the thread's history. Effort
            // and the other controls are per-thread config, never per turn.
            Self::TurnStart { thread_id } => rpc::request_frame(
                id,
                method,
                &serde_json::json!({ "threadId": thread_id, "input": [] }),
            ),
            Self::TurnInterrupt { thread_id, turn_id } => rpc::request_frame(
                id,
                method,
                &serde_json::json!({ "threadId": thread_id, "turnId": turn_id }),
            ),
            Self::ThreadUnsubscribe { thread_id } => {
                rpc::request_frame(id, method, &serde_json::json!({ "threadId": thread_id }))
            }
        };
        frame.map_err(|_| Error::Invalid(format!("{method} parameters don't serialize")))
    }
}

/// The notification that ends the handshake.
pub(crate) const INITIALIZED: &str = METHODS[8];

/// `thread/start`'s parameters (CP §4.2). The fields that make the thread a
/// pure inference engine are constants of the encoding, not fields: an
/// ephemeral thread, approval policy `never`, a read-only sandbox, no
/// execution environments, an empty `developerInstructions`, raw events, and
/// the [`PURITY_OVERRIDES`] in its config.
#[derive(Clone)]
pub struct ThreadStart {
    pub model: String,
    /// The provider id EP resolved; Codex checks it against its own config.
    pub model_provider: String,
    /// An empty owner-only directory under Quip's state, never the chat's.
    pub cwd: PathBuf,
    /// Quip's system prompt.
    pub base_instructions: String,
    pub service_tier: ServiceTier,
    pub tools: ToolNamespace,
    pub config: ThreadConfig,
    /// `experimentalRawEvents`: Codex reports each output item exactly as
    /// the backend sent it, and echoes what is injected, which the
    /// pre-flight audit reads (CP §12.1). Off only on the degrade path
    /// (CP §12.4), where the field is left out.
    pub raw_events: bool,
}

impl fmt::Debug for ThreadStart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ThreadStart")
            .field("model", &self.model)
            .field("model_provider", &self.model_provider)
            .field("service_tier", &self.service_tier)
            .field("tools", &self.tools.len())
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

/// `serviceTier` on `thread/start` (CP §9.1).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ServiceTier {
    /// An explicit `null`, which clears a tier the user's config sets. The
    /// direct path sends no tier either.
    #[default]
    Clear,
    /// Omitted: the user's configured tier applies.
    Inherit,
    /// A named tier, such as `fast` or `flex`.
    Named(String),
}

impl Serialize for ThreadStart {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::Error as _;
        let cwd = path_str(&self.cwd).map_err(S::Error::custom)?;
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("model", &self.model)?;
        map.serialize_entry("modelProvider", &self.model_provider)?;
        map.serialize_entry("ephemeral", &true)?;
        map.serialize_entry("approvalPolicy", "never")?;
        map.serialize_entry("sandbox", "read-only")?;
        map.serialize_entry("cwd", cwd)?;
        map.serialize_entry("baseInstructions", &self.base_instructions)?;
        map.serialize_entry("developerInstructions", "")?;
        match &self.service_tier {
            ServiceTier::Clear => map.serialize_entry("serviceTier", &Value::Null)?,
            ServiceTier::Inherit => {}
            ServiceTier::Named(tier) => map.serialize_entry("serviceTier", tier)?,
        }
        map.serialize_entry("environments", &[(); 0])?;
        if self.raw_events {
            map.serialize_entry("experimentalRawEvents", &true)?;
        }
        map.serialize_entry("dynamicTools", &self.tools)?;
        map.serialize_entry("config", &self.config)?;
        map.end()
    }
}

/// A constant override's value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FixedValue {
    Bool(bool),
    Int(i64),
    Str(&'static str),
    EmptyList,
}

/// The per-thread overrides every pipe thread gets (CP §4.3), as Codex's
/// dotted config keys. Each turns off a source of content or a program Codex
/// would otherwise add or run; `notify` and `developer_instructions` keep the
/// user's notification program and instructions out of Quip's threads.
pub const PURITY_OVERRIDES: &[(&str, FixedValue)] = &[
    ("include_permissions_instructions", FixedValue::Bool(false)),
    ("include_apps_instructions", FixedValue::Bool(false)),
    (
        "include_collaboration_mode_instructions",
        FixedValue::Bool(false),
    ),
    ("include_environment_context", FixedValue::Bool(false)),
    ("skills.include_instructions", FixedValue::Bool(false)),
    ("features.multi_agent", FixedValue::Bool(false)),
    ("features.multi_agent_v2", FixedValue::Bool(false)),
    ("features.shell_tool", FixedValue::Bool(false)),
    ("features.unified_exec", FixedValue::Bool(false)),
    ("features.sleep_tool", FixedValue::Bool(false)),
    ("features.goals", FixedValue::Bool(false)),
    ("features.apps", FixedValue::Bool(false)),
    ("features.plugins", FixedValue::Bool(false)),
    ("features.tool_suggest", FixedValue::Bool(false)),
    ("features.image_generation", FixedValue::Bool(false)),
    ("features.view_image", FixedValue::Bool(false)),
    ("features.hooks", FixedValue::Bool(false)),
    ("features.memories", FixedValue::Bool(false)),
    (
        "features.send_message_to_user_async",
        FixedValue::Bool(false),
    ),
    ("features.current_time_reminder", FixedValue::Bool(false)),
    (
        "features.unbounded_connection_retries",
        FixedValue::Bool(false),
    ),
    ("web_search", FixedValue::Str("disabled")),
    (
        "tools.experimental_request_user_input.enabled",
        FixedValue::Bool(false),
    ),
    ("agents.enabled", FixedValue::Bool(false)),
    ("notify", FixedValue::EmptyList),
    ("developer_instructions", FixedValue::Str("")),
    ("project_doc_max_bytes", FixedValue::Int(0)),
    ("thread_unload_delay_secs", FixedValue::Int(0)),
];

/// The per-thread config overrides that vary (CP §4.3). There is no way to
/// set any other key: Quip never overrides a provider's base URL, auth or
/// headers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThreadConfig {
    /// `model_catalog_json`: the pure catalog (CP §4.4).
    pub model_catalog: Option<PathBuf>,
    /// `model_reasoning_effort`.
    pub reasoning_effort: Option<String>,
    /// `model_reasoning_summary`.
    pub reasoning_summary: Option<String>,
    /// `model_verbosity`.
    pub verbosity: Option<String>,
    /// `mcp_servers.<name>.enabled = false` for each server the user's config
    /// layers define.
    pub disabled_mcp_servers: Vec<String>,
    /// A custom provider's id, for `model_providers.<id>.request_max_retries`
    /// and `.stream_max_retries` of 0. Codex refuses this for its built-in
    /// providers, so it stays `None` for them (CP §11.2).
    pub custom_provider: Option<String>,
}

impl Serialize for ThreadConfig {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::Error as _;
        let mut map = serializer.serialize_map(None)?;
        for (key, value) in PURITY_OVERRIDES {
            match value {
                FixedValue::Bool(value) => map.serialize_entry(key, value)?,
                FixedValue::Int(value) => map.serialize_entry(key, value)?,
                FixedValue::Str(value) => map.serialize_entry(key, value)?,
                FixedValue::EmptyList => map.serialize_entry(key, &[(); 0])?,
            }
        }
        for name in &self.disabled_mcp_servers {
            let name = config_key_segment(name).map_err(S::Error::custom)?;
            map.serialize_entry(&format!("mcp_servers.{name}.enabled"), &false)?;
        }
        if let Some(catalog) = &self.model_catalog {
            let catalog = path_str(catalog).map_err(S::Error::custom)?;
            map.serialize_entry("model_catalog_json", catalog)?;
        }
        for (key, value) in [
            ("model_reasoning_effort", &self.reasoning_effort),
            ("model_reasoning_summary", &self.reasoning_summary),
            ("model_verbosity", &self.verbosity),
        ] {
            if let Some(value) = value {
                map.serialize_entry(key, value)?;
            }
        }
        if let Some(id) = &self.custom_provider {
            let id = config_key_segment(id).map_err(S::Error::custom)?;
            map.serialize_entry(&format!("model_providers.{id}.request_max_retries"), &0)?;
            map.serialize_entry(&format!("model_providers.{id}.stream_max_retries"), &0)?;
        }
        map.end()
    }
}

/// Whether `name` can be one segment of a dotted key in `thread/start`'s
/// `config`. Codex splits each key on `.` alone
/// (`config/src/overrides.rs`, `apply_toml_override`), so a dot or an
/// empty name would address another key: an MCP server named `my.server`
/// can't be turned off for a thread. Taken: the characters Codex allows in
/// an MCP server name (`^[a-zA-Z0-9_:@/.-]+$`) but the dot.
pub fn addressable(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b':' | b'@' | b'/')
        })
}

/// `name` as one segment of a dotted config key ([`addressable`]).
fn config_key_segment(name: &str) -> Result<&str, &'static str> {
    addressable(name)
        .then_some(name)
        .ok_or("an MCP server or provider name isn't a plain config key")
}

fn path_str(path: &Path) -> Result<&str, &'static str> {
    if !path.is_absolute() {
        return Err("a thread path isn't absolute");
    }
    path.to_str().ok_or("a thread path isn't UTF-8")
}

/// The answer to an `item/tool/call` request (CP §5.3).
#[derive(Clone, Debug, PartialEq)]
pub struct ToolCallAnswer {
    pub output: Vec<ToolOutput>,
    /// Quip's own error flag. Codex doesn't send it to the model; errors are
    /// in the text, as on the direct path.
    pub success: bool,
}

/// One part of a tool result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolOutput {
    Text(String),
    /// A `data:` URL, already fitted to Codex's image limits (CP §6.4).
    ImageUrl(String),
}

impl Serialize for ToolCallAnswer {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let items: Vec<Value> = self
            .output
            .iter()
            .map(|part| match part {
                ToolOutput::Text(text) => serde_json::json!({ "type": "inputText", "text": text }),
                ToolOutput::ImageUrl(url) => {
                    serde_json::json!({ "type": "inputImage", "imageUrl": url })
                }
            })
            .collect();
        let mut map = serializer.serialize_map(Some(2))?;
        map.serialize_entry("contentItems", &items)?;
        map.serialize_entry("success", &self.success)?;
        map.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::DynamicTool;

    fn start() -> ThreadStart {
        ThreadStart {
            model: "gpt-test".into(),
            model_provider: "gw".into(),
            cwd: PathBuf::from("/state/codex-pipe/neutral"),
            base_instructions: "You are Quip.".into(),
            service_tier: ServiceTier::Clear,
            tools: ToolNamespace::new([DynamicTool {
                name: "read".into(),
                description: "Read a file.".into(),
                input_schema: serde_json::json!({"type": "object"}),
            }])
            .unwrap(),
            config: ThreadConfig {
                model_catalog: Some(PathBuf::from("/state/codex-pipe/catalog/abc.json")),
                reasoning_effort: Some("low".into()),
                disabled_mcp_servers: vec!["docs".into()],
                custom_provider: Some("gw".into()),
                ..ThreadConfig::default()
            },
            raw_events: true,
        }
    }

    #[test]
    fn methods_are_their_variants() {
        let requests = [
            Request::Initialize {
                version: "1".into(),
                opt_out: vec![],
            },
            Request::AccountRead,
            Request::ModelProviderList,
            Request::ThreadStart(Box::new(start())),
            Request::InjectItems {
                thread_id: ThreadId::new("t"),
                items: vec![],
            },
            Request::TurnStart {
                thread_id: ThreadId::new("t"),
            },
            Request::TurnInterrupt {
                thread_id: ThreadId::new("t"),
                turn_id: TurnId::new("u"),
            },
            Request::ThreadUnsubscribe {
                thread_id: ThreadId::new("t"),
            },
        ];
        let methods: Vec<_> = requests.iter().map(Request::method).collect();
        assert_eq!(methods, METHODS[..8]);
        for request in &requests {
            let frame: Value = serde_json::from_str(&request.frame(1).unwrap()).unwrap();
            assert_eq!(frame["method"], request.method());
            assert!(frame.get("jsonrpc").is_none());
        }
        assert_eq!(INITIALIZED, "initialized");
    }

    #[test]
    fn account_read_never_asks_for_a_refresh() {
        let frame: Value = serde_json::from_str(&Request::AccountRead.frame(4).unwrap()).unwrap();
        assert_eq!(
            frame["params"],
            serde_json::json!({ "refreshToken": false })
        );
    }

    #[test]
    fn thread_start_carries_the_constants() {
        let frame: Value =
            serde_json::from_str(&Request::ThreadStart(Box::new(start())).frame(2).unwrap())
                .unwrap();
        let params = &frame["params"];
        assert_eq!(params["ephemeral"], true);
        assert_eq!(params["approvalPolicy"], "never");
        assert_eq!(params["sandbox"], "read-only");
        assert_eq!(params["developerInstructions"], "");
        assert_eq!(params["serviceTier"], Value::Null);
        assert_eq!(params["environments"], serde_json::json!([]));
        assert_eq!(params["experimentalRawEvents"], true);
        let degraded = serde_json::to_value(ThreadStart {
            raw_events: false,
            ..start()
        })
        .unwrap();
        assert!(degraded.get("experimentalRawEvents").is_none());
        assert!(params.get("allowProviderModelFallback").is_none());
        let config = params["config"].as_object().unwrap();
        for (key, _) in PURITY_OVERRIDES {
            assert!(config.contains_key(*key), "{key}");
        }
        assert_eq!(config["notify"], serde_json::json!([]));
        assert_eq!(config["developer_instructions"], "");
        assert_eq!(config["mcp_servers.docs.enabled"], false);
        assert_eq!(config["model_providers.gw.request_max_retries"], 0);
        assert_eq!(config["model_providers.gw.stream_max_retries"], 0);
        assert_eq!(config["model_reasoning_effort"], "low");
        assert_eq!(
            config["model_catalog_json"],
            "/state/codex-pipe/catalog/abc.json"
        );
        assert_eq!(config.len(), PURITY_OVERRIDES.len() + 5);

        let mut inherit = start();
        inherit.service_tier = ServiceTier::Inherit;
        let frame: Value =
            serde_json::from_str(&Request::ThreadStart(Box::new(inherit)).frame(3).unwrap())
                .unwrap();
        assert!(frame["params"].get("serviceTier").is_none());
    }

    #[test]
    fn config_keys_take_plain_names_only() {
        for name in ["a.b", "", "x y", "a\nb"] {
            assert!(!addressable(name), "{name:?}");
            let mut params = start();
            params.config.disabled_mcp_servers = vec![name.into()];
            assert!(
                Request::ThreadStart(Box::new(params)).frame(1).is_err(),
                "{name:?}"
            );
        }
        // Every other character Codex allows in an MCP server name.
        for name in ["@scope/docs", "srv:1", "a_b-C9"] {
            assert!(addressable(name), "{name:?}");
            let mut params = start();
            params.config.disabled_mcp_servers = vec![name.into()];
            let frame: Value =
                serde_json::from_str(&Request::ThreadStart(Box::new(params)).frame(1).unwrap())
                    .unwrap();
            assert_eq!(
                frame["params"]["config"][format!("mcp_servers.{name}.enabled")],
                false
            );
        }
        let mut relative = start();
        relative.cwd = PathBuf::from("neutral");
        assert!(Request::ThreadStart(Box::new(relative)).frame(1).is_err());
    }

    #[test]
    fn thread_start_debug_leaves_out_the_prompt() {
        let debug = format!("{:?}", start());
        assert!(!debug.contains("You are Quip"), "{debug}");
    }

    #[test]
    fn tool_answers_use_codex_content_items() {
        let answer = ToolCallAnswer {
            output: vec![
                ToolOutput::Text("ok".into()),
                ToolOutput::ImageUrl("data:image/png;base64,AAAA".into()),
            ],
            success: true,
        };
        assert_eq!(
            serde_json::to_value(&answer).unwrap(),
            serde_json::json!({
                "contentItems": [
                    {"type": "inputText", "text": "ok"},
                    {"type": "inputImage", "imageUrl": "data:image/png;base64,AAAA"},
                ],
                "success": true,
            })
        );
    }
}
