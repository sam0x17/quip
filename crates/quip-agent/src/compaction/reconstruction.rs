//! Enforce the limit on the history the next request will actually replay.
//! The summary's storage bound and the model's request ceiling are separate.
use super::*;

pub(super) const REWRITES: u8 = 3;

pub(super) fn rewrite_limit() -> String {
    format!(
        "The summary still did not fit after {REWRITES} shorter attempts. Your history is intact. Raise the reconstruction target in /settings or choose a larger window in /model."
    )
}

impl CompactionError {
    /// Only recognize exact diagnostics the controller persists on a blocked
    /// run. An unrelated error containing the same words must stay blocked.
    pub fn is_reconstruction_limit(reason: &str) -> bool {
        if reason.starts_with("The summary still did not fit") {
            return reason == rewrite_limit();
        }
        let Some((needed, rest)) = reason
            .strip_prefix("Compacted history needs about ")
            .and_then(|body| body.split_once(" tokens, above the reconstruction limit of "))
        else {
            return false;
        };
        let Some((bound, _)) = rest.split_once('.') else {
            return false;
        };
        let (Ok(tokens), Ok(limit)) = (needed.parse::<u64>(), bound.parse::<u64>()) else {
            return false;
        };
        tokens > limit && reason == (Self::ReconstructionTooLarge { tokens, limit }).to_string()
    }
}

impl CompactionPlan<'_> {
    pub(super) fn checkpoint_limit(&self) -> u64 {
        self.policy
            .reconstruction()
            .tokens
            .min(
                self.policy.trigger_tokens().saturating_sub(
                    self.fixed_costs
                        .total()
                        .saturating_sub(notes_tokens(&self.controller_notes)),
                ),
            )
            .saturating_sub(self.estimated_retained_tokens.tokens)
    }

    pub(super) fn wrapped_summary(&self, draft: &str) -> String {
        with_import_notices_and_end(
            &self.import_notices,
            &neutralize_notice_lines(draft),
            self.import_end,
        )
    }

    pub(super) fn checkpoint_cost(&self, summary: &str, turns: &[String]) -> u64 {
        self.estimator.message_tokens(&checkpoint_message(
            summary,
            turns,
            &self.controller_notes,
            &self.pending_replies,
        ))
    }

    pub(super) fn check_history(&self, checkpoint: u64) -> Result<(), CompactionError> {
        if checkpoint > self.checkpoint_limit() {
            let tokens = checkpoint.saturating_add(self.estimated_retained_tokens.tokens);
            let limit = self.policy.reconstruction().tokens;
            if tokens > limit {
                return Err(CompactionError::ReconstructionTooLarge { tokens, limit });
            }
            return Err(CompactionError::SummaryTooLarge {
                tokens: checkpoint,
                limit: self.checkpoint_limit(),
            });
        }
        Ok(())
    }

    /// Leave room for at least one nonempty character. If even the framing
    /// cannot fit, no amount of retrying the model can resolve the problem.
    pub(super) fn summary_room(&self) -> Result<u64, CompactionError> {
        let minimum = self.checkpoint_cost(&self.wrapped_summary("x"), &[]);
        self.check_history(minimum)?;
        Ok(self
            .checkpoint_limit()
            .saturating_sub(minimum)
            .saturating_add(1))
    }
}

impl PreparedCheckpoint {
    /// Reprice the exact projection after optional observation and redaction.
    /// No journal write can precede this last check.
    pub fn into_checked_payload(
        mut self,
        estimator: &dyn ContextEstimator,
    ) -> Result<NodePayload, CompactionError> {
        let count = |value: &Self| {
            let mut notes = value.controller_notes.clone();
            notes.push_str(&value.observations);
            if let Some(recent) = &value.recent_tools {
                notes.push_str(&recent.text);
            }
            estimator.message_tokens(&checkpoint_message(
                &value.summary,
                &value.user_turns,
                &notes,
                &value.pending_replies,
            ))
        };
        let mut tokens = count(&self);
        if tokens > self.checkpoint_limit {
            self.observations.clear();
            if let Some(recent) = &mut self.recent_tools {
                recent.text.clear();
            }
            tokens = count(&self);
        }
        if tokens > self.checkpoint_limit && !self.user_turns.is_empty() {
            self.user_turns.clear();
            tokens = count(&self);
        }
        if tokens > self.checkpoint_limit {
            return Err(CompactionError::ReconstructionTooLarge {
                tokens: tokens.saturating_add(self.retained_tokens),
                limit: self.checkpoint_limit.saturating_add(self.retained_tokens),
            });
        }
        Ok(self.into_payload())
    }
}

impl TranscriptCursor<'_> {
    // Look ahead in the serializer without opening any deferred content.
    pub(super) fn exhausted(&self) -> bool {
        self.pending.is_none()
            && self.open.is_none()
            && self
                .active_blob
                .as_ref()
                .is_none_or(|blob| blob.offset == blob.source.byte_length)
            && self.fragments.clone().all(|piece| piece.byte_length() == 0)
    }
}

impl SummaryOptions<'_, '_> {
    pub(super) fn rewrite_budget(
        &self,
        attempt: u8,
        allowance: u64,
    ) -> Result<u64, CompactionError> {
        let plan = self.checkpoint.ok_or(CompactionError::InvalidProjection(
            "missing checkpoint on reconstruction retry",
        ))?;
        // Leave slack for Markdown escaping and differences between the
        // generation tokenizer and the destination's history estimator.
        let room = plan.summary_room()?.min(self.maximum_tokens).min(allowance);
        Ok((room * u64::from(REWRITES + 1 - attempt) / u64::from(REWRITES + 1)).max(1))
    }

    pub(super) fn rewrite_prompt(attempt: u8, budget: u64, concise: &str) -> String {
        let bytes = bytes_within(budget).max(1);
        format!(
            "Rewrite {attempt} of {REWRITES}. The complete handoff must fit in {bytes} UTF-8 bytes. {concise}"
        )
    }
}
