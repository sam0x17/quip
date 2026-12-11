//! Import reviewed chats of the earlier install after setup has committed the new service.

use super::*;
use crate::migration::ReviewedChatBatch;

#[cfg(test)]
mod tests;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PendingChatImport {
    version: u32,
    service_id: String,
    generation: u64,
    digest: String,
    phase: Phase,
    batch: ReviewedChatBatch,
    receipts: Vec<Receipt>,
    failure: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Draining,
    Importing,
    Restarting,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    session_id: SessionId,
    reopened_branch: BranchId,
    revision: Revision,
    read_only: bool,
    applied: bool,
}

#[derive(Serialize)]
pub struct ChatImportReport {
    pub imported: Vec<ChatImportReceipt>,
    pub failure: Option<ChatImportFailure>,
    pub remaining: usize,
}

#[derive(Serialize)]
pub struct ChatImportReceipt {
    #[serde(serialize_with = "crate::migration::serialize_path")]
    pub path: PathBuf,
    pub sha256: String,
    #[serde(flatten)]
    receipt: Receipt,
}

#[derive(Serialize)]
pub struct ChatImportFailure {
    #[serde(serialize_with = "crate::migration::serialize_path")]
    pub path: PathBuf,
    pub error: String,
}

pub(super) fn require_no_chat_import(layout: &Layout) -> ServiceResult<()> {
    if ownership::read_chat_import(layout)?.is_some() {
        Err(ServiceError::Degraded(
            "rerun quip setup to finish importing chats".into(),
        ))
    } else {
        Ok(())
    }
}

impl ServiceManager {
    /// Resume an interrupted side of an already approved setup chat import.
    pub async fn recover_chat_import(&self) -> ServiceResult<Option<ChatImportReport>> {
        // A fresh installation has no bound state directory yet.
        if !self
            .spec
            .paths
            .config
            .join("service")
            .join(ownership::CHAT_IMPORT_RECORD)
            .try_exists()?
        {
            return Ok(None);
        }
        let layout = ownership::paths(&self.spec, false)?;
        let _lock = ownership::lock(&layout)?;
        let Some(pending) = ownership::read_chat_import(&layout)? else {
            return Ok(None);
        };
        update::require_no_update(&layout)?;
        self.verify_cutover(&layout).await?;
        if ownership::setup_pending(&layout)? {
            return Err(ServiceError::Degraded(
                "setup and chat import both have pending operations".into(),
            ));
        }
        self.finish_chat_import(&layout, required(&layout)?, pending)
            .await
            .map(Some)
    }

    /// Import the reviewed batch into a verified Quip service after activation.
    /// The service lock spans shutdown, all chat commits, and restart.
    pub async fn import_reviewed_chats(
        &self,
        activated: &ServiceStatus,
        batch: ReviewedChatBatch,
    ) -> ServiceResult<ChatImportReport> {
        let layout = ownership::paths(&self.spec, false)?;
        let _lock = ownership::lock(&layout)?;
        update::require_no_update(&layout)?;
        setup::require_no_setup(&layout)?;
        require_no_chat_import(&layout)?;
        self.verify_cutover(&layout).await?;
        let manifest = required(&layout)?;
        let status = self.status_from(&layout, &manifest).await?;
        if status.service_id != activated.service_id
            || status.generation != activated.generation
            || status.executable != activated.executable
            || status.manager_state != ManagerState::Running
            || status.daemon.is_none()
            || status.pending.is_some()
            || !status.enabled
            || status.inhibited
        {
            return Err(ServiceError::Busy(
                "the verified setup generation must be running to import chats".into(),
            ));
        }
        let pending = PendingChatImport {
            version: 1,
            service_id: layout.identity.service_id.clone(),
            generation: manifest.generation,
            digest: manifest.current.digest.clone(),
            phase: Phase::Draining,
            batch,
            receipts: Vec::new(),
            failure: None,
        };
        pending.validate(&manifest)?;
        ownership::begin_chat_import(&layout, &pending, pending.batch.len())?;
        self.finish_chat_import(&layout, manifest, pending).await
    }

    async fn finish_chat_import(
        &self,
        layout: &Layout,
        mut manifest: Manifest,
        mut pending: PendingChatImport,
    ) -> ServiceResult<ChatImportReport> {
        pending.validate(&manifest)?;
        if pending.phase == Phase::Draining {
            let before = manifest.clone();
            if let Err(error) = self.stop_with_transition_wait(layout, &mut manifest).await {
                // A clean refusal leaves the service open and no chat data has
                // been written. Ambiguous stops keep their recovery record.
                if matches!(error, ServiceError::Busy(_))
                    && manifest == before
                    && before.pending.is_none()
                    && before.current.enabled
                    && !before.current.inhibited
                {
                    ownership::remove_chat_import(layout)?;
                }
                return Err(error);
            }
            pending.phase = Phase::Importing;
            ownership::save_chat_import(layout, &pending)?;
        }
        if pending.phase == Phase::Importing {
            if !manifest.current.inhibited || manifest.current.enabled || manifest.pending.is_some()
            {
                return Err(ServiceError::Degraded(
                    "chat import requires a stopped and inhibited setup generation".into(),
                ));
            }
            self.apply_chat_batch(layout, &mut pending)?;
        }
        if manifest.pending.as_deref() == Some("start_failed") {
            self.stop_with_transition_wait(layout, &mut manifest)
                .await?;
        }
        self.start_inner(layout, &mut manifest).await.map_err(|error| {
            ServiceError::Degraded(format!(
                "the chat import report is saved. Rerun quip setup to restart the verified generation ({error})"
            ))
        })?;
        ownership::remove_chat_import(layout)?;
        Ok(pending.report())
    }

    fn apply_chat_batch(
        &self,
        layout: &Layout,
        pending: &mut PendingChatImport,
    ) -> ServiceResult<()> {
        match pending.batch.open(&self.spec.paths) {
            Ok(mut writer) => {
                while pending.receipts.len() < pending.batch.len() {
                    match writer.apply(&pending.batch, pending.receipts.len()) {
                        Ok(outcome) => {
                            pending.receipts.push(Receipt {
                                session_id: outcome.revision.session_id,
                                reopened_branch: outcome.revision.reopened_branch,
                                revision: outcome.revision.revision,
                                read_only: outcome.revision.read_only,
                                applied: outcome.applied,
                            });
                            // The SQLite receipt is sufficient to replay this
                            // row until the completed batch report is saved.
                        }
                        Err(error) => {
                            pending.failure = Some(failure_summary(&error.to_string()));
                            break;
                        }
                    }
                }
            }
            Err(error) => pending.failure = Some(failure_summary(&error.to_string())),
        }
        pending.phase = Phase::Restarting;
        ownership::save_chat_import(layout, pending)
    }
}

impl PendingChatImport {
    fn validate(&self, manifest: &Manifest) -> ServiceResult<()> {
        if self.version != 1
            || self.service_id != manifest.identity.service_id
            || self.generation != manifest.generation
            || self.digest != manifest.current.digest
        {
            return Err(ServiceError::Ownership(
                "pending chat import belongs to a different setup generation".into(),
            ));
        }
        let receipts = self.receipts.len();
        let selected = self.batch.len();
        if selected == 0
            || receipts > selected
            || (self.phase == Phase::Draining && receipts > 0)
            || (self.failure.is_some() && (self.phase != Phase::Restarting || receipts == selected))
            || (self.phase == Phase::Restarting && self.failure.is_none() && receipts != selected)
        {
            return Err(ServiceError::Invalid(
                "invalid pending chat import progress".into(),
            ));
        }
        self.batch
            .validate()
            .map_err(|error| ServiceError::Invalid(error.to_string()))
    }

    fn report(self) -> ChatImportReport {
        let completed = self.receipts.len();
        let failure = self.failure.map(|error| ChatImportFailure {
            path: self.batch.entries[completed].path.clone(),
            error,
        });
        let remaining = self.batch.len() - completed - usize::from(failure.is_some());
        let imported = self
            .batch
            .entries
            .into_iter()
            .zip(self.receipts)
            .map(|(row, receipt)| ChatImportReceipt {
                path: row.path,
                sha256: row.sha256,
                receipt,
            })
            .collect();
        ChatImportReport {
            imported,
            failure,
            remaining,
        }
    }
}

fn failure_summary(error: &str) -> String {
    let mut boundary = error.len().min(1024);
    while !error.is_char_boundary(boundary) {
        boundary -= 1;
    }
    error[..boundary].to_owned()
}
