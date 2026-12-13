//! The question asked before a chat opens when a newer Quip release can be
//! installed. It draws inline in the normal screen, so the chat screen is
//! unchanged and the answer stays in the scrollback. The chat probes the
//! terminal's colors and applies appearance settings only once it starts,
//! so these lines use the palette's fallback ANSI roles. The caller decides
//! what each choice does; this module knows nothing about Cargo.

use crate::{TerminalMode, TuiError, palette::role, terminal::TerminalGuard};
use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures_util::StreamExt;
use ratatui::text::{Line, Span};
use std::time::{Duration, Instant};
use tokio::signal::unix::{SignalKind, signal};

/// What the prompt offers. The caller formats every field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub current: String,
    pub latest: String,
    /// The command **Update now** runs, shown beside it.
    pub command: String,
    pub page: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice {
    UpdateNow,
    NotNow,
    Skip,
    /// Ctrl-C or Ctrl-D: leave Quip without opening the chat.
    Quit,
}

const CHOICES: [Choice; 3] = [Choice::UpdateNow, Choice::NotNow, Choice::Skip];

/// Enter and digits typed this soon after the prompt appears are ignored,
/// so a quick second Enter after `quip` cannot start an update.
const ARMING: Duration = Duration::from_millis(300);

/// The prompt's rows with `selected` (0 to 2) highlighted.
pub fn lines(offer: &Offer, selected: usize) -> Vec<Line<'static>> {
    let accent = role("accent");
    let muted = role("muted");
    let rows = [
        ("Update now", format!("runs {}", offer.command)),
        ("Not now", "ask again next launch".into()),
        (
            "Skip this version",
            "ask again when a newer version is out".into(),
        ),
    ];
    let mut lines = vec![
        Line::raw(""),
        Line::styled(
            format!(
                " Update available: Quip {} -> {}",
                offer.current, offer.latest
            ),
            accent,
        ),
        Line::styled(format!(" Release: {}", offer.page), muted),
        Line::raw(""),
    ];
    for (index, (label, detail)) in rows.into_iter().enumerate() {
        let chosen = index == selected;
        lines.push(Line::from(vec![
            Span::styled(if chosen { "→ " } else { "  " }, accent),
            Span::styled(
                format!("{}. {label:<21}", index + 1),
                if chosen { accent } else { role("text") },
            ),
            Span::styled(detail, muted),
        ]));
    }
    lines.push(Line::raw(""));
    lines.push(Line::styled(
        " ↑↓ navigate · enter select · 1-3 choose · escape not now",
        muted,
    ));
    lines
}

/// Apply one key. `armed` is false for the first 300 ms after the prompt
/// appears, while Enter and digits typed ahead are ignored.
pub fn key(selected: &mut usize, key: KeyEvent, armed: bool) -> Option<Choice> {
    if key.kind == KeyEventKind::Release {
        return None;
    }
    if key.modifiers.contains(KeyModifiers::CONTROL) {
        return matches!(key.code, KeyCode::Char('c' | 'd')).then_some(Choice::Quit);
    }
    if !key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
        return None;
    }
    match key.code {
        KeyCode::Up => *selected = selected.saturating_sub(1),
        KeyCode::Down => *selected = (*selected + 1).min(CHOICES.len() - 1),
        KeyCode::Esc => return Some(Choice::NotNow),
        KeyCode::Enter if armed => return Some(CHOICES[(*selected).min(CHOICES.len() - 1)]),
        KeyCode::Char(digit @ '1'..='3') if armed => {
            return Some(CHOICES[digit as usize - '1' as usize]);
        }
        _ => {}
    }
    None
}

/// Ask, then erase the prompt. **Update now** leaves one line in its place.
pub async fn ask(offer: &Offer) -> Result<Choice, TuiError> {
    let mut selected = 0;
    let (choice, mut terminal) = inline(
        |selected| lines(offer, *selected),
        &mut selected,
        key,
        Choice::Quit,
        Choice::NotNow,
    )
    .await?;
    let (width, height) = size(&terminal)?;
    let summary = match choice {
        Choice::UpdateNow => vec![Line::raw(format!(
            " Updating Quip {} -> {}",
            offer.current, offer.latest
        ))],
        _ => {
            terminal.draw_inline(width, height, Vec::new())?;
            Vec::new()
        }
    };
    terminal.finish(width, height, summary, Vec::new(), Vec::new())?;
    Ok(choice)
}

/// After a failed update that changed nothing: `true` for Enter, which
/// opens the chat, and `false` for Ctrl-C or Ctrl-D.
pub async fn pause() -> Result<bool, TuiError> {
    let (open, mut terminal) = inline(
        |_| {
            vec![Line::styled(
                " Press Enter to open the chat, or Ctrl-C to quit.",
                role("muted"),
            )]
        },
        &mut (),
        |_, key, armed| {
            if key.kind == KeyEventKind::Release {
                return None;
            }
            match key.code {
                KeyCode::Char('c' | 'd') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    Some(false)
                }
                KeyCode::Enter if armed && key.modifiers.is_empty() => Some(true),
                _ => None,
            }
        },
        false,
        false,
    )
    .await?;
    let (width, height) = size(&terminal)?;
    terminal.draw_inline(width, height, Vec::new())?;
    terminal.finish(width, height, Vec::new(), Vec::new(), Vec::new())?;
    Ok(open)
}

/// A terminal that reports no size gets the classic 80 by 24, so the rows
/// are not truncated away.
fn size(terminal: &TerminalGuard) -> Result<(u16, u16), TuiError> {
    let size = terminal.terminal.size()?;
    let or = |value: u16, default| if value == 0 { default } else { value };
    Ok((or(size.width, 80), or(size.height, 24)))
}

/// Draw `render(state)` inline until `on_key` returns a result. A SIGINT
/// gives `interrupted` and closed input gives `closed`.
async fn inline<S, T>(
    render: impl Fn(&S) -> Vec<Line<'static>>,
    state: &mut S,
    mut on_key: impl FnMut(&mut S, KeyEvent, bool) -> Option<T>,
    interrupted: T,
    closed: T,
) -> Result<(T, TerminalGuard), TuiError> {
    let mut terminal = TerminalGuard::enter(TerminalMode::Regular)?;
    // Keys typed before the prompt appeared were meant for something else.
    let _ = rustix::termios::tcflush(std::io::stdin(), rustix::termios::QueueSelector::IFlush);
    let mut interrupts = signal(SignalKind::interrupt())?;
    let mut events = EventStream::new();
    let shown = Instant::now();
    loop {
        let (width, height) = size(&terminal)?;
        terminal.draw_inline(width, height, render(state))?;
        tokio::select! {
            _ = interrupts.recv() => return Ok((interrupted, terminal)),
            event = events.next() => match event {
                Some(Ok(Event::Key(key))) => {
                    if let Some(result) = on_key(state, key, shown.elapsed() >= ARMING) {
                        return Ok((result, terminal));
                    }
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => return Err(error.into()),
                None => return Ok((closed, terminal)),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer() -> Offer {
        Offer {
            current: "1.4.0".into(),
            latest: "1.5.0".into(),
            command: "cargo install --locked quip-cli@1.5.0".into(),
            page: "https://crates.io/crates/quip-cli/1.5.0".into(),
        }
    }

    fn text(lines: &[Line<'_>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn shows_both_versions_and_marks_the_selection() {
        assert_eq!(
            text(&lines(&offer(), 0)),
            [
                "",
                " Update available: Quip 1.4.0 -> 1.5.0",
                " Release: https://crates.io/crates/quip-cli/1.5.0",
                "",
                "→ 1. Update now           runs cargo install --locked quip-cli@1.5.0",
                "  2. Not now              ask again next launch",
                "  3. Skip this version    ask again when a newer version is out",
                "",
                " ↑↓ navigate · enter select · 1-3 choose · escape not now",
            ]
        );
        let skip = text(&lines(&offer(), 2));
        assert!(skip[4].starts_with("  1. Update now"));
        assert!(skip[6].starts_with("→ 3. Skip this version"));
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn keys_move_choose_and_quit() {
        let mut selected = 0;
        assert_eq!(key(&mut selected, press(KeyCode::Up), true), None);
        assert_eq!(selected, 0);
        for _ in 0..4 {
            assert_eq!(key(&mut selected, press(KeyCode::Down), true), None);
        }
        assert_eq!(selected, 2);
        assert_eq!(
            key(&mut selected, press(KeyCode::Enter), true),
            Some(Choice::Skip)
        );
        key(&mut selected, press(KeyCode::Up), true);
        assert_eq!(
            key(&mut selected, press(KeyCode::Enter), true),
            Some(Choice::NotNow)
        );
        for (digit, choice) in [
            ('1', Choice::UpdateNow),
            ('2', Choice::NotNow),
            ('3', Choice::Skip),
        ] {
            assert_eq!(
                key(&mut selected, press(KeyCode::Char(digit)), true),
                Some(choice)
            );
        }
        assert_eq!(key(&mut selected, press(KeyCode::Char('4')), true), None);
        assert_eq!(key(&mut selected, press(KeyCode::Char('y')), true), None);
        assert_eq!(
            key(&mut selected, press(KeyCode::Esc), true),
            Some(Choice::NotNow)
        );
        for letter in ['c', 'd'] {
            let control = KeyEvent::new(KeyCode::Char(letter), KeyModifiers::CONTROL);
            assert_eq!(key(&mut selected, control, false), Some(Choice::Quit));
        }
        let suspend = KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(key(&mut selected, suspend, true), None);
        let alt = KeyEvent::new(KeyCode::Char('1'), KeyModifiers::ALT);
        assert_eq!(key(&mut selected, alt, true), None);
        let mut release = press(KeyCode::Enter);
        release.kind = KeyEventKind::Release;
        assert_eq!(key(&mut selected, release, true), None);
    }

    #[test]
    fn enter_and_digits_wait_until_the_prompt_has_been_seen() {
        let mut selected = 0;
        assert_eq!(key(&mut selected, press(KeyCode::Enter), false), None);
        assert_eq!(key(&mut selected, press(KeyCode::Char('1')), false), None);
        assert_eq!(key(&mut selected, press(KeyCode::Down), false), None);
        assert_eq!(selected, 1);
        assert_eq!(
            key(&mut selected, press(KeyCode::Esc), false),
            Some(Choice::NotNow)
        );
        assert_eq!(
            key(&mut selected, press(KeyCode::Enter), true),
            Some(Choice::NotNow)
        );
    }
}
