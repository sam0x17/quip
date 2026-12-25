//! Sole terminal reader. Never release a queued suffix to a new input
//! destination or dispatch a shortcut before a protected edit is visible.

use super::{super::display::Feedback, Delivery, Router, Target};
use crate::terminal::{
    input::paste::{CLOSE, OPEN},
    readiness::reader::Reader,
};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyModifiers};
use std::{io, time::Duration};
use tokio::time::{Instant, sleep_until};

mod press;
const ESCAPE_DELAY: Duration = Duration::from_millis(50);
const DISMISS: u8 = 7; // Ctrl+G in raw mode.
const READ_BUDGET: usize = 32;

/// Only the exact bytes for Ctrl+G or a CSI-u Ctrl+G press may dismiss
/// the warning. Keep a static prefix across reads, never discarded text.
struct Dismissal {
    generation: u64,
    matched: &'static [u8],
}

impl Dismissal {
    const KEYS: [&'static [u8]; 3] = [&[DISMISS], b"\x1b[103;5u", b"\x1b[103;5:1u"];

    fn advance(mut self, raw: &[u8]) -> Option<Self> {
        let key = Self::KEYS.into_iter().find(|key| {
            key.strip_prefix(self.matched)
                .is_some_and(|rest| rest.starts_with(raw))
        })?;
        self.matched = &key[..self.matched.len() + raw.len()];
        Some(self)
    }

    fn complete(&self) -> bool {
        Self::KEYS.contains(&self.matched)
    }
}

/// Track framing even across a rejected sequence or a discarded read.
/// Only static prefix lengths survive. A nested paste must close fully
/// before a fresh dismissal key can be accepted.
#[derive(Default)]
struct Frames {
    depth: usize,
    matched: &'static [u8],
    expired_escape: bool,
    focus: Option<Event>,
}

impl Frames {
    /// Stop at a focus report so that even a whole-read rejection cannot
    /// discard it or expose the following bytes to the wrong view.
    fn observe(&mut self, bytes: &[u8]) -> usize {
        self.expired_escape = false;
        for (offset, &b) in bytes.iter().enumerate() {
            if self.matched.is_empty() && b != OPEN[0] {
                continue;
            }
            if self.depth == 0 && self.matched == b"\x1b[" && matches!(b, b'I' | b'O') {
                self.focus = Some(if b == b'I' {
                    Event::FocusGained
                } else {
                    Event::FocusLost
                });
                self.matched = &[];
                return offset + 1;
            }
            let index = self.matched.len();
            let Some(marker) = [OPEN, CLOSE]
                .into_iter()
                .find(|m| m.starts_with(self.matched) && m.get(index) == Some(&b))
            else {
                self.matched = if b == OPEN[0] { &OPEN[..1] } else { &[] };
                continue;
            };
            if index + 1 == marker.len() {
                if marker == OPEN {
                    self.depth = self.depth.saturating_add(1);
                } else if self.depth != usize::MAX {
                    self.depth = self.depth.saturating_sub(1);
                }
                self.matched = &[];
            } else {
                self.matched = &marker[..index + 1];
            }
        }
        bytes.len()
    }
}

pub(in crate::terminal::input::edit) struct Owner {
    reader: Reader,
    router: Router,
    frames: Frames,
    // Unconsumed bytes already observed through the next focus report
    // or the end of the read. Reader never appends to such a read.
    observed: usize,
    unfocused: bool,
    destination: Option<(u64, bool)>,
    escape: Option<Instant>,
    dismissal: Option<Dismissal>,
    press: press::Press,
    focus_after_review: Option<Event>,
}

impl Owner {
    pub(in crate::terminal::input::edit) fn new(reader: Reader) -> Self {
        Self {
            reader,
            router: Router::new(),
            frames: Frames::default(),
            observed: 0,
            unfocused: false,
            destination: None,
            escape: None,
            dismissal: None,
            press: press::Press::default(),
            focus_after_review: None,
        }
    }

    pub(in crate::terminal::input::edit) fn feedback(&self) -> Option<Feedback> {
        if self.router.blocked {
            return Some(Feedback::Blocked);
        }
        self.router.active.as_ref()?.entry.feedback()
    }

    /// Cancel the edit without surrendering any buffered input. The
    /// discard view stays active until a fresh dismissal after draining.
    pub(in crate::terminal::input::edit) fn cancel(&mut self) {
        self.press = press::Press::default();
        self.router.cancel();
        self.escape = None;
        self.dismissal = None;
    }

    pub(in crate::terminal::input::edit) fn invalidate(&mut self) {
        self.cancel();
        self.reader.invalidate();
        self.observed = 0;
        self.destination = None;
    }

    pub(in crate::terminal::input::edit) fn ready(&mut self) -> io::Result<bool> {
        self.reader.fill().inspect_err(|_| self.invalidate())
    }

    /// The main select loop can wait without borrowing the live editor.
    /// A lost race keeps the bytes and original Escape deadline here.
    pub(in crate::terminal::input::edit) async fn wait(&mut self) -> io::Result<()> {
        if self.focus_after_review.is_some() {
            return Ok(());
        }
        if let Some(deadline) = self.escape {
            tokio::select! {
                biased;
                result = self.reader.bytes() => result.map(|_| ()),
                () = sleep_until(deadline) => Ok(()),
            }
        } else {
            self.reader.bytes().await.map(|_| ())
        }
    }

    pub(in crate::terminal::input::edit) fn display_size(
        &self,
        output: &impl std::os::fd::AsFd,
    ) -> io::Result<Option<(u16, u16)>> {
        self.reader.display_size(output)
    }

    pub(in crate::terminal::input::edit) fn display(
        &self,
        output: &impl std::os::fd::AsFd,
        width: u16,
        height: u16,
    ) -> io::Result<()> {
        self.reader.verify_display(output, width, height)
    }

    /// Require an idle, drained source on both sides of a trusted draw.
    /// Even a delayed Escape marker prevents transferring the keyboard.
    pub(in crate::terminal::input::edit) fn idle(&mut self) -> io::Result<bool> {
        Ok(self.router.pending.0.is_empty() && self.can_decline()?)
    }

    // Declining leaves the current editor in place, including the
    // ordinary letters that might grow into a secret marker later.
    pub(in crate::terminal::input::edit) fn can_decline(&mut self) -> io::Result<bool> {
        Ok(!self.router.busy()
            && !self.router.awaiting_redraw
            && self.observed == 0
            && self.frames.depth == 0
            && self.frames.matched.is_empty()
            && self.escape.is_none()
            && self.focus_after_review.is_none()
            && !self.unfocused
            && !self.ready()?)
    }

    /// An ignored key release can be the last thing holding a draw
    /// barrier. A Pending read after that release still needs a frame.
    pub(in crate::terminal::input::edit) fn needs_redraw(&self) -> bool {
        self.router.awaiting_redraw && !self.router.blocked && !self.router.decoder.pending()
    }

    pub(in crate::terminal::input::edit) fn discard_drained(&mut self) -> io::Result<bool> {
        Ok(self.router.blocked
            && !self.unfocused
            && self.router.active.is_none()
            && self.frames.depth == 0
            && (self.frames.matched.is_empty() || self.frames.expired_escape)
            && !self.ready()?)
    }

    /// Cancelling a partial Escape wipes the decoder and its normal
    /// deadline. Let the discard view accept a fresh dismissal after
    /// a quiet Escape, still tracking the prefix for a delayed paste.
    pub(in crate::terminal::input::edit) async fn wait_discard(&mut self) -> io::Result<bool> {
        if self.frames.depth == 0 && self.frames.matched == [OPEN[0]] && !self.frames.expired_escape
        {
            tokio::select! {
                biased;
                result = self.reader.bytes() => result.map(|_| true),
                () = tokio::time::sleep(ESCAPE_DELAY) => {
                    self.frames.expired_escape = true;
                    Ok(false)
                }
            }
        } else {
            self.wait().await.map(|()| true)
        }
    }

    /// A select branch may drop this wait. All framing and partial key
    /// state survive on the reader. Consume a prefix only once, including
    /// on rejection so the discard view can drain the rest of a paste.
    pub(in crate::terminal::input::edit) async fn press(
        &mut self,
        expected: u8,
    ) -> io::Result<bool> {
        Ok(self.choice(expected, false).await? == Some(true))
    }

    // A declined ask needs a positive, unmodified press too. The caller
    // pins the entire choice while the foreground is being rechecked.
    pub(in crate::terminal::input::edit) async fn choice(
        &mut self,
        expected: u8,
        allow_decline: bool,
    ) -> io::Result<Option<bool>> {
        let mut decline = allow_decline.then(press::Press::default);
        loop {
            let bytes = if let Some(deadline) = self.escape {
                tokio::select! {
                    biased;
                    read = self.reader.bytes() => read?,
                    () = sleep_until(deadline) => {
                        self.frames.expired_escape = true;
                        return Ok(None);
                    }
                }
            } else {
                self.reader.bytes().await?
            };
            let used = self.frames.observe(bytes);
            self.escape = (self.frames.matched == [OPEN[0]]).then(|| Instant::now() + ESCAPE_DELAY);
            let result = self.press.take(expected, &bytes[..used]);
            let other = decline
                .as_mut()
                .map_or(Err(()), |key| key.take(b'd', &bytes[..used]));
            self.reader.consume(used)?;
            if let Some(focus) = self.frames.focus.take() {
                self.unfocused = matches!(focus, Event::FocusLost);
                self.focus_after_review = Some(focus);
                return Ok(None);
            }
            let accepted = match (result, other) {
                (Ok(true), Err(_)) => true,
                (Err(_), Ok(true)) => false,
                (Ok(false), _) | (_, Ok(false)) => continue,
                _ => return Ok(None),
            };
            self.press = press::Press::default();
            return Ok(self.idle()?.then_some(accepted));
        }
    }

    pub(in crate::terminal::input::edit) fn begin_answer(
        &mut self,
        target: Target<'_>,
    ) -> Result<(), super::Rejected> {
        if !target.available
            || !target.editor.is_empty()
            || self.destination != Some((target.generation, true))
            || !self.idle().unwrap_or(false)
        {
            return Err(super::Rejected);
        }
        // Enter the same private field as /secret, before reading even
        // one character. No unclassified input goes to the draft.
        self.router.start(target).insertion.feed("/secret ")
    }

    /// Also guard reads fetched by a display check, incomplete scalars
    /// and key sequences which have not yet reached the edit parser.
    pub(in crate::terminal::input::edit) fn bind(
        &mut self,
        target: Target<'_>,
    ) -> io::Result<bool> {
        let new = (target.generation, target.available);
        let old = self.destination.replace(new);
        if old.is_some_and(|prior| prior != new) {
            self.dismissal = None;
            if !self.router.blocked && (!self.router.can_retarget() || self.reader.fill()?) {
                self.cancel();
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// A redraw is insufficient if input is still buffered or immediately
    /// readable. The discard prompt belongs only to this generation.
    pub(in crate::terminal::input::edit) fn displayed(
        &mut self,
        target: Target<'_>,
    ) -> io::Result<()> {
        if !self.bind(target).inspect_err(|_| self.invalidate())? {
            return Ok(());
        }
        let waiting = self.ready()?;
        if !self.router.blocked
            || self.unfocused
            || self.router.active.is_some()
            || !target.editor.is_empty()
            || self.frames.depth != 0
        {
            self.dismissal = None;
        } else if !waiting && (self.frames.matched.is_empty() || self.frames.expired_escape) {
            // An unrelated redraw must preserve a split key already
            // started on this same, visible discard view.
            self.dismissal.get_or_insert(Dismissal {
                generation: target.generation,
                matched: &[],
            });
        }
        if !waiting && self.frames.depth == 0 {
            self.router.redrawn_and_drained();
        }
        Ok(())
    }

    /// All state changes after a read happen without yielding. Cancelling
    /// this future while waiting leaves partial sequences and deadlines
    /// owned by this terminal.
    pub(in crate::terminal::input::edit) async fn next(
        &mut self,
        target: Target<'_>,
    ) -> io::Result<Delivery> {
        let result = self.receive(target).await;
        if result.is_err() {
            self.invalidate();
        }
        result
    }

    async fn receive(&mut self, target: Target<'_>) -> io::Result<Delivery> {
        if let Some(focus) = self.focus_after_review.take() {
            return Ok(Delivery::Event(focus));
        }
        if !self.bind(target)? {
            return Ok(Delivery::Blocked);
        }
        // A public paste ending in a partial command raises the barrier
        // for later input. The paste itself still belongs to the focused
        // field, which can be a modal with its own paste handler.
        let guarded = self.router.awaiting_redraw;
        let mut remaining = READ_BUDGET;
        loop {
            // Ignored releases and full paste chunks can keep bytes()
            // ready indefinitely. Yield only between committed reads.
            if remaining == 0 {
                tokio::task::yield_now().await;
                remaining = READ_BUDGET;
            }
            remaining -= 1;
            let raw = if let Some(deadline) = self.escape {
                tokio::select! {
                    biased;
                    read = self.reader.bytes() => read?,
                    () = sleep_until(deadline) => {
                        self.escape = None;
                        if let Some(event) = self.router.expire_escape(target) {
                            // Esc may itself cancel a protected field. Allow
                            // a fresh dismissal after the warning is shown,
                            // while still tracking any delayed paste opener.
                            self.frames.expired_escape = self.frames.matched == [OPEN[0]];
                            return Ok(self.guard(event, guarded));
                        }
                        continue;
                    }
                }
            } else {
                self.reader.bytes().await?
            };
            let dismiss = self
                .dismissal
                .take()
                .filter(|key| {
                    key.generation == target.generation
                        && self.router.blocked
                        && !self.unfocused
                        && self.router.active.is_none()
                        && target.editor.is_empty()
                        && self.frames.depth == 0
                })
                .and_then(|key| key.advance(raw));
            if self.observed == 0 {
                self.observed = self.frames.observe(raw);
            }
            let (n, mut event) = self.router.take(target, &mut raw[..self.observed]);
            self.reader.consume(n)?;
            self.observed -= n;
            if self.observed == 0
                && let Some(focus) = self.frames.focus.take()
                && self.router.blocked
            {
                event = Some(Delivery::Event(focus));
            }
            if let Some(key) = dismiss {
                if !key.complete() {
                    self.dismissal = Some(key);
                    continue;
                }
                if !self.reader.fill()? && self.frames.depth == 0 && self.frames.matched.is_empty()
                {
                    self.router = Router::new();
                    self.frames = Frames::default();
                    return Ok(Delivery::Redraw);
                }
            }
            self.escape = self
                .router
                .decoder
                .escape_pending()
                .then(|| Instant::now() + ESCAPE_DELAY);
            if let Some(event) = event {
                return Ok(self.guard(event, guarded));
            }
        }
    }

    fn guard(&mut self, delivery: Delivery, guarded: bool) -> Delivery {
        if let Delivery::Event(focus @ (Event::FocusLost | Event::FocusGained)) = &delivery {
            self.unfocused = matches!(focus, Event::FocusLost);
            self.dismissal = None;
            return delivery;
        }
        if !guarded {
            return delivery;
        }
        // Only insert plain typeahead at the same target until redraw.
        // Never remap it to an action.
        match delivery {
            Delivery::Event(Event::Key(KeyEvent {
                code: KeyCode::Char(c),
                modifiers,
                ..
            })) if !c.is_control() && (modifiers - KeyModifiers::SHIFT).is_empty() => {
                Delivery::Insert(c.to_string())
            }
            Delivery::Event(Event::Paste(text)) => Delivery::Insert(text),
            Delivery::Event(_) => self.router.cancel(),
            other => other,
        }
    }
}

#[cfg(test)]
mod tests;
