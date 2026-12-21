use crate::{Revision, Run, RunState};

/// A managed turn whose context would get smaller without a chat edit.
/// The existing blocked run carries the decision across disconnects.
/// A client must also verify the lease, model, revision and live choices
/// before offering or accepting a new size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextReduction {
    pub requested: u64,
    pub suggested: u64,
    pub model: String,
    pub revision: Revision,
}

impl ContextReduction {
    const INTRO: &str = "Context change needed for ";
    const ACTION: &str =
        "). Choose a smaller window in /model or restore capacity before resuming.";

    /// Keep the reason useful on older terminals and in unattended output.
    pub fn reason(&self) -> String {
        format!(
            "{}{}. The {}-token window no longer fits. {} tokens are available (chat settings revision {}{}",
            Self::INTRO,
            self.model,
            self.requested,
            self.suggested,
            self.revision,
            Self::ACTION
        )
    }

    /// Only accept the complete, canonical diagnostic from a blocked run.
    pub fn from_run(run: &Run) -> Option<Self> {
        if run.state != RunState::Blocked {
            return None;
        }
        Self::parse(run.reason.as_deref()?)
    }

    /// Validate a saved reason when checking if a held goal can be retried.
    pub fn parse(reason: &str) -> Option<Self> {
        let body = reason
            .strip_prefix(Self::INTRO)?
            .strip_suffix(Self::ACTION)?;
        let (model, body) = body.split_once(". The ")?;
        let (requested, body) = body.split_once("-token window no longer fits. ")?;
        let (suggested, revision) =
            body.split_once(" tokens are available (chat settings revision ")?;
        if model.is_empty()
            || model.len() > 128
            || !model
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
        {
            return None;
        }
        let value = Self {
            model: model.into(),
            requested: requested.parse().ok()?,
            suggested: suggested.parse().ok()?,
            revision: revision.parse().ok()?,
        };
        (value.suggested > 0 && value.suggested < value.requested && value.reason() == reason)
            .then_some(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_complete_context_reduction_can_trigger_a_choice() {
        let offer = ContextReduction {
            requested: 524_288,
            suggested: 245_760,
            model: "qwen4-standard".into(),
            revision: 3,
        };
        let reason = offer.reason();
        assert_eq!(ContextReduction::parse(&reason), Some(offer));
        for malformed in [
            format!("Provider said {reason}"),
            format!("{reason} extra"),
            reason.replace("standard", "standard\n"),
            reason.replace("245760", "524288"),
            reason.replace("245760", "0"),
            reason.replace("245760", "0245760"),
        ] {
            assert!(ContextReduction::parse(&malformed).is_none());
        }
    }
}
