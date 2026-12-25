//! A sensitive native exchange borrows the sole reader, so a later
//! focus gain cannot replace a lost binding while it is in flight.
//! The exchange must own its socket. Loss drops the operation and any
//! returned socket, even when the final check follows an acknowledgment.
use super::Focus;
use crate::terminal::input::{Input, Rejected};
use tokio_util::sync::CancellationToken;

pub(crate) struct Native<'a> {
    focus: &'a mut Focus,
    input: &'a mut Input,
    owner: &'a CancellationToken,
    size: (u16, u16),
}

pub(crate) struct Checkpoint(tokio::sync::mpsc::Sender<tokio::sync::oneshot::Sender<()>>);

impl Checkpoint {
    pub(crate) async fn confirm(&self) -> bool {
        let (send, receive) = tokio::sync::oneshot::channel();
        self.0.send(send).await.is_ok() && receive.await.is_ok()
    }
}

impl<'a> Native<'a> {
    pub(crate) fn new(
        focus: &'a mut Focus,
        input: &'a mut Input,
        owner: &'a CancellationToken,
    ) -> Result<Self, Rejected> {
        let Some(size) = focus
            .size(input)
            .filter(|_| focus.verified() && !owner.is_cancelled())
        else {
            focus.lost();
            input.cancel();
            return Err(Rejected);
        };
        Ok(Self {
            focus,
            input,
            owner,
            size,
        })
    }

    /// Recheck on entry and after each sensitive response. During a
    /// stall, only tmux needs a periodic child process. Any pending
    /// input, including a partial focus report, belongs to the old view.
    pub(crate) async fn run<T>(
        &mut self,
        operation: impl Future<Output = T>,
    ) -> Result<T, Rejected> {
        self.transfer(|_| operation).await
    }

    // The reader stays the sole owner of focus and input. The writer
    // must ask it again after receiving permission from the daemon.
    pub(crate) async fn transfer<T, F: Future<Output = T>>(
        &mut self,
        start: impl FnOnce(Checkpoint) -> F,
    ) -> Result<T, Rejected> {
        let (sender, mut requests) = tokio::sync::mpsc::channel(1);
        let operation = start(Checkpoint(sender));
        let mut pending = Pending {
            focus: self.focus,
            input: self.input,
            accepted: false,
        };
        tokio::pin!(operation);
        loop {
            pending.check(self.owner, self.size).await?;
            let deadline = pending.focus.deadline();
            tokio::select! {
                biased;
                () = self.owner.cancelled() => return Err(Rejected),
                _ = pending.input.wait() => return Err(Rejected),
                () = async {
                    if let Some(at) = deadline {
                        tokio::time::sleep_until(at).await;
                    } else {
                        std::future::pending().await
                    }
                } => continue,
                Some(reply) = requests.recv() => {
                    pending.check(self.owner, self.size).await?;
                    reply.send(()).map_err(|_| Rejected)?;
                }
                value = &mut operation => {
                    pending.check(self.owner, self.size).await?;
                    pending.accepted = true;
                    return Ok(value);
                }
            }
        }
    }
}

struct Pending<'a> {
    focus: &'a mut Focus,
    input: &'a mut Input,
    accepted: bool,
}

impl Pending<'_> {
    async fn check(&mut self, owner: &CancellationToken, size: (u16, u16)) -> Result<(), Rejected> {
        if !self.ready(owner, size) || !self.focus.recheck().await || !self.ready(owner, size) {
            return Err(Rejected);
        }
        Ok(())
    }

    fn ready(&mut self, owner: &CancellationToken, size: (u16, u16)) -> bool {
        !owner.is_cancelled()
            && self.focus.size(self.input) == Some(size)
            && self.input.idle().unwrap_or(false)
    }
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if !self.accepted {
            self.focus.lost();
            self.input.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::input::{Feedback, pair};
    use std::{future::pending, os::fd::OwnedFd, time::Duration};

    fn fixture() -> (OwnedFd, Input, Focus, CancellationToken) {
        let (writer, tty) = pair().unwrap();
        (
            writer,
            Input::new(&tty).unwrap(),
            Focus::synthetic(),
            CancellationToken::new(),
        )
    }

    #[tokio::test]
    async fn native_transfer_cannot_create_focus_or_reuse_a_stale_approval() {
        let (_writer, mut input, mut focus, owner) = fixture();
        focus.lost();
        focus.gained();
        assert!(Native::new(&mut focus, &mut input, &owner).is_err());
        let (_writer, mut input, mut focus, owner) = fixture();
        let mut native = Native::new(&mut focus, &mut input, &owner).unwrap();
        assert_eq!(native.run(async { 42 }).await.unwrap(), 42);
        native.focus.fail_probe();
        assert!(
            native
                .run(async { panic!("transfer started after loss") })
                .await
                .is_err()
        );
        assert!(!focus.verified());
        assert_eq!(input.feedback(), Some(Feedback::Blocked));
    }

    #[tokio::test]
    async fn a_different_display_size_rejects_the_transfer_before_its_first_poll() {
        let (_writer, mut input, mut focus, owner) = fixture();
        let mut native = Native::new(&mut focus, &mut input, &owner).unwrap();
        native.size.0 += 1;
        assert!(native.run(async { panic!("stale frame") }).await.is_err());
        assert!(!focus.verified());
    }

    #[tokio::test]
    async fn losing_the_primary_during_a_reply_drops_the_returned_resource() {
        let (_writer, mut input, mut focus, owner) = fixture();
        let mut native = Native::new(&mut focus, &mut input, &owner).unwrap();
        let resource = CancellationToken::new();
        let receipt = native
            .run(async {
                owner.cancel();
                resource.clone().drop_guard()
            })
            .await;
        assert!(receipt.is_err());
        assert!(resource.is_cancelled());
        assert!(!focus.verified());
    }

    #[tokio::test]
    async fn private_bodies_need_separate_foreground_confirmations() {
        let (_writer, mut input, mut focus, owner) = fixture();
        let mut native = Native::new(&mut focus, &mut input, &owner).unwrap();
        let mut writes = 0;
        let count = &mut writes;
        let cancel = owner.clone();
        let result = native
            .transfer(|check| async move {
                assert!(check.confirm().await);
                *count += 1;
                cancel.cancel();
                if check.confirm().await {
                    *count += 1;
                }
            })
            .await;
        assert!(result.is_err());
        assert_eq!(writes, 1);
        assert!(!focus.verified());
        assert_eq!(input.feedback(), Some(Feedback::Blocked));
    }

    #[tokio::test]
    async fn a_focus_loss_and_gain_in_one_read_cancel_a_stalled_native_transfer() {
        let (writer, mut input, mut focus, owner) = fixture();
        let mut native = Native::new(&mut focus, &mut input, &owner).unwrap();
        let operation = async {
            assert_eq!(rustix::io::write(&writer, b"\x1b[O\x1b[I").unwrap(), 6);
            pending::<()>().await
        };
        assert!(
            tokio::time::timeout(Duration::from_secs(2), native.run(operation))
                .await
                .unwrap()
                .is_err()
        );
        assert!(!focus.verified());
        assert!(input.ready().unwrap());
        assert_eq!(input.feedback(), Some(Feedback::Blocked));
    }

    #[tokio::test]
    async fn cancelling_a_native_exchange_invalidates_the_binding() {
        let (_writer, mut input, mut focus, owner) = fixture();
        let mut native = Native::new(&mut focus, &mut input, &owner).unwrap();
        tokio::select! {
            biased;
            _ = native.run(pending::<()>()) => panic!("unexpected transfer completion"),
            () = std::future::ready(()) => {}
        }
        assert!(!focus.verified());
        assert_eq!(input.feedback(), Some(Feedback::Blocked));
    }
}
