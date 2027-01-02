use super::*;
use quip_tools::skills::{ActiveSkill, Invocation, load_skill_definition};

const SKILLS_SECTION: &str = "skills";

/// How the refresh of loaded skills at the start of a turn ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Refresh {
    /// Context edits were appended.
    Edited,
    Unchanged,
    /// The settings stopped reading, or stopped allowing `load_skill`, while
    /// the files were read. Nothing was appended: the turn takes the new
    /// settings first, then refreshes again.
    Retry,
}

impl Executor {
    /// Refresh only bodies already present in the active branch projection.
    /// Context edits retain the original tool results and their source blobs in
    /// raw history while making the next request use this turn's skill sources.
    /// A turn whose `permissions` do not allow `load_skill` reads no skill
    /// file: it keeps each loaded body the catalog still lists and marks the
    /// others unavailable, as a turn without a catalog marks them all.
    pub(super) async fn refresh_loaded_skills(
        &self,
        lease: RunLease,
        branch: &mut Branch,
        projection: &NativeProjection,
        permissions: Option<AgentPermissions>,
        cancellation: &Cancellation,
    ) -> Result<Refresh, ExecutorError> {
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
            return Ok(Refresh::Unchanged);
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
        // `None` keeps the loaded block as it is.
        let replacements: BTreeMap<String, Option<ContentBlock>> = match self.skill_catalog.clone()
        {
            None => names
                .into_iter()
                .map(|name| {
                    let unavailable = unavailable(&name, "skills are disabled for this turn");
                    (name, Some(unavailable))
                })
                .collect(),
            // The catalog is in memory, so this reads no file. The next turn
            // that may read files reloads the kept bodies.
            Some(catalog) if !self.tool_permitted("load_skill", permissions) => names
                .into_iter()
                .map(|name| {
                    let gone = catalog
                        .find(&name, Invocation::Model)
                        .err()
                        .map(|error| unavailable(&name, &error.to_string()));
                    (name, gone)
                })
                .collect(),
            Some(catalog) => {
                let Some(replacements) = self.reload_skills(catalog, names, cancellation).await?
                else {
                    return Ok(Refresh::Unchanged);
                };
                // Settings that broke or took file reads away while the
                // files were read discard what was read.
                if !self
                    .current_permissions()
                    .is_ok_and(|latest| self.tool_permitted("load_skill", latest))
                {
                    return Ok(Refresh::Retry);
                }
                replacements
                    .into_iter()
                    .map(|(name, block)| (name, Some(block)))
                    .collect()
            }
        };
        let mut changed = false;
        let mut retained = BTreeSet::new();
        for (message, (node, _)) in projection.messages.iter().zip(sources) {
            if cancellation.is_cancelled() {
                return Ok(if changed {
                    Refresh::Edited
                } else {
                    Refresh::Unchanged
                });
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
                let Some(replacement) = replacements.get(name).expect("every active skill was refreshed") else {
                    return block.clone();
                };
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
        Ok(if changed {
            Refresh::Edited
        } else {
            Refresh::Unchanged
        })
    }

    /// Reads each named skill again from `catalog`, or `None` when cancelled.
    async fn reload_skills(
        &self,
        catalog: Arc<quip_tools::skills::SkillCatalog>,
        names: BTreeSet<String>,
        cancellation: &Cancellation,
    ) -> Result<Option<BTreeMap<String, ContentBlock>>, ExecutorError> {
        let artifacts = StoredArtifacts(self.blobs.clone()).for_chat(self.secrets.as_ref());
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
                let result = catalog.load_tool(
                    serde_json::json!({"name":name}),
                    Invocation::Model,
                    &[],
                    &*artifacts,
                    &worker_cancellation,
                );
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
                    Err(ToolError::Invalid(reason)) => unavailable(&name, &reason),
                    Err(error) => {
                        return Some(Err(ExecutorError::Context(format!(
                            "Quip could not save the refreshed skill. Check its source and available storage before retrying. {error}"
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
        replacements.transpose()
    }

    /// The discovery snapshot is fixed for this turn. Only metadata enters the
    /// system prompt; instruction bodies arrive through explicit tool results.
    /// `load_skill` and the skills section come and go together: both need
    /// file reads in `permissions`, and `filter` to select `load_skill`,
    /// which it does with `read` or `bash` unless told otherwise.
    pub(super) fn skill_index_patch(
        &self,
        projection: &NativeProjection,
        patch: &mut SystemPatch,
        permissions: Option<AgentPermissions>,
        filter: &ToolFilter,
    ) -> Result<(), ExecutorError> {
        let catalog = self
            .skill_catalog
            .as_ref()
            .filter(|_| self.tool_enabled(LOAD_SKILL_TOOL, permissions, filter));
        let index = catalog
            .map(|catalog| catalog.prompt_index())
            .transpose()
            .map_err(|error| {
                ExecutorError::Context(format!("Quip could not build the skill index. {error}"))
            })?
            .filter(|index| !index.is_empty());
        if !projection
            .system
            .section_matches(SKILLS_SECTION, index.as_deref())
        {
            patch
                .sections
                .push((SKILLS_SECTION.into(), index.map(SectionText::from)));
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
        if !store_within_record_limit(patch, &self.blobs)? {
            return Err(ExecutorError::Context("The system update with skill metadata exceeds the journal record limit. Reduce the skill discovery index budget and retry.".into()));
        }
        Ok(())
    }

    pub(super) async fn active_skills(
        &self,
        branch: BranchId,
    ) -> Result<Vec<ActiveSkill>, ExecutorError> {
        let loaded = self.load_context(branch, None).await?;
        Ok(loaded
            .projection
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(ActiveSkill::from_content)
            .collect())
    }
}

/// What replaces a loaded skill the turn cannot offer.
fn unavailable(name: &str, reason: &str) -> ContentBlock {
    ContentBlock::text(format!(
        "Previously loaded skill {name:?} is unavailable for this turn: {reason}. Its earlier instructions are no longer part of the active context."
    ))
}

struct RefreshDropGuard(Cancellation);
impl Drop for RefreshDropGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}
