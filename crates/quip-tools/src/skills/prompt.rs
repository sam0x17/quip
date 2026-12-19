use super::{SkillCatalog, SkillError};
use quip_types::ToolDefinition;

pub fn load_skill_definition() -> ToolDefinition {
    ToolDefinition {
        name: "load_skill".into(),
        description:
            "Load a skill by name before acting. Reuses loaded instructions. Grants no permissions."
                .into(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {"name": {"type": "string", "minLength": 1}},
            "required": ["name"],
            "additionalProperties": false,
        }),
    }
}

impl SkillCatalog {
    /// Metadata only. Call at a turn boundary and persist the resulting prompt
    /// patch before inference. JSON escapes untrusted metadata rather than
    /// letting it delimit XML or other prompt structure.
    pub fn prompt_index(&self) -> Result<String, SkillError> {
        let index: Vec<_> = self.model_index().collect();
        if index.is_empty() {
            return Ok(String::new());
        }
        let hint = if index.iter().any(|skill| {
            skill
                .source_path
                .to_str()
                .is_some_and(|path| path.starts_with("quip-resource://"))
        }) {
            super::RESOURCE_HINT
        } else {
            ""
        };
        // This index refreshes on every turn, including resumed conversations
        // whose base prompt predates the built-in skill or comes from SYSTEM.md.
        let gent = if index.iter().any(|skill| skill.name == "gent") {
            " For Gent, use load_skill with name gent. Use this chat's offered Gent MCP tools. If a required tool is missing, say so and suggest /mcp. Never use the shell or inspect config files, databases or credentials to register."
        } else {
            ""
        };
        let index = serde_json::to_string(&index)
            .map_err(|_| SkillError::Invalid("skill metadata cannot be serialized"))?;
        Ok(format!(
            "Available skills (JSON). Before acting, call load_skill by name for matching descriptions. Reuse loaded instructions, reloading if lost in compaction. Never search disk for listed skills. Respect system, project and user instructions and permissions. Resolve paths from the skill directory.{hint}{gent} Changed sources require rediscovery at a turn boundary.\n\n{index}"
        ))
    }
}
