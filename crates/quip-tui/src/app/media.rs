//! Only a fresh mailbox offer can open this prompt. A model, a saved turn
//! or a pasted answer cannot select Yes.
use super::{App, dialog};
use crate::{
    keymap::Action::*,
    network::Action,
    palette::role,
    transcript::{safe_text, text_rows},
};
use crossterm::event::{KeyEvent, KeyEventKind, MouseButton, MouseEvent, MouseEventKind};
use quip_types::{CommandId, MediaProgress, MediaReview, SessionId, models::human_bytes};
use ratatui::text::{Line, Span};
use tokio::sync::mpsc;

#[derive(Default)]
pub(super) struct Panel {
    current: Option<(SessionId, MediaReview)>,
    sent: Option<CommandId>,
    yes: bool,
    // The selection that was actually displayed, and its row on screen.
    drawn: Option<(bool, u16)>,
}

impl Panel {
    pub(super) fn open(&self) -> bool {
        self.current.is_some()
    }

    pub(super) fn disarm(&mut self) {
        self.yes = false;
        self.drawn = None;
    }

    pub(super) fn refresh(&mut self, review: Option<MediaReview>) {
        if self.current.map(|(_, r)| r) != review {
            self.current = None;
            self.disarm();
        }
    }
}

impl App {
    pub(super) fn media_panel(&mut self, width: u16, height: u16) -> Option<Vec<Line<'static>>> {
        let session = self.session.as_ref()?;
        let review = self.mailbox.as_ref()?.media_review?;
        if self.media.sent == Some(review.id) || session.parent_id.is_some() || self.switching {
            return None;
        }
        if self.media.current != Some((session.id, review)) {
            if !self.can_open_delayed_dialog() || self.terminal_unfocused || self.restoring_inputs {
                return None;
            }
            self.media.current = Some((session.id, review));
            self.media.yes = false;
            self.focus = None;
            self.agent_panel.focus = None;
        }
        let rule = || Line::styled("─".repeat(width.into()), role("border"));
        let mut rows = vec![rule(), Line::styled("Local media setup", role("accent"))];
        rows.extend(text_rows(review.kind.question(), width, role("text")));
        rows.push(rule());
        let first = rows.len();
        for (yes, label) in [(false, "No"), (true, "Yes, install")] {
            rows.push(if self.media.yes == yes {
                Line::styled(format!("→ {label}"), role("accent"))
            } else {
                Line::raw(format!("  {label}"))
            });
        }
        let hint = dialog::compact_selector_hint(&self.keymap, "", "choose");
        rows.extend(text_rows(&hint, width, role("muted")));
        rows.push(rule());
        let available = height.saturating_sub(u16::from(!self.fullscreen));
        if width < 20 || rows.len() > usize::from(available) {
            self.media.drawn = None;
            self.media.yes = false;
            return Some(text_rows(
                "Enlarge the terminal to review media setup or cancel.",
                width,
                role("accent"),
            ));
        }
        self.media.drawn = Some((self.media.yes, available - rows.len() as u16 + first as u16));
        Some(rows)
    }

    pub(super) fn media_mouse(&mut self, mouse: MouseEvent) -> bool {
        if self.fullscreen
            && !self.terminal_unfocused
            && matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
            && let Some((_, row)) = self.media.drawn
            && (row..=row + 1).contains(&mouse.row)
            && mouse.column < 14
        {
            self.media.yes = mouse.row != row;
            self.media.drawn = None;
            return true;
        }
        false
    }

    pub(super) fn media_key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) -> bool {
        let Some((session_id, review)) = self.media.current else {
            return false;
        };
        if self.switching
            || self.terminal_unfocused
            || key.kind != KeyEventKind::Press
            || self.session.as_ref().is_none_or(|s| s.id != session_id)
            || self.mailbox.as_ref().and_then(|m| m.media_review) != Some(review)
        {
            return true;
        }
        let allow = if [TuiSelectCancel, AppClear, AppInterrupt]
            .into_iter()
            .any(|a| self.keymap.matches(a, &key))
        {
            false
        } else if let Some((drawn, _)) = self.media.drawn {
            if self.keymap.matches(TuiSelectUp, &key) || self.keymap.matches(TuiSelectDown, &key) {
                self.media.yes = !self.media.yes;
                self.media.drawn = None;
                return true;
            }
            if !self.keymap.matches(TuiSelectConfirm, &key) || drawn != self.media.yes {
                return true;
            }
            drawn
        } else {
            return true;
        };
        if self.send(
            actions,
            Action::DecideMedia {
                session_id,
                review,
                allow,
            },
        ) {
            self.media = Panel {
                sent: Some(review.id),
                ..Panel::default()
            };
        }
        true
    }
}

pub(super) fn progress(status: &MediaProgress, width: u16) -> Vec<Line<'static>> {
    let mut rows = text_rows(&safe_text(&status.stage), width, role("accent"));
    if let Some(total) = status.total.filter(|&t| t > 0 && width >= 5) {
        let done = status.downloaded.min(total);
        let ratio = |n: u64| (u128::from(done) * u128::from(n) / u128::from(total)) as usize;
        let mut label = format!(
            " {}% · {} / {}",
            ratio(100),
            human_bytes(done),
            human_bytes(total)
        );
        if label.len() + 6 > usize::from(width) {
            label = format!(" {}%", ratio(100))
        }
        let cells = usize::from(width).saturating_sub(label.len()).min(40);
        let filled = ratio(cells as u64);
        rows.push(Line::from(vec![
            Span::styled("█".repeat(filled), role("accent")),
            Span::styled("░".repeat(cells - filled), role("dim")),
            Span::styled(label, role("muted")),
        ]));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{
        Update,
        tests::{fullscreen_chat, key, redraw, screen},
    };
    use crossterm::event::{Event, KeyCode, KeyModifiers};
    use quip_types::{MailboxSummary, MediaKind};

    fn offer(app: &mut App, kind: MediaKind) -> MediaReview {
        let review = MediaReview {
            id: CommandId::new(),
            kind,
        };
        app.update(Update::MailboxSummary {
            session_id: app.session.as_ref().unwrap().id,
            summary: Some(Box::new(MailboxSummary {
                media_review: Some(review),
                ..Default::default()
            })),
        });
        review
    }

    #[test]
    fn only_a_visible_yes_accepts_the_current_offer() {
        let (mut app, mut terminal) = fullscreen_chat(0, 80, 24);
        let (tx, mut rx) = mpsc::channel(4);
        let press = |app: &mut App, code| {
            assert!(!app.key(key(code, KeyModifiers::NONE), &tx));
        };
        let image = offer(&mut app, MediaKind::Image);
        redraw(&mut app, &mut terminal);
        let text = screen(&terminal).join("\n");
        assert!(
            text.contains("Z-Image-Turbo") && text.contains("→ No"),
            "{text}"
        );
        app.event(Event::Paste("yes\n".into()), &tx);
        press(&mut app, KeyCode::Enter);
        assert!(
            matches!(rx.try_recv(),Ok(Action::DecideMedia{review,allow:false,..}) if review == image)
        );
        let music = offer(&mut app, MediaKind::Music);
        redraw(&mut app, &mut terminal);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        assert!(rx.try_recv().is_err());
        redraw(&mut app, &mut terminal);
        assert!(screen(&terminal).join("\n").contains("→ Yes, install"));
        press(&mut app, KeyCode::Enter);
        assert!(
            matches!(rx.try_recv(),Ok(Action::DecideMedia{review,allow:true,..}) if review == music)
        );
        redraw(&mut app, &mut terminal);
        assert!(!app.media.open());
    }

    #[test]
    fn resize_focus_loss_and_replacement_disarm_media_confirmation() {
        let (mut app, mut terminal) = fullscreen_chat(0, 80, 24);
        let (tx, mut rx) = mpsc::channel(4);
        offer(&mut app, MediaKind::Image);
        for event in [Some(Event::Resize(79, 24)), Some(Event::FocusLost), None] {
            redraw(&mut app, &mut terminal);
            app.key(key(KeyCode::Down, KeyModifiers::NONE), &tx);
            redraw(&mut app, &mut terminal);
            assert!(screen(&terminal).join("\n").contains("→ Yes, install"));
            if let Some(event) = event {
                app.event(event, &tx);
                app.event(Event::FocusGained, &tx);
            } else {
                offer(&mut app, MediaKind::Music);
            }
            app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
            assert!(rx.try_recv().is_err());
            redraw(&mut app, &mut terminal);
            assert!(screen(&terminal).join("\n").contains("→ No"));
        }
    }

    #[test]
    fn current_chat_shows_and_clears_the_download_bar() {
        let (mut app, mut terminal) = fullscreen_chat(0, 80, 24);
        let session_id = app.session.as_ref().unwrap().id;
        let stage = "Downloading ACE Music weights";
        let p = MediaProgress {
            kind: MediaKind::Music,
            stage: stage.into(),
            downloaded: 6_500_000_000,
            total: Some(13_000_000_000),
        };
        for visible in [true, false] {
            app.update(Update::MailboxSummary {
                session_id,
                summary: Some(Box::new(MailboxSummary {
                    media_progress: visible.then_some(p.clone()),
                    ..Default::default()
                })),
            });
            redraw(&mut app, &mut terminal);
            let text = screen(&terminal).join("\n");
            for fragment in [stage, "█░", "50% · 6.5 GB / 13.0 GB"] {
                assert_eq!(text.contains(fragment), visible, "{text}");
            }
        }
    }

    #[test]
    fn progress_shows_only_measured_percentages() {
        let mut p = MediaProgress {
            kind: MediaKind::Music,
            stage: "Preparing".into(),
            downloaded: 100,
            total: None,
        };
        assert_eq!(progress(&p, 80).len(), 1);
        p.total = Some(200);
        for width in [20, 80, 120] {
            let rows = progress(&p, width);
            assert!(rows[1].width() <= width.into());
            assert!(rows[1].to_string().contains("50%"));
        }
    }
}
