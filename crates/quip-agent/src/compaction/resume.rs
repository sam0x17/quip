//! A shared-memory refusal ends the admission. Keep only the last
//! validated summary and enough information to replay its input locally.
//! No projection, open file or model lease survives the backoff.

use super::*;
use sha2::{Digest, Sha256};

/// One in-memory continuation per logical request. The caller must only
/// transfer it to a retry on the same session, model and engine generation.
/// A cancelled or retired request simply drops the handle.
#[derive(Clone, Default)]
pub struct SummaryRetry(Arc<Mutex<Option<Saved>>>);

struct Saved {
    policy: CompactionPolicy,
    source: Option<Revision>,
    initial: [u8; 32],
    key: Option<MarkerKey>,
    prefix: Prefix,
    summary: String,
    progress: CompactionProgress,
}

/// Recreate the actual boundaries, including chunks shrunk after a capacity
/// rejection. Never infer a cursor offset from the rendered byte count,
/// because a split data wrapper repeats its header and footer.
#[derive(Default)]
pub(super) struct Prefix {
    limits: Vec<usize>,
    digest: Sha256,
    pub(super) pending: Option<Pending>,
    /// Bound retries even if the pool sends this segment back to admission.
    pub(super) feedback: feedback::Feedback,
}

// A refusal can occur *after* a local capacity or length retry. Repeating
// that chunk must preserve its smaller input, prompt and output allowance.
pub(super) struct Pending {
    pub(super) limit: usize,
    pub(super) shorten: bool,
    pub(super) allow_growth: bool,
    pub(super) attempts: usize,
    pub(super) rewrite: u8,
    digest: [u8; 32],
}

impl Prefix {
    pub(super) fn refused(
        &mut self,
        limit: usize,
        shorten: bool,
        allow_growth: bool,
        attempts: usize,
        rewrite: u8,
        chunk: &str,
    ) {
        self.pending = Some(Pending {
            limit,
            shorten,
            allow_growth,
            attempts,
            rewrite,
            digest: Sha256::digest(chunk.as_bytes()).into(),
        });
    }

    pub(super) fn accepted(&mut self, limit: usize, chunk: &str) {
        self.limits.push(limit);
        hash_chunk(&mut self.digest, chunk);
    }
}

fn hash_chunk(hash: &mut Sha256, chunk: &str) {
    hash.update(chunk.len().to_le_bytes());
    hash.update(chunk.as_bytes());
}

fn initial(options: &SummaryOptions<'_, '_>) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash_chunk(&mut hash, &options.system_prompt);
    hash_chunk(&mut hash, options.previous);
    hash_chunk(&mut hash, options.initial);
    for turn in &options.user_turns {
        hash_chunk(&mut hash, turn);
    }
    hash.update(options.maximum_tokens.to_le_bytes());
    if let Some(plan) = options.checkpoint {
        hash.update(plan.checkpoint_limit().to_le_bytes());
        hash_chunk(&mut hash, &plan.controller_notes);
        hash_chunk(&mut hash, &plan.pending_replies);
    }
    if let Some(focus) = options.focus {
        hash_chunk(&mut hash, focus);
    }
    if let Some(observer) = options.observer {
        hash.update(b"observer");
        hash_chunk(&mut hash, observer);
    }
    hash.finalize().into()
}

impl SummaryRetry {
    pub(super) fn save(
        &self,
        options: &SummaryOptions<'_, '_>,
        cursor: &TranscriptCursor<'_>,
        prefix: Prefix,
        summary: String,
        progress: CompactionProgress,
    ) {
        *self.0.lock().expect("summary retry mutex") = Some(Saved {
            policy: options.policy,
            source: options.source,
            initial: initial(options),
            key: cursor
                .fragments
                .marking
                .as_ref()
                .map(|marks| marks.key.clone()),
            prefix,
            summary,
            progress,
        });
    }

    pub(super) async fn take(
        &self,
        options: &SummaryOptions<'_, '_>,
        cursor: &mut TranscriptCursor<'_>,
        cancellation: &Cancellation,
    ) -> Result<Option<(Prefix, String, CompactionProgress)>, CompactionError> {
        let Some(saved) = self.0.lock().expect("summary retry mutex").take() else {
            return Ok(None);
        };
        if saved.policy != options.policy
            || saved.source != options.source
            || saved.initial != initial(options)
        {
            return Ok(None);
        }

        // Use the original random delimiters only for this same summary.
        // A mismatch discards the clone and starts with the fresh key.
        let mut probe = cursor.clone();
        match (&mut probe.fragments.marking, saved.key) {
            (Some(marking), Some(key)) => Arc::make_mut(marking).key = key,
            (None, None) => {}
            _ => return Ok(None),
        }
        let mut digest = Sha256::new();
        for (index, &limit) in saved.prefix.limits.iter().enumerate() {
            if index != 0 && index % 16 == 0 {
                tokio::task::yield_now().await;
            }
            cancellation.check()?;
            let Some((chunk, next)) = probe.preview(limit)? else {
                return Ok(None);
            };
            hash_chunk(&mut digest, &chunk);
            probe = next;
        }
        if digest.finalize() != saved.prefix.digest.clone().finalize() {
            return Ok(None);
        }
        cancellation.check()?;
        if let Some(pending) = &saved.prefix.pending {
            let Some((chunk, _)) = probe.preview(pending.limit)? else {
                return Ok(None);
            };
            let actual: [u8; 32] = Sha256::digest(chunk.as_bytes()).into();
            if actual != pending.digest {
                return Ok(None);
            }
        }
        *cursor = probe;
        Ok(Some((saved.prefix, saved.summary, saved.progress)))
    }
}
