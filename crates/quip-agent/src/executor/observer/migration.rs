//! The approved memory reviewer writes the parent's working notes. Only
//! that document gets an editorial pass. Never observe the reviewer's
//! conversation, history pages, tools or reasoning.
use super::*;

impl Executor {
    pub(in crate::executor) async fn finish_observer_memory(
        &self,
        lease: RunLease,
        reviewer: SessionId,
        stop: &Cancellation,
    ) -> Option<()> {
        let tools = self.coordinated.as_ref()?;
        let parent = tools.migration_branch()?.session_id;
        if self.private || !self.can_finish_review() || stop.is_cancelled() {
            return None;
        }
        let settings = self.journal.observer_settings(parent).await.ok()?;
        if !settings.enabled || !self.review_access(parent, reviewer).await {
            return None;
        }
        let privacy = ActiveRevision::read(self.secrets.as_deref())?;
        if privacy.entries != 0 {
            return None;
        }
        let original = tools.observer_memory().await?;
        if original.trim().is_empty()
            || KnownSecrets::default().redact_generated(&original) != original
            || self
                .secrets
                .as_deref()
                .is_some_and(|s| s.redact(&original) != original)
        {
            return None;
        }
        // The reviewer's sanctioned route is pinned to its parent. Do
        // not borrow a second chat's route or copy a child projection.
        let review = Review {
            lease,
            session: reviewer,
            settings,
            purpose: Purpose::Memory,
            feed: &feed::Feed::default(),
            memory: Some(&original),
            stop,
            privacy,
            changed: original.len(),
        };
        let text = tokio::time::timeout(
            std::time::Duration::from_secs(45),
            self.observer_request(&review),
        )
        .await
        .ok()??;
        let revised = notes::apply(&original, text.trim(), self.secrets.as_deref())?;
        if self.journal.observer_settings(parent).await.ok()? != settings
            || !self.review_access(parent, reviewer).await
            || ActiveRevision::read(self.secrets.as_deref()) != Some(privacy)
            || stop.is_cancelled()
        {
            return None;
        }
        tools.refine_memory(original, revised).await.then_some(())
    }

    async fn review_access(&self, parent: SessionId, reviewer: SessionId) -> bool {
        for session in [parent, reviewer] {
            let Ok(filter) = self.current_tool_filter(session).await else {
                return false;
            };
            if !["read", "edit", "finish_memory_review"]
                .iter()
                .all(|name| filter.enables(name))
            {
                return false;
            }
        }
        true
    }

    pub(super) async fn observer_allowed(&self, review: &Review<'_>) -> bool {
        if let Some(parent) = self
            .coordinated
            .as_ref()
            .and_then(|tools| tools.migration_branch())
        {
            return review.purpose == Purpose::Memory
                && self.can_finish_review()
                && self.journal.observer_settings(parent.session_id).await.ok()
                    == Some(review.settings)
                && self.review_access(parent.session_id, review.session).await;
        }
        self.parent_observer(review.session).await == review.settings
            && (review.memory.is_none()
                || self
                    .notes_access(review.session, review.purpose == Purpose::Memory)
                    .await)
    }
}
