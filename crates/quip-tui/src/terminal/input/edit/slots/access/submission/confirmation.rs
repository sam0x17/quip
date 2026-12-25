//! One painted decision for one turn. Only acknowledged IDs from this
//! attachment or live atoms from this reader may appear in the offer.
use super::super::{REVIEW_TIME, View};
use super::{Editor, Field, NativeBatch, Reference, Rejected, Submission, Window, now};
use crate::terminal::{
    foreground::{Focus, Native},
    input::{Candidate, Input},
};
use std::{os::fd::OwnedFd, time::Instant};
use tokio_util::sync::CancellationToken;

enum Output<'a> {
    Terminal(&'a OwnedFd),
    #[cfg(test)]
    Fixture,
}

pub(in super::super) struct Screen<'a> {
    input: &'a mut Input,
    focus: &'a mut Focus,
    output: Output<'a>,
    view: View,
}

impl<'a> Screen<'a> {
    pub(in super::super) fn new(
        input: &'a mut Input,
        focus: &'a mut Focus,
        output: &'a OwnedFd,
        view: View,
    ) -> Self {
        Self {
            input,
            focus,
            output: Output::Terminal(output),
            view,
        }
    }

    #[cfg(test)]
    pub(in super::super) fn fixture(
        input: &'a mut Input,
        focus: &'a mut Focus,
        view: View,
    ) -> Self {
        Self {
            input,
            focus,
            output: Output::Fixture,
            view,
        }
    }

    pub(in super::super) fn origin(&self) -> std::sync::Weak<()> {
        self.input.origin()
    }

    fn check(&self) -> Result<(), Rejected> {
        if self.view.changed.is_cancelled() || !self.focus.verified() {
            return Err(Rejected);
        }
        match self.output {
            Output::Terminal(output) => self
                .input
                .display(
                    output,
                    self.view.width.try_into().map_err(|_| Rejected)?,
                    self.view.height.try_into().map_err(|_| Rejected)?,
                )
                .map_err(|_| Rejected),
            #[cfg(test)]
            Output::Fixture => Ok(()),
        }
    }

    pub(in super::super) fn native<'b>(
        &'b mut self,
        owner: &'b CancellationToken,
    ) -> Result<Native<'b>, Rejected> {
        self.check()?;
        Native::new(self.focus, self.input, owner)
    }
}

struct Snapshot {
    editor: u64,
    revision: u64,
    cursor: usize,
    text: String,
    choices: Vec<Candidate>,
}

impl Snapshot {
    fn matches(&self, input: &Input, field: &Field, editor: &Editor) -> bool {
        input.displayed_field(field, editor)
            && self.editor == editor.identity()
            && self.revision == editor.revision
            && self.cursor == editor.cursor()
            && self.text == editor.text()
            && editor.selection().is_none()
            && editor.queued.is_none()
            && field.live() != self.choices.is_empty()
            && field.choices(editor) == self.choices
    }

    fn rows(
        &self,
        batch: &NativeBatch,
        previous: Option<&[Reference]>,
        expires: Instant,
        view: &View,
    ) -> Result<Vec<String>, Rejected> {
        // A receipt with no typed IDs can still have created secrets.
        // Never turn a copied label alone into a first-turn offer.
        let retained = previous.unwrap_or_default();
        if !batch.entries.is_empty()
            || batch.request(self.text.clone()).is_none()
            || (self.choices.is_empty() && previous.is_none() && self.text.contains("{{SECRET_ID="))
            || self.choices.iter().any(|c| {
                self.text.matches(c.label()).count() != 1
                    || retained.iter().any(|r| r.label() == c.label())
            })
        {
            return Err(Rejected);
        }
        let mut rows = vec![
            "Allow command access for this turn?".to_owned(),
            format!("Chat {}", batch.root),
            format!("Branch {}", batch.branch),
            format!("Revision {}", batch.revision),
            "Arbitrary commands can receive secrets on standard input.".to_owned(),
            "Programs may save them, send them elsewhere or change external systems.".to_owned(),
            "This includes any values still available on this connection.".to_owned(),
        ];
        if self.choices.is_empty() && retained.is_empty() {
            rows.push("Commands can create and use new secrets during this turn.".to_owned());
        }
        if !retained.is_empty() {
            rows.push("Previously submitted IDs".to_owned());
            rows.extend(retained.iter().map(|r| r.label().to_owned()));
        }
        if !self.choices.is_empty() {
            rows.push("New IDs".to_owned());
            rows.extend(self.choices.iter().map(|c| c.label().to_owned()));
        }
        let left = expires.saturating_duration_since(now());
        rows.push(format!(
            "Offer expires within {} s.",
            left.as_secs() + u64::from(left.subsec_nanos() != 0)
        ));
        rows.push("Press a to allow this turn. Esc cancels.".to_owned());
        // Require every row, including all ID characters and the warning.
        if left.is_zero()
            || rows.len() > view.height
            || rows.iter().any(|s| {
                s.len() >= view.width || !s.bytes().all(|b| b == b' ' || b.is_ascii_graphic())
            })
        {
            return Err(Rejected);
        }
        Ok(rows)
    }
}

pub(in super::super) struct Confirmation<'a> {
    guard: PromptGuard<'a>,
    batch: NativeBatch,
    field: Field,
    shown: Snapshot,
    window: Window,
}

pub(in super::super) struct PromptGuard<'a> {
    screen: Screen<'a>,
    owner: CancellationToken,
    accepted: bool,
}

impl Drop for PromptGuard<'_> {
    fn drop(&mut self) {
        if !self.accepted {
            self.screen.focus.lost();
            self.screen.input.cancel();
        }
    }
}

impl PromptGuard<'_> {
    pub(in super::super) fn current(&self) -> Result<(), Rejected> {
        if self.owner.is_cancelled() {
            return Err(Rejected);
        }
        self.screen.check()
    }

    pub(in super::super) fn native(&mut self) -> Result<Native<'_>, Rejected> {
        self.screen.native(&self.owner)
    }

    async fn drained(&mut self) -> Result<(), Rejected> {
        self.native()?.run(std::future::ready(())).await?;
        self.current()
    }

    async fn press(&mut self, window: &Window) -> Result<(), Rejected> {
        loop {
            self.current()?;
            if !window.active() {
                return Err(Rejected);
            }
            let end = tokio::time::Instant::from_std(window.expires);
            let next = self.screen.focus.deadline().map_or(end, |at| at.min(end));
            tokio::select! {
                biased;
                () = self.owner.cancelled() => return Err(Rejected),
                () = window.changed.cancelled() => return Err(Rejected),
                () = tokio::time::sleep_until(next) => {
                    if !window.active() || !self.screen.focus.recheck().await {
                        return Err(Rejected);
                    }
                }
                pressed = self.screen.input.press(b'a') => {
                    if !pressed.map_err(|_| Rejected)? {
                        return Err(Rejected);
                    }
                    return self.drained().await;
                }
            }
        }
    }
}

impl<'a> Confirmation<'a> {
    /// The caller must paint and flush all rows on the checked screen.
    /// The changed token retires the offer on a resize or destination loss.
    pub(in super::super) async fn present(
        screen: Screen<'a>,
        owner: &CancellationToken,
        batch: NativeBatch,
        previous: Option<&[Reference]>,
        field: Field,
        editor: &Editor,
        draw: impl FnOnce(&[String]) -> Result<(), Rejected>,
    ) -> Result<Self, Rejected> {
        let mut guard = PromptGuard {
            screen,
            owner: owner.clone(),
            accepted: false,
        };
        let limit = now() + REVIEW_TIME;
        let window = Window {
            expires: field.next_expiry().map_or(limit, |end| end.min(limit)),
            changed: guard.screen.view.changed.clone(),
        };
        let shown = Snapshot {
            editor: editor.identity(),
            revision: editor.revision,
            cursor: editor.cursor(),
            text: editor.text().to_owned(),
            choices: field.choices(editor),
        };
        if !shown.matches(guard.screen.input, &field, editor) {
            return Err(Rejected);
        }
        guard.drained().await?;
        let rows = shown.rows(&batch, previous, window.expires, &guard.screen.view)?;
        draw(&rows)?;
        guard.drained().await?;
        if !window.active() || !shown.matches(guard.screen.input, &field, editor) {
            return Err(Rejected);
        }
        Ok(Self {
            guard,
            batch,
            field,
            shown,
            window,
        })
    }

    pub(in super::super) async fn confirm(
        mut self,
        editor: &Editor,
    ) -> Result<(PromptGuard<'a>, Submission), Rejected> {
        if !self
            .shown
            .matches(self.guard.screen.input, &self.field, editor)
        {
            return Err(Rejected);
        }
        self.guard.press(&self.window).await?;
        if !self.window.active()
            || !self
                .shown
                .matches(self.guard.screen.input, &self.field, editor)
        {
            return Err(Rejected);
        }
        let turn = if self.shown.choices.is_empty() {
            Submission::without_bodies(self.batch, self.shown.text, self.window)?
        } else {
            Submission::from_draft(self.batch, self.field, editor, self.window)?
        };
        self.guard.accepted = true;
        Ok((self.guard, turn))
    }
}

#[cfg(test)]
mod tests;

mod ask;
