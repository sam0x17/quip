//! A durable chat starts with the exact decision of its opening draft.
//! The draft already ran the new-chat baseline. Running it again after
//! preparation could approve resources added in the meantime.

use super::*;
use crate::trust::{Snapshot, store::FirstGrant};
use quip_types::{DecisionSource, FirstTurnTrust};

/// No grant is visible until the journal's sole writer owns the new ID.
pub(crate) struct FirstTurnAdmission {
    trust: Arc<ProjectTrust>,
    target: SessionId,
    draft: Arc<EphemeralChat>,
    grant: Option<Grant>,
    snapshot: Arc<Snapshot>,
    policy: DefaultProjectTrust,
    write: Option<FirstGrant>,
}

impl ProjectTrust {
    pub(super) fn saved_grant(&self, id: SessionId, snapshot: &Snapshot) -> Option<Grant> {
        let grant = snapshot.grant(id)?;
        (lock(&self.orphaned).get(&id) != Some(&grant.revision)).then(|| grant.clone())
    }

    pub(crate) async fn prepare_first_turn(
        self: &Arc<Self>,
        draft: Arc<EphemeralChat>,
        target: Session,
        extensions: LaunchExtensions,
        reviewed: FirstTurnTrust,
    ) -> Result<FirstTurnAdmission, ProtocolError> {
        if draft.is_anonymous() || draft.id == target.id || target.root_id != target.id {
            return Err(TrustError::OtherChat.into());
        }
        self.settle_baseline(draft.id, &Cancellation::new()).await;
        if lock(&self.baselines).contains_key(&draft.id) {
            return Err(protocol(ErrorCode::Busy, "Waiting for project trust."));
        }
        let source = ChatSource::find(&draft.journal, Some(&draft), draft.id).await?;
        let trust = self.clone();
        self.run(move || {
            let id = target.id;
            let destination = ChatSource::new(target, None);
            let snapshot = trust.store.snapshot();
            let grant = lock(&draft.trust_grant).clone();
            let policy = trust.read_policy().ok_or(TrustError::Conflict)?;
            if snapshot.problem.is_some() || snapshot.grant(id).is_some() {
                return Err(TrustError::Conflict.into());
            }
            // A changed environment or session ID can change executable
            // resolution even when the same working directory is used.
            for chat in [source, destination] {
                let mut context = chat.context(&trust.paths)?;
                context.extensions = extensions.clone();
                let scan = trust.scan(&context).map_err(scan_error)?;
                let evaluation = evaluate(&scan, grant.as_ref(), &snapshot, policy);
                if FirstTurnTrust::from(&evaluation.view(chat.session.id)) != reviewed
                    || grant.as_ref().is_some_and(|grant| {
                        evaluation.folder.source != DecisionSource::Grant
                            || !matches_review(grant, &scan, reviewed.prompt.is_some())
                    })
                {
                    return Err(TrustError::Conflict.into());
                }
            }
            // Prepare the file without holding a lock across the
            // supervisor queue. The writer rechecks before publication.
            let write = grant
                .as_ref()
                .map(|grant| trust.store.first_grant(id, grant, &snapshot))
                .transpose()
                // The supervisor replays the original receipt before
                // returning a preparation error. No write was attempted,
                // so the editor can release this request for correction.
                .map_err(|error| match error {
                    TrustError::StoreFull | TrustError::StoreInvalid(_) | TrustError::Io(_) => {
                        protocol(ErrorCode::InvalidRequest, error.to_string())
                    }
                    other => ProtocolError::from(other),
                })?;
            Ok(FirstTurnAdmission {
                trust,
                target: id,
                draft,
                grant,
                snapshot,
                policy,
                write,
            })
        })
        .await
    }
}

// Under the "always" policy a changed resource can start without a
// prompt. That still cannot expand a session-only approval.
fn matches_review(grant: &Grant, scan: &ProjectScan, dismissed: bool) -> bool {
    // Only the original grant is copied, never the current scan. A matching
    // question means the daemon still withholds the changed resources.
    !grant.trusted
        || (!scan.truncated
            && grant.approved.as_ref().is_some_and(|approved| {
                dismissed || approved.manifest_digest == scan.manifest_digest
            }))
}

impl FirstTurnAdmission {
    pub(crate) fn owns(&self, draft: &Arc<EphemeralChat>) -> bool {
        Arc::ptr_eq(&self.draft, draft)
    }

    /// Called inside the journal job, after any historical receipt lookup.
    /// A crash before the SQLite commit leaves a grant without a chat,
    /// collected at startup before the socket opens. A lost reply after
    /// commit must leave the new chat's decision intact.
    pub(crate) fn commit<T>(
        self,
        store: &mut Store,
        accept: impl FnOnce(&mut Store) -> quip_store::Result<T>,
    ) -> quip_store::Result<T> {
        match store.get_session(self.target) {
            Err(StoreError::NotFound { .. }) => {}
            Err(error) => return Err(error),
            Ok(_) => return Err(StoreError::Conflict("chat ID already in use".into())),
        }
        let _writer = self.write.as_ref().map(FirstGrant::try_lock).transpose()?;
        let current = self.draft.trust_grant.try_lock().map_err(|_| {
            StoreError::Busy("Project trust is being updated. Try again shortly.".into())
        })?;
        let saved = self.trust.store.snapshot();
        if *current != self.grant
            || saved.problem.is_some()
            || saved.file != self.snapshot.file
            || self.trust.read_policy() != Some(self.policy)
        {
            return Err(StoreError::Conflict(TrustError::Conflict.to_string()));
        }
        let Some(write) = &self.write else {
            return accept(store);
        };
        // A publish error can follow the rename. Undo it too, while the
        // trust store and destination are both still exclusively held.
        // Fence the ID across a process crash or an unavailable trust
        // file. A different create cannot later inherit this grant.
        store.reserve_first_id(self.target)?;
        let result = write
            .publish()
            .map_err(|error| StoreError::Invalid(error.to_string()))
            .and_then(|()| {
                // Refresh the last good snapshot before acceptance. If
                // the file then becomes unreadable, a refusal still wins.
                let staged = self.trust.store.snapshot();
                if staged.problem.is_some() || staged.grant(self.target) != self.grant.as_ref() {
                    return Err(StoreError::Conflict(TrustError::Conflict.to_string()));
                }
                lock(&self.trust.orphaned).remove(&self.target);
                accept(store)
            });
        if result.is_err()
            && matches!(
                store.get_session(self.target),
                Err(StoreError::NotFound { .. })
            )
        {
            let undone = write.undo();
            if let Some(grant) = self.trust.store.snapshot().grant(self.target) {
                lock(&self.trust.orphaned).insert(self.target, grant.revision);
            }
            undone.map_err(|error| StoreError::Invalid(error.to_string()))?;
            store.release_first_id(self.target)?;
        }
        result
    }
}
