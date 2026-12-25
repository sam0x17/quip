//! Project the active entry into a fixed-size status line. No value,
//! length or cursor position is available to the renderer.

use super::{Entry, Indicator};
use crate::terminal::input::Syntax;
use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Feedback {
    Capturing(Syntax),
    Paste,
    Blocked,
}

impl Syntax {
    const MASK: &str = "******";

    fn delimiters(self) -> (&'static str, &'static str) {
        match self {
            Self::Command => ("/secret ", ""),
            Self::Inline => ("secret`", "`"),
            Self::Fence => ("secret```", "```"),
        }
    }

    pub(crate) fn masked(self) -> String {
        let (open, close) = self.delimiters();
        format!("{open}{}{close}", Self::MASK)
    }
}

impl Entry {
    pub(super) fn feedback(&self) -> Option<Feedback> {
        // A paste suspends editing but keeps any open field visible. Never
        // inspect the incoming bytes to decide which cue to show.
        match self.insertion.indicator() {
            Indicator::Rejected => Some(Feedback::Blocked),
            Indicator::Ordinary => self.paste.as_ref().map(|_| Feedback::Paste),
            Indicator::Secret => self
                .insertion
                .capture
                .as_ref()
                .map(|capture| Feedback::Capturing(capture.syntax)),
        }
    }
}

impl Feedback {
    pub(crate) fn blocked(self) -> bool {
        matches!(self, Self::Blocked)
    }

    pub(crate) fn border(self) -> Style {
        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
    }

    pub(crate) fn line(self, width: usize) -> Line<'static> {
        let (cue, detail) = match self {
            Self::Capturing(kind) => ("Secret", Some(kind)),
            // Until the frame closes even an ordinary paste could contain
            // a literal. Show the pending check without guessing its syntax.
            Self::Paste => {
                let cue = [
                    "Secret check  ******  Reading paste",
                    "Secret check  ******",
                    "Secret  ******",
                    "Secret check",
                ]
                .into_iter()
                .find(|cue| cue.len() <= width)
                .unwrap_or("Secret");
                (cue, None)
            }
            Self::Blocked => ("Secret input discarded", None),
        };
        let style = self.border();
        // All labels and delimiters are ASCII. Keep the cue in monochrome.
        let mut line = Line::from(Span::styled(&cue[..cue.len().min(width)], style));
        if let Some(kind) = detail {
            let (open, close) = kind.delimiters();
            let mask = Syntax::MASK;
            if line.width() + 2 + open.len() + mask.len() + close.len() <= width {
                line.push_span("  ");
                line.push_span(Span::styled(open, style));
                line.push_span(Span::styled(
                    mask,
                    Style::default().add_modifier(Modifier::BOLD),
                ));
                if !close.is_empty() {
                    line.push_span(Span::styled(close, style));
                }
            } else if line.width() + 2 + mask.len() <= width {
                line.push_span("  ");
                line.push_span(Span::styled(mask, style));
            }
        }
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unclassified_paste_keeps_a_red_cue_and_a_fixed_mask() {
        for width in 0..=80 {
            let line = Feedback::Paste.line(width);
            assert!(line.width() <= width);
            assert!(
                line.spans
                    .iter()
                    .all(|span| span.style.fg == Some(Color::Red)
                        && span.style.add_modifier.contains(Modifier::BOLD))
            );
            let text = line.to_string();
            if width >= 6 {
                assert!(text.starts_with("Secret"));
            }
            if width >= 14 {
                assert!(text.contains("******"));
            }
            if width >= 48 {
                assert_eq!(text, "Secret check  ******  Reading paste");
            }
        }
    }

    #[test]
    fn masks_and_styles_are_invariant_across_payloads_at_each_width() {
        for (prefix, first, second, shown) in [
            ("/secret ", "a", "🦀Δ", "/secret ******"),
            ("secret`", "a", "βββ", "secret`******`"),
            ("secret```", "x", "\r\n🌱\n\t``demo", "secret```******```"),
        ] {
            let mut entry = Entry::new("", true);
            assert!(entry.feedback().is_none());
            entry.insertion.feed(prefix).unwrap();
            let blank = entry.feedback().unwrap();
            entry.insertion.feed(first).unwrap();
            let short = entry.feedback().unwrap();
            entry.insertion.feed(second).unwrap();
            let long = entry.feedback().unwrap();
            for width in [0, 5, 12, 18, 28, 40, 80, 120] {
                let line = long.line(width);
                assert!(line.width() <= width);
                assert!(line == short.line(width) && line == blank.line(width));
                assert!(long.border().fg == Some(Color::Red));
                if width >= 6 {
                    assert!(line.to_string().starts_with("Secret"));
                }
                if width >= 28 {
                    assert!(line.to_string().ends_with(shown));
                }
            }
            entry.cancel();
            let blocked = entry.feedback().unwrap().line(40);
            assert!(blocked.to_string() == "Secret input discarded");
        }
    }
}
