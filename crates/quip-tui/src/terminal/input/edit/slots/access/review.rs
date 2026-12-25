//! A local review is outside chat, tool and command input. The terminal
//! owns the visible area and cancels its generation on focus or size loss.

use super::{Approval, CommandId, LiveClaim, Pending, Purpose, Rejected};
use crate::terminal::{foreground::Focus, input::Input};
use std::os::fd::OwnedFd;
use std::sync::Arc;
use tokio_util::sync::DropGuard;

pub(super) use super::View;

pub(crate) struct Review {
    approval: Arc<Approval>,
    ticket: DropGuard,
    challenge: String,
    lines: Vec<String>,
}

pub(crate) struct Consent {
    approval: Arc<Approval>,
    _ticket: DropGuard,
}

pub(super) struct ConfirmedOffer {
    consent: Consent,
    correlation: CommandId,
}

impl ConfirmedOffer {
    pub(super) fn into_parts(self) -> (Consent, CommandId) {
        (self.consent, self.correlation)
    }
}

impl Consent {
    pub(super) fn matches(&self, pending: &Pending) -> bool {
        Arc::ptr_eq(&self.approval, &pending.approval)
    }

    pub(super) async fn confirm_offer(
        self,
        live: impl LiveClaim,
    ) -> Result<ConfirmedOffer, Rejected> {
        if !matches!(self.approval.request.purpose, Purpose::Offer(_)) {
            return Err(Rejected);
        }
        let correlation = self.approval.confirm(live).await?;
        Ok(ConfirmedOffer {
            consent: self,
            correlation,
        })
    }
}

enum Display<'a> {
    Terminal(&'a OwnedFd, &'a mut Focus),
    #[cfg(test)]
    Synthetic(Focus),
}

impl Display<'_> {
    fn focus(&mut self) -> &mut Focus {
        match self {
            Self::Terminal(_, focus) => focus,
            #[cfg(test)]
            Self::Synthetic(focus) => focus,
        }
    }
}

/// The UI owns this guard across select iterations. A dropped read future
/// cannot dismiss the ticket. Dropping the entire view always does.
pub(crate) struct Prompt<'a> {
    input: &'a mut Input,
    display: Display<'a>,
    view: View,
    review: Option<Review>,
    progress: usize,
    accepted: bool,
    pending_press: bool,
}

impl Drop for Prompt<'_> {
    fn drop(&mut self) {
        if !self.accepted {
            self.input.cancel();
        }
    }
}

impl Prompt<'_> {
    pub(crate) fn cancel(&mut self) {
        self.review = None;
        self.input.cancel();
    }

    fn active(&self) -> Result<&Review, Rejected> {
        let review = self.review.as_ref().ok_or(Rejected)?;
        if self.view.changed.is_cancelled() || !review.approval.active() {
            return Err(Rejected);
        }
        if let Display::Terminal(output, focus) = &self.display {
            if !focus.verified() {
                return Err(Rejected);
            }
            self.input
                .display(
                    *output,
                    self.view.width.try_into().map_err(|_| Rejected)?,
                    self.view.height.try_into().map_err(|_| Rejected)?,
                )
                .map_err(|_| Rejected)?;
        }
        Ok(review)
    }

    #[cfg(test)]
    pub(super) fn lose_client(&mut self, idle: bool) {
        let focus = self.display.focus();
        focus.fail_probe();
        if idle {
            focus.request();
        }
    }

    async fn check_focus(&mut self) -> Result<(), Rejected> {
        if !self.display.focus().recheck().await {
            return Err(Rejected);
        }
        self.active().map(|_| ())
    }

    pub(crate) fn drained(&mut self) -> Result<(), Rejected> {
        self.active()?;
        if self.input.idle().map_err(|_| Rejected)? {
            Ok(())
        } else {
            Err(Rejected)
        }
    }

    /// Advancing one plain press can be raced against a harmless tick.
    /// An error consumes the review even if the caller retains this guard.
    pub(crate) async fn advance(&mut self) -> Result<Option<Consent>, Rejected> {
        let result = self.read_one().await;
        if result.is_err() {
            self.cancel();
        }
        result
    }

    async fn read_one(&mut self) -> Result<Option<Consent>, Rejected> {
        let review = self.active()?;
        let approval = Arc::clone(&review.approval);
        let expected = review
            .challenge
            .as_bytes()
            .get(self.progress)
            .copied()
            .unwrap_or(13);
        // A settings or status update can drop this future while a
        // client probe is pending. Keep a consumed press on the guard
        // and require the same validation when the loop resumes.
        while !self.pending_press {
            let deadline = self.display.focus().deadline();
            tokio::select! {
                biased;
                () = approval.interrupted() => return Err(Rejected),
                () = self.view.changed.cancelled() => return Err(Rejected),
                () = async {
                    if let Some(at) = deadline {
                        tokio::time::sleep_until(at).await;
                    } else {
                        std::future::pending().await
                    }
                } => self.check_focus().await?,
                result = self.input.press(expected) => {
                    if !result.map_err(|_| Rejected)? {
                        return Err(Rejected);
                    }
                    self.pending_press = true;
                }
            }
        }
        self.check_focus().await?;
        self.drained()?;
        self.pending_press = false;
        if expected != 13 {
            self.progress += 1;
            return Ok(None);
        }
        if !approval.active() {
            return Err(Rejected);
        }
        let review = self.review.take().ok_or(Rejected)?;
        self.accepted = true;
        Ok(Some(Consent {
            approval: review.approval,
            _ticket: review.ticket,
        }))
    }
}

impl Review {
    pub(crate) fn belongs_to(
        &self,
        root: quip_types::SessionId,
        branch: quip_types::BranchId,
    ) -> bool {
        let request = &self.approval.request;
        request.valid(root)
            && [request.from, request.recipient]
                .into_iter()
                .all(|actor| actor.session != root || actor.branch == branch)
    }

    pub(super) fn new(pending: &Pending, label: &str) -> Self {
        let request = &pending.approval.request;
        let nonce = CommandId::new().to_string();
        let challenge = nonce[nonce.len() - 6..].to_string();
        let repo = &request.repository;
        let offer = matches!(request.purpose, Purpose::Offer(_));
        let (title, disclosure, result) = if offer {
            (
                "Quip | Offer a secret to one agent",
                "No credential will be sent now.",
                "Use at api.github.com requires a second approval.",
            )
        } else {
            (
                "Quip | Approve one use of a secret",
                "api.github.com will receive this credential once.",
                "The chat receives only the run status.",
            )
        };
        let lines = vec![
            title.to_owned(),
            label.to_owned(),
            format!("Secret owner {}", request.from.session),
            format!(
                "{} {}",
                if offer { "Offer to" } else { "Requested by" },
                request.recipient.session
            ),
            "Read the most recent GitHub Actions run".to_owned(),
            format!("Repository {}/{}", repo.owner(), repo.name()),
            disclosure.to_owned(),
            result.to_owned(),
        ];
        Self {
            approval: pending.approval.clone(),
            ticket: pending.dismissed.clone().drop_guard(),
            challenge,
            lines,
        }
    }

    /// The fixed instructions, canonical labels, IDs and slugs are all
    /// printable ASCII. Preserve every character, including long names.
    fn layout(&self, view: &View) -> Result<Vec<String>, Rejected> {
        let columns = view.width.saturating_sub(1);
        if columns < 20 {
            return Err(Rejected);
        }
        let mut rows = Vec::new();
        let left = self.approval.end().saturating_duration_since(super::now());
        let seconds = left.as_secs() + u64::from(left.subsec_nanos() != 0);
        let instructions = [
            format!("Approval expires within {seconds} s."),
            format!("Type {} and Enter to allow. Esc cancels.", self.challenge),
        ];
        for line in self.lines.iter().chain(&instructions) {
            if !line.bytes().all(|b| b.is_ascii_graphic() || b == b' ') {
                return Err(Rejected);
            }
            let mut text = line.as_str();
            while text.len() > columns {
                let end = text[..columns].rfind(' ').map_or(columns, |n| n + 1);
                rows.push(text[..end].to_owned());
                text = &text[end..];
            }
            rows.push(text.to_owned());
        }
        if rows.len() > view.height {
            return Err(Rejected);
        }
        Ok(rows)
    }

    fn begin<'a>(
        self,
        input: &'a mut Input,
        display: Display<'a>,
        view: View,
        draw: impl FnOnce(&[String]) -> Result<(), Rejected>,
    ) -> Result<Prompt<'a>, Rejected> {
        let mut prompt = Prompt {
            input,
            display,
            view,
            review: Some(self),
            progress: 0,
            accepted: false,
            pending_press: false,
        };
        prompt.drained()?;
        let rows = prompt.active()?.layout(&prompt.view)?;
        draw(&rows)?;
        prompt.drained()?;
        Ok(prompt)
    }

    /// The callback must render all rows on this exact terminal and
    /// complete the flush before the first press can be accepted.
    pub(crate) async fn present<'a>(
        self,
        input: &'a mut Input,
        output: &'a OwnedFd,
        focus: &'a mut Focus,
        view: View,
        draw: impl FnOnce(&[String]) -> Result<(), Rejected>,
    ) -> Result<Prompt<'a>, Rejected> {
        if !focus.recheck().await {
            input.cancel();
            return Err(Rejected);
        }
        let mut prompt = self.begin(input, Display::Terminal(output, focus), view, draw)?;
        prompt.check_focus().await?;
        prompt.drained()?;
        Ok(prompt)
    }

    #[cfg(test)]
    pub(super) fn simulated<'a>(
        self,
        input: &'a mut Input,
        view: View,
    ) -> Result<Prompt<'a>, Rejected> {
        self.begin(input, Display::Synthetic(Focus::synthetic()), view, |_| {
            Ok(())
        })
    }

    #[cfg(test)]
    pub(super) async fn confirm(
        self,
        input: &mut Input,
        view: View,
        draw: impl FnOnce(&[String]) -> Result<(), Rejected>,
    ) -> Result<Consent, Rejected> {
        let mut prompt = self.begin(input, Display::Synthetic(Focus::synthetic()), view, draw)?;
        loop {
            if let Some(consent) = prompt.advance().await? {
                return Ok(consent);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn challenge_for_fixture(&self) -> &str {
        &self.challenge
    }
}
