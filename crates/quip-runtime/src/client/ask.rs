//! A response stays on one dedicated local connection. In particular, the
//! private body is never part of the serialized request or its receipt.
use super::*;
use secret_use::{Exchange, MAX_REVIEW_MS, NativeAsk, NativeUse, Reply};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn unavailable() -> RuntimeError {
    RuntimeError::State("Private entry unavailable.".into())
}

impl Client {
    fn ask_peer(&self) -> Result<u32> {
        if self
            .review
            .as_ref()
            .is_some_and(|r| r.staged_native.is_some())
            || self.stream.as_ref().is_none_or(|s| !s.buffer().is_empty())
        {
            return Err(unavailable());
        }
        self.local_review_peer().ok_or_else(unavailable)
    }

    async fn ask_exchange(&mut self, peer: u32, exchange: Exchange) -> Result<Reply> {
        if self.ask_peer()? != peer {
            return Err(unavailable());
        }
        let result = self
            .request(ClientAction::SecretReview(Box::new(exchange)))
            .await;
        match result {
            Ok(ServerResult::SecretReview(reply)) if self.ask_peer()? == peer => Ok(*reply),
            _ => Err(unavailable()),
        }
    }

    /// The terminal also checks the assignments on its primary connection
    /// and keeps the earliest observed deadline for this exact snapshot.
    #[doc(hidden)]
    pub async fn inspect_use(&mut self, attachment: CommandId) -> Result<Option<(NativeUse, u64)>> {
        let mut socket = self.take_native_transport();
        let peer = socket.ask_peer()?;
        if attachment.0.is_nil() {
            return Err(unavailable());
        }
        let result = match socket
            .ask_exchange(peer, Exchange::InspectUse { attachment })
            .await?
        {
            Reply::UsePending {
                review: None,
                remaining_ms: 0,
            } => None,
            Reply::UsePending {
                review: Some(review),
                remaining_ms,
            } if review.attachment == attachment
                && (1..=MAX_REVIEW_MS).contains(&remaining_ms)
                && review.valid() =>
            {
                Some((*review, remaining_ms))
            }
            _ => return Err(unavailable()),
        };
        *self = socket;
        Ok(result)
    }

    /// A receipt confirms only the decision. The tool reports its own result.
    #[doc(hidden)]
    pub async fn approve_use(&mut self, review: &NativeUse) -> Result<()> {
        self.decide_use(review, |review| Exchange::ApproveUse { review })
            .await
    }

    #[doc(hidden)]
    pub async fn decline_use(&mut self, review: &NativeUse) -> Result<()> {
        self.decide_use(review, |review| Exchange::DeclineUse { review })
            .await
    }

    async fn decide_use(
        &mut self,
        review: &NativeUse,
        decision: impl FnOnce(Box<NativeUse>) -> Exchange,
    ) -> Result<()> {
        // Interrupted decisions must not leave a late receipt on a reusable
        // stream. Restore the connection only after its own acknowledgment.
        let mut socket = self.take_native_transport();
        let peer = socket.ask_peer()?;
        if !review.valid()
            || socket
                .ask_exchange(peer, decision(Box::new(review.clone())))
                .await?
                != Reply::Recorded
        {
            return Err(unavailable());
        }
        *self = socket;
        Ok(())
    }

    #[doc(hidden)]
    pub async fn inspect_ask(&mut self, attachment: CommandId) -> Result<Option<(NativeAsk, u64)>> {
        let mut socket = self.take_native_transport();
        let peer = socket.ask_peer()?;
        if attachment.0.is_nil() {
            return Err(unavailable());
        }
        let result = match socket
            .ask_exchange(peer, Exchange::InspectAsk { attachment })
            .await?
        {
            Reply::Asked {
                ask: None,
                remaining_ms: 0,
            } => None,
            Reply::Asked {
                ask: Some(ask),
                remaining_ms,
            } if ask.valid()
                && ask.attachment == attachment
                && (1..=MAX_REVIEW_MS).contains(&remaining_ms) =>
            {
                Some((ask, remaining_ms))
            }
            _ => return Err(unavailable()),
        };
        *self = socket;
        Ok(result)
    }

    #[doc(hidden)]
    pub async fn decline_ask(&mut self, ask: NativeAsk) -> Result<()> {
        let mut socket = self.take_native_transport();
        let peer = socket.ask_peer()?;
        if !ask.valid()
            || socket
                .ask_exchange(peer, Exchange::DeclineAsk { ask })
                .await?
                != Reply::Recorded
        {
            return Err(unavailable());
        }
        *self = socket;
        Ok(())
    }

    /// Revalidate the foreground twice. If input was staged and approval
    /// then lapsed, dropping the connection discards the uncommitted body.
    #[doc(hidden)]
    pub async fn answer_ask<F: Future<Output = bool> + Send>(
        &mut self,
        ask: NativeAsk,
        value: &[u8],
        mut permit: impl FnMut() -> F,
    ) -> Result<()> {
        let mut socket = self.take_native_transport();
        let peer = socket.ask_peer()?;
        if !ask.valid()
            || !(1..=quip_secrets::active::MAX_BYTES).contains(&value.len())
            || value.contains(&0)
            || std::str::from_utf8(value).is_err()
        {
            return Err(unavailable());
        }
        let length = value.len() as u32;
        tokio::time::timeout(Duration::from_secs(3), async {
            let reply = socket
                .ask_exchange(peer, Exchange::AnswerAsk { ask, length })
                .await?;
            if reply != (Reply::ReceiveAnswer { ask, length })
                || !permit().await
                || socket.ask_peer()? != peer
            {
                return Err(unavailable());
            }
            let stream = socket.stream.as_mut().ok_or_else(unavailable)?.get_mut();
            stream.write_all(value).await.map_err(|_| unavailable())?;
            if stream.read_u8().await.ok() != Some(1)
                || !permit().await
                || socket
                    .ask_exchange(peer, Exchange::CommitAsk { ask })
                    .await?
                    != Reply::Recorded
            {
                return Err(unavailable());
            }
            Ok(())
        })
        .await
        .map_err(|_| unavailable())??;
        *self = socket;
        Ok(())
    }
}
