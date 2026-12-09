use serde::{Deserialize, Serialize};

/// Presentation preferences shared by the settings host and terminal client.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct Appearance {
    pub hide_thinking: bool,
    pub expand_tool_output: bool,
}
