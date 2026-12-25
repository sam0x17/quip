//! Positive evidence belongs to a single native reader. Only a focus
//! report outside a paste can establish focus on a plain terminal.
use super::{Target, display, probe};
use crate::terminal::input::Input;
use std::{io, time::Duration};
use tokio::time::Instant;

const RECHECK: Duration = Duration::from_millis(200);

#[derive(Default)]
pub(crate) struct Focus {
    reported: bool,
    target: Option<Target>,
    next: Option<Instant>,
    #[cfg(test)]
    fixture: Option<fn() -> Option<Target>>,
}

impl Focus {
    pub(crate) fn verified(&self) -> bool {
        self.target.is_some()
    }

    pub(crate) fn request(&mut self) {
        self.next = Some(Instant::now());
    }

    pub(crate) fn gained(&mut self) {
        self.reported = true;
        self.request();
    }

    pub(crate) fn lost(&mut self) {
        self.reported = false;
        self.target = None;
        self.next = None;
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.next
    }

    async fn sample(&self) -> Option<Target> {
        #[cfg(test)]
        if let Some(sample) = self.fixture {
            return sample();
        }
        Box::pin(probe(|| display(&io::stdin(), &io::stdout())))
            .await
            .ok()
    }

    /// Never switch a live binding to a different client. A successful
    /// tmux probe is itself positive evidence, even without CSI I.
    pub(crate) async fn refresh(&mut self) -> bool {
        let Some(target) = self.sample().await.filter(|target| {
            (self.reported || target.focused_client())
                && self.target.as_ref().is_none_or(|prior| prior == target)
        }) else {
            self.lost();
            return false;
        };
        self.next = target.focused_client().then(|| Instant::now() + RECHECK);
        self.target = Some(target);
        true
    }

    /// A prompt may revalidate a binding but may never establish one.
    pub(crate) async fn recheck(&mut self) -> bool {
        self.verified() && self.refresh().await
    }

    pub(super) fn size(&self, input: &Input) -> Option<(u16, u16)> {
        #[cfg(test)]
        if self.fixture.is_some() {
            return Some((80, 24));
        }
        input.display_size(&io::stdout()).ok().flatten()
    }

    // The tmux probe can yield. A different valid display after it is
    // not evidence for the frame that was visible before the probe.
    pub(crate) async fn refresh_display(&mut self, input: &Input) -> bool {
        let size = self.size(input);
        if size.is_some() && self.refresh().await && self.size(input) == size {
            return true;
        }
        self.lost();
        false
    }

    #[cfg(test)]
    pub(crate) fn fail_probe(&mut self) {
        self.fixture = Some(|| None);
    }

    #[cfg(test)]
    pub(crate) fn synthetic() -> Self {
        Self {
            reported: true,
            target: Some(Target::fixture("/fixture/tty")),
            fixture: Some(|| Some(Target::fixture("/fixture/tty"))),
            next: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(id: u64) -> Target {
        Target {
            tty: "/fixture/tty".into(),
            client: Some(super::super::tmux::Attachment::fixture(id)),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn tmux_loss_or_replacement_interrupts_a_pending_native_exchange() {
        use crate::terminal::{foreground::Native, input::pair};
        use tokio_util::sync::CancellationToken;
        thread_local! {
            static ACTIVE: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
        }
        for next in [None, Some(2)] {
            let (_writer, tty) = pair().unwrap();
            let mut input = Input::new(&tty).unwrap();
            let owner = CancellationToken::new();
            ACTIVE.set(Some(1));
            let mut focus = Focus {
                fixture: Some(|| ACTIVE.get().map(client)),
                ..Focus::default()
            };
            assert!(focus.refresh_display(&input).await);
            let mut native = Native::new(&mut focus, &mut input, &owner).unwrap();
            let started = Instant::now();
            let exchange = native.run(async {
                ACTIVE.set(next);
                std::future::pending::<()>().await
            });
            assert!(
                tokio::time::timeout(Duration::from_secs(2), exchange)
                    .await
                    .unwrap()
                    .is_err()
            );
            assert!(Instant::now() >= started + RECHECK);
            assert!(!focus.verified());
            assert!(!input.idle().unwrap());
        }
    }

    #[tokio::test]
    async fn a_plain_display_needs_a_report_from_this_reader() {
        let mut focus = Focus::synthetic();
        focus.lost();
        assert!(!focus.refresh().await);
        focus.gained();
        assert!(!focus.verified());
        assert!(focus.refresh().await);
        assert!(focus.deadline().is_none());
        focus.lost();
        assert!(!focus.recheck().await);
        assert!(!focus.refresh().await);
    }

    #[tokio::test(start_paused = true)]
    async fn errors_and_client_replacement_revoke_even_a_reported_focus() {
        let replacements: [fn() -> Option<Target>; 3] = [
            || None,
            || Some(client(2)),
            || Some(Target::fixture("/fixture/tty")),
        ];
        for replacement in replacements {
            let mut focus = Focus {
                fixture: Some(|| Some(client(1))),
                ..Focus::default()
            };
            assert!(focus.refresh().await);
            assert_eq!(focus.deadline(), Some(Instant::now() + RECHECK));
            focus.gained();
            assert!(focus.recheck().await);
            focus.fixture = Some(replacement);
            assert!(!focus.recheck().await);
            assert!(!focus.verified());
            assert!(focus.deadline().is_none());
            assert!(!focus.recheck().await);
        }
    }
}
