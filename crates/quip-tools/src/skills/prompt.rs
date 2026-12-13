use super::{SkillCatalog, SkillError};
use quip_types::ToolDefinition;

pub fn load_skill_definition() -> ToolDefinition {
    ToolDefinition {
        name: "load_skill".into(),
        description: "Load a relevant skill's complete instructions by its advertised name. Select skills using the available names and descriptions before doing work they cover. A skill already present in the active context is not duplicated. Instructions do not grant additional permissions; resolve relative files against the skill's source directory.".into(),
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
        let index = serde_json::to_string(&index)
            .map_err(|_| SkillError::Invalid("skill metadata cannot be serialized"))?;
        Ok(format!(
            "Available skills are listed below as JSON metadata. Select skills whose descriptions match the task and call load_skill with their names before carrying out that work. Only the metadata is present now; the complete instructions are loaded on demand. Follow loaded instructions subject to the system, project, and user instructions and existing permissions. Resolve relative references against the loaded skill's source directory.{hint} A skill load that reports a changed source requires rediscovery at a turn boundary.\n\n{index}"
        ))
    }
}
