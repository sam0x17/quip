use super::*;
use quip_tools::skills::{ActiveSkill, Invocation, load_skill_definition};

const SKILLS_SECTION: &str = "skills";

impl Executor {
    /// Refresh only bodies already present in the active branch projection.
    /// Context edits retain the original tool results and their source blobs in
    /// raw history while making the next request use this turn's skill sources.
    /// A turn that may not load skills leaves the loaded bodies unchanged; a
    /// turn without a catalog marks them unavailable.
    pub(super) async fn refresh_loaded_skills(
        &self,
        lease: RunLease,
        branch: &mut Branch,
        projection: &NativeProjection,
        cancellation: &Cancellation,
    ) -> Result<bool, ExecutorError> {
        let names: BTreeSet<_> = projection
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|block| match block {
                ContentBlock::Skill { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect();
        if names.is_empty() || cancellation.is_cancelled() {
            return Ok(false);
        }
        if projection
            .issues
            .iter()
            .any(|issue| issue.kind != crate::context::IssueKind::IncompleteToolGroup)
        {
            return Err(ExecutorError::Invariant(
                "cannot refresh skills in an unresolved context".into(),
            ));
        }
        let sources: Vec<_> = projection
            .sources
            .iter()
            .flat_map(|source| {
                std::iter::repeat_n((source.node_id, source.message_count), source.message_count)
            })
            .collect();
        if sources.len() != projection.messages.len() {
            return Err(ExecutorError::Invariant(
                "skill context has inconsistent source nodes".into(),
            ));
        }
        for (message, (_, count)) in projection.messages.iter().zip(&sources) {
            if message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Skill { .. }))
                && (message.role != Role::Tool || *count != 1)
            {
                return Err(ExecutorError::Invariant(
                    "a loaded skill must belong to one tool result node".into(),
                ));
            }
        }
        // Settings that cannot be read refresh as before; the loop top waits
        // for them first anyway.
        let permitted = self.current_permissions().map_or(true, |permissions| {
            self.tool_permitted("load_skill", permissions)
        });
        if self.skill_catalog.is_some() && !permitted {
            // The bodies are already in context, so keeping them reads no file.
            // The next turn that may read files refreshes them.
            return Ok(false);
        }
        let catalog = self.skill_catalog.clone();
        let artifacts = StoredArtifacts(self.blobs.clone());
        let journal_lifetime = self.journal.clone();
        let worker_cancellation = cancellation.child_token();
        let guard = RefreshDropGuard(worker_cancellation.clone());
        // Only bounded file reads and content-addressed blob writes occur in the
        // worker. It cannot mutate conversation state after its caller is dropped.
        let worker = tokio::task::spawn_blocking(move || {
            // Blob puts/fsync still belong to this daemon generation after the
            // async caller is dropped. Retain the journal worker's state lock
            // until the blocking worker has finished every storage operation.
            let _journal_lifetime = journal_lifetime;
            let mut replacements = BTreeMap::new();
            for name in names {
                if worker_cancellation.is_cancelled() {
                    return None;
                }
                let result = match &catalog {
                    Some(catalog) => catalog.load_tool(
                        serde_json::json!({"name":name}),
                        Invocation::Model,
                        &[],
                        &artifacts,
                        &worker_cancellation,
                    ),
                    None => Err(ToolError::Invalid(
                        "skills are disabled for this turn".into(),
                    )),
                };
                let replacement = match result {
                    Ok(result) => match result.content.as_slice() {
                        [block @ ContentBlock::Skill { .. }] => block.clone(),
                        _ => {
                            return Some(Err(ExecutorError::Invariant(
                                "skill refresh did not return an exact source reference".into(),
                            )));
                        }
                    },
                    Err(ToolError::Cancelled) => return None,
                    Err(ToolError::Invalid(reason)) => ContentBlock::text(format!(
                        "Previously loaded skill {name:?} is unavailable for this turn: {reason}. Its earlier instructions are no longer part of the active context."
                    )),
                    Err(error) => {
                        return Some(Err(ExecutorError::Invariant(format!(
                            "could not persist refreshed skill source: {error}"
                        ))));
                    }
                };
                replacements.insert(name, replacement);
            }
            Some(Ok(replacements))
        });
        let replacements = worker
            .await
            .map_err(|error| ExecutorError::Worker(error.to_string()))?;
        drop(guard);
        let Some(replacements) = replacements else {
            return Ok(false);
        };
        let replacements = replacements?;
        let mut changed = false;
        let mut retained = BTreeSet::new();
        for (message, (node, _)) in projection.messages.iter().zip(sources) {
            if cancellation.is_cancelled() {
                return Ok(changed);
            }
            if !message
                .content
                .iter()
                .any(|block| matches!(block, ContentBlock::Skill { .. }))
            {
                continue;
            }
            let content: Vec<_> = message.content.iter().map(|block| {
                let ContentBlock::Skill { name, .. } = block else { return block.clone(); };
                let replacement = replacements.get(name).expect("every active skill was refreshed");
                if let ContentBlock::Skill { name, source_path, source } = replacement
                    && !retained.insert((name.clone(), source_path.clone(), source.sha256.clone())) {
                        return ContentBlock::text(format!("Skill {name:?} is already loaded in the active context; its duplicate instruction copy was removed at this turn boundary."));
                    }
                replacement.clone()
            }).collect();
            if content != message.content {
                *branch = self
                    .append(
                        lease,
                        branch,
                        NodePayload::ContextEdit {
                            target: node,
                            replacement: Some(content),
                        },
                    )
                    .await?;
                changed = true;
            }
        }
        Ok(changed)
    }

    /// The discovery snapshot is fixed for this turn. Only metadata enters the
    /// system prompt; instruction bodies arrive through explicit tool results.
    pub(super) fn skill_index_patch(
        &self,
        projection: &NativeProjection,
        patch: &mut SystemPatch,
        permissions: Option<AgentPermissions>,
    ) -> Result<(), ExecutorError> {
        let catalog = self
            .skill_catalog
            .as_ref()
            .filter(|_| self.tool_permitted("load_skill", permissions));
        let index = catalog
            .map(|catalog| catalog.prompt_index())
            .transpose()
            .map_err(|error| ExecutorError::Invariant(error.to_string()))?
            .filter(|index| !index.is_empty());
        let previous = projection
            .system
            .sections
            .iter()
            .find(|(name, _)| name == SKILLS_SECTION)
            .map(|(_, value)| value);
        if previous != index.as_ref() {
            patch.sections.push((SKILLS_SECTION.into(), index));
        }
        let existing = projection
            .system
            .tools
            .iter()
            .find(|tool| tool.name == "load_skill");
        if catalog.is_some() {
            let definition = load_skill_definition();
            if existing != Some(&definition) {
                patch.tools_added.push(definition);
            }
        } else if existing.is_some() {
            patch.tools_removed.push("load_skill".into());
        }
        if serialized_size(patch, quip_store::MAX_RECORD_BYTES / 2).is_none() {
            return Err(ExecutorError::Invariant("skill metadata exceeds the journal record limit; reduce the discovery index budget".into()));
        }
        Ok(())
    }

    pub(super) async fn active_skills(
        &self,
        branch: BranchId,
    ) -> Result<Vec<ActiveSkill>, ExecutorError> {
        let loaded = self.load_context(branch).await?;
        Ok(loaded
            .projection
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(ActiveSkill::from_content)
            .collect())
    }
}

struct RefreshDropGuard(Cancellation);
impl Drop for RefreshDropGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}
