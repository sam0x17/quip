use super::{Invocation, SkillCatalog};
use crate::{
    ToolError, ToolResult,
    native::{ArtifactSink, Cancellation},
};
use quip_types::{ContentBlock, MAX_SKILL_BODY_BYTES};
use serde::{Deserialize, Serialize};

/// Derive these references from the currently projected context, not from all
/// historical loads. Compaction can remove a skill, allowing it to be reloaded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveSkill {
    pub name: String,
    pub source_path: String,
    pub sha256: String,
}

impl ActiveSkill {
    pub fn from_content(block: &ContentBlock) -> Option<Self> {
        let ContentBlock::Skill {
            name,
            source_path,
            source,
        } = block
        else {
            return None;
        };
        Some(Self {
            name: name.clone(),
            source_path: source_path.clone(),
            sha256: source.sha256.clone(),
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LoadSkillArgs {
    name: String,
}

impl SkillCatalog {
    /// Prepare a read-only skill result. The executor must journal this result
    /// through its normal tool settlement before continuing the model request.
    /// The typed block preserves the complete body through blob-backed replay.
    pub fn load_tool(
        &self,
        arguments: serde_json::Value,
        invocation: Invocation,
        active: &[ActiveSkill],
        artifacts: &dyn ArtifactSink,
        cancellation: &Cancellation,
    ) -> Result<ToolResult, ToolError> {
        if cancellation.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let args: LoadSkillArgs = serde_json::from_value(arguments).map_err(|_| {
            ToolError::Invalid("load_skill requires exactly one string name".into())
        })?;
        let loaded = self
            .load(&args.name, invocation)
            .map_err(|error| ToolError::Invalid(error.to_string()))?;
        if loaded.markdown.len() > MAX_SKILL_BODY_BYTES {
            return Err(ToolError::Invalid(format!(
                "skill body exceeds the {MAX_SKILL_BODY_BYTES}-byte execution limit; no instructions were loaded"
            )));
        }
        if cancellation.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let source_path = loaded
            .skill
            .source_path
            .to_str()
            .ok_or_else(|| ToolError::Invalid("skill source path must be UTF-8".into()))?
            .to_owned();
        let already_loaded = active.iter().any(|entry| {
            entry.name == loaded.skill.name
                && entry.source_path == source_path
                && entry.sha256 == loaded.sha256
        });
        let provenance = serde_json::json!({
            "skill": {
                "name": loaded.skill.name,
                "source_path": source_path,
                "sha256": loaded.sha256,
                "byte_length": loaded.markdown.len(),
            },
            "already_loaded": already_loaded,
        });
        if already_loaded {
            return Ok(ToolResult {
                content: vec![ContentBlock::text(format!(
                    "Skill {:?} is already loaded in the active context. Its instructions remain available without adding another copy.",
                    loaded.skill.name
                ))],
                is_error: false,
                full_output: None,
                structured_content: provenance,
            });
        }
        let source = artifacts.store(
            "text/markdown",
            &mut loaded.markdown.as_bytes(),
            MAX_SKILL_BODY_BYTES as u64,
        )?;
        if source.byte_length != loaded.markdown.len() as u64
            || source.sha256 != loaded.sha256
            || source.media_type != "text/markdown"
        {
            return Err(ToolError::Artifact(
                "skill storage returned inconsistent source provenance".into(),
            ));
        }
        if cancellation.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        Ok(ToolResult {
            content: vec![ContentBlock::Skill {
                name: loaded.skill.name,
                source_path,
                source,
            }],
            is_error: false,
            full_output: None,
            structured_content: provenance,
        })
    }
}
