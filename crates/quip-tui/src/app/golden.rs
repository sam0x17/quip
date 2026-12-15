//! Whole-screen goldens. A check draws an `App` to a ratatui `TestBackend`
//! and compares the screen with two files in `src/app/goldens/`:
//!
//! - `<name>.<width>x<height>.txt`: the text of every row, without trailing
//!   blanks;
//! - `<name>.<width>x<height>.styles`: the cursor, then each run of cells
//!   whose foreground, background or modifiers are not the default, as
//!   `row start..end fg=.. bg=.. modifiers`.
//!
//! `QUIP_BLESS_GOLDENS=1 cargo test -p quip-tui --lib golden` rewrites them
//! and removes goldens no check produces. The version in the header is
//! written as `v<version>`, so a release does not touch them. The time a
//! state shows comes from `render::Clock::Fixed`.
//!
//! A check draws with the `TestPalette` the test installed on its thread,
//! never the probed one, and gives the app the transcript theme that palette
//! brings. `Dark` goldens show the colors and backgrounds a terminal that
//! reports its palette gets; `Fallback` goldens, for a terminal that reports
//! none, have `.fallback` before the size: `<name>.fallback.<width>x<height>`.

mod agents;
mod baseline;
mod compact;
mod focus;
mod model_install;
mod models;
mod startup;
mod unmeasured;

use super::App;
use crate::{palette::TestPalette, transcript::TranscriptTheme};
use ratatui::{
    Terminal,
    backend::TestBackend,
    buffer::Buffer,
    style::{Color, Style},
};
use std::{collections::HashSet, fmt::Write as _, fs, path::PathBuf};
use unicode_width::UnicodeWidthStr;

const BLESS: &str = "QUIP_BLESS_GOLDENS";

pub(super) struct Goldens {
    directory: PathBuf,
    bless: bool,
    checked: HashSet<String>,
    failures: Vec<String>,
}

impl Goldens {
    pub(super) fn new() -> Self {
        Self::at(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/app/goldens"),
            std::env::var_os(BLESS).is_some_and(|value| value == "1"),
        )
    }

    fn at(directory: PathBuf, bless: bool) -> Self {
        Self {
            directory,
            bless,
            checked: HashSet::new(),
            failures: Vec::new(),
        }
    }

    /// Draw `app` at `width` x `height` with the installed test palette and
    /// compare the screen with the goldens for `name`, or write them when
    /// blessing. Returns the styles file's text.
    pub(super) fn check(&mut self, name: &str, app: &mut App, width: u16, height: u16) -> String {
        let palette = TestPalette::installed()
            .expect("install a TestPalette for the walk before checking goldens");
        let stem = match palette {
            TestPalette::Dark => format!("{name}.{width}x{height}"),
            TestPalette::Fallback => format!("{name}.fallback.{width}x{height}"),
        };
        assert!(self.checked.insert(stem.clone()), "{stem} is checked twice");
        apply_theme(app, palette);
        let (text, styles) = snapshot(app, width, height);
        let result = styles.clone();
        for (extension, shown) in [("txt", text), ("styles", styles)] {
            let path = self.directory.join(format!("{stem}.{extension}"));
            let recorded = fs::read_to_string(&path).ok();
            if recorded.as_deref() == Some(shown.as_str()) {
                continue;
            }
            if self.bless {
                fs::write(&path, shown).unwrap_or_else(|error| {
                    panic!("cannot write {}: {error}", path.display());
                });
            } else if let Some(recorded) = recorded {
                self.failures.push(format!(
                    "{} differs: {}",
                    path.display(),
                    first_difference(&recorded, &shown)
                ));
            } else {
                self.failures.push(format!("{} is missing", path.display()));
            }
        }
        result
    }

    /// Fail with every difference, and with each golden starting with
    /// `prefix` that no check produced. Blessing removes those instead.
    pub(super) fn finish(mut self, prefix: &str) {
        let mut entries: Vec<_> = fs::read_dir(&self.directory)
            .expect("the goldens directory")
            .map(|entry| entry.expect("a goldens entry").path())
            .collect();
        entries.sort();
        for path in entries {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("");
            let Some(stem) = name
                .strip_suffix(".txt")
                .or_else(|| name.strip_suffix(".styles"))
            else {
                continue;
            };
            if !stem.starts_with(prefix) || self.checked.contains(stem) {
                continue;
            }
            if self.bless {
                fs::remove_file(&path).expect("remove an orphaned golden");
            } else {
                self.failures
                    .push(format!("{} has no check", path.display()));
            }
        }
        assert!(
            self.failures.is_empty(),
            "{} golden problem(s); after checking the new screens, accept them with \
             {BLESS}=1 cargo test -p quip-tui --lib golden\n{}",
            self.failures.len(),
            self.failures.join("\n")
        );
    }
}

/// Give `app` the transcript theme that `palette` brings: the one the run
/// loop sets once the probe solves a palette, or the default one it keeps
/// when the terminal reports none.
pub(super) fn apply_theme(app: &mut App, palette: TestPalette) {
    match palette {
        TestPalette::Dark => app.update_theme(),
        TestPalette::Fallback => app.transcript.set_theme(TranscriptTheme::default()),
    }
}

/// The text and styles files for `app` drawn on a `width` x `height` screen.
fn snapshot(app: &mut App, width: u16, height: u16) -> (String, String) {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    terminal.draw(|frame| app.draw(frame)).expect("test draw");
    let backend = terminal.backend();
    let mut text = String::new();
    let mut styles = if backend.cursor_visible() {
        let at = backend.cursor_position();
        format!("cursor {} {}\n", at.x, at.y)
    } else {
        "cursor hidden\n".into()
    };
    for y in 0..height {
        let cells = mask_version(visible_cells(backend.buffer(), y));
        let row: String = cells.iter().map(|(symbol, _)| symbol.as_str()).collect();
        text.push_str(row.trim_end());
        text.push('\n');
        let mut column = 0;
        let mut runs: Vec<(usize, usize, Style)> = Vec::new();
        for (symbol, style) in &cells {
            let end = column + symbol.width().max(1);
            match runs.last_mut() {
                Some((_, last, previous)) if *last == column && previous == style => *last = end,
                _ => runs.push((column, end, *style)),
            }
            column = end;
        }
        for (start, end, style) in runs {
            if let Some(description) = describe(style) {
                let _ = writeln!(styles, "{y} {start}..{end} {description}");
            }
        }
    }
    (text, styles)
}

/// Row `y`'s cells as the terminal shows them: the columns a wide symbol
/// covers are left out, as ratatui's diff leaves them out.
fn visible_cells(buffer: &Buffer, y: u16) -> Vec<(String, Style)> {
    let mut cells = Vec::new();
    let mut hidden = 0;
    for x in 0..buffer.area.width {
        let cell = &buffer[(x, y)];
        if hidden > 0 {
            hidden -= 1;
            continue;
        }
        hidden = cell.symbol().width().saturating_sub(1);
        let style = Style::new()
            .fg(cell.fg)
            .bg(cell.bg)
            .add_modifier(cell.modifier);
        cells.push((cell.symbol().to_owned(), style));
    }
    cells
}

/// Replace the build's version with `v<version>`, keeping its style.
fn mask_version(mut cells: Vec<(String, Style)>) -> Vec<(String, Style)> {
    let version: Vec<String> = format!("v{}", env!("CARGO_PKG_VERSION"))
        .chars()
        .map(String::from)
        .collect();
    let found = cells.windows(version.len()).position(|window| {
        window
            .iter()
            .zip(&version)
            .all(|((symbol, _), expected)| symbol == expected)
    });
    if let Some(start) = found {
        let style = cells[start].1;
        cells.splice(
            start..start + version.len(),
            "v<version>"
                .chars()
                .map(|character| (character.into(), style)),
        );
    }
    cells
}

fn describe(style: Style) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(color) = style.fg.filter(|color| *color != Color::Reset) {
        parts.push(format!("fg={}", color_name(color)));
    }
    if let Some(color) = style.bg.filter(|color| *color != Color::Reset) {
        parts.push(format!("bg={}", color_name(color)));
    }
    parts.extend(
        style
            .add_modifier
            .difference(style.sub_modifier)
            .iter_names()
            .map(|(name, _)| name.to_lowercase()),
    );
    (!parts.is_empty()).then(|| parts.join(" "))
}

fn color_name(color: Color) -> String {
    match color {
        Color::Rgb(red, green, blue) => format!("#{red:02x}{green:02x}{blue:02x}"),
        Color::Indexed(index) => format!("i{index}"),
        named => format!("{named:?}").to_lowercase(),
    }
}

fn first_difference(recorded: &str, shown: &str) -> String {
    let (recorded, shown): (Vec<_>, Vec<_>) = (recorded.lines().collect(), shown.lines().collect());
    let line = recorded
        .iter()
        .zip(&shown)
        .position(|(recorded, shown)| recorded != shown)
        .unwrap_or(recorded.len().min(shown.len()));
    format!(
        "line {} was {:?}, now {:?}",
        line + 1,
        recorded.get(line).copied().unwrap_or("<end>"),
        shown.get(line).copied().unwrap_or("<end>")
    )
}

#[cfg(test)]
mod tests {
    use super::{super::tests::attached, *};
    use std::panic::{AssertUnwindSafe, catch_unwind};

    fn problems(goldens: Goldens, prefix: &str) -> Option<String> {
        catch_unwind(AssertUnwindSafe(|| goldens.finish(prefix)))
            .err()
            .map(|panic| panic.downcast_ref::<String>().cloned().unwrap_or_default())
    }

    #[test]
    fn goldens_are_blessed_then_compared_and_orphans_are_reported() {
        let directory = tempfile::tempdir().unwrap();
        let at = |bless| Goldens::at(directory.path().to_owned(), bless);
        let _palette = TestPalette::Dark.install();
        let mut app = attached();
        app.fullscreen = true;
        app.git_branch = Some("main".into());

        let mut goldens = at(true);
        goldens.check("demo-chat", &mut app, 60, 20);
        goldens.check("demo-gone", &mut app, 30, 8);
        assert_eq!(problems(goldens, "demo-"), None);
        let text = fs::read_to_string(directory.path().join("demo-chat.60x20.txt")).unwrap();
        assert_eq!(text.lines().count(), 20);
        assert!(text.contains("v<version>"), "{text}");
        assert!(!text.contains(env!("CARGO_PKG_VERSION")), "{text}");
        let styles = fs::read_to_string(directory.path().join("demo-chat.60x20.styles")).unwrap();
        assert!(styles.starts_with("cursor "), "{styles}");

        // The same screen passes; a changed one and a golden no check made fail.
        let mut goldens = at(false);
        goldens.check("demo-chat", &mut app, 60, 20);
        assert_eq!(
            problems(goldens, "demo-").as_deref().map(|problem| {
                problem.contains("demo-gone.30x8.txt has no check")
                    && problem.contains("demo-gone.30x8.styles has no check")
            }),
            Some(true)
        );
        app.editor.set_text("draft").unwrap();
        let mut goldens = at(false);
        goldens.check("demo-chat", &mut app, 60, 20);
        goldens.check("demo-gone", &mut app, 30, 8);
        let problem = problems(goldens, "demo-").unwrap();
        assert!(
            problem.contains("demo-chat.60x20.txt differs: line"),
            "{problem}"
        );
        assert!(problem.contains("demo-gone.30x8.txt differs"), "{problem}");

        // Blessing accepts the change and removes orphans.
        let mut goldens = at(true);
        goldens.check("demo-chat", &mut app, 60, 20);
        assert_eq!(problems(goldens, "demo-"), None);
        let mut left: Vec<_> = fs::read_dir(directory.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["demo-chat.60x20.styles", "demo-chat.60x20.txt"]);
    }

    /// Each palette has its own goldens, and a check needs one installed.
    #[test]
    fn goldens_name_their_palette_and_need_one_installed() {
        use quip_types::{
            BranchId, ConversationNode, Message, NodeId, NodePayload, Role, SessionId,
        };
        let directory = tempfile::tempdir().unwrap();
        let mut app = attached();
        app.fullscreen = true;
        app.transcript.append(&ConversationNode {
            step_ms: None,
            id: NodeId::new(),
            session_id: SessionId::new(),
            branch_id: BranchId::new(),
            parent: None,
            payload: NodePayload::Message(Message::text(Role::User, "hello")),
            created_at: 1,
        });
        let mut goldens = Goldens::at(directory.path().to_owned(), true);
        let missing = catch_unwind(AssertUnwindSafe(|| {
            goldens.check("demo", &mut app, 40, 12);
        }));
        assert!(missing.is_err());

        let mut goldens = Goldens::at(directory.path().to_owned(), true);
        let dark = {
            let _palette = TestPalette::Dark.install();
            goldens.check("demo", &mut app, 40, 12)
        };
        let fallback = {
            let _palette = TestPalette::Fallback.install();
            goldens.check("demo", &mut app, 40, 12)
        };
        assert_eq!(problems(goldens, "demo"), None);
        assert!(directory.path().join("demo.40x12.styles").exists());
        assert!(directory.path().join("demo.fallback.40x12.styles").exists());
        // The dark palette paints the user's message box; the fallback has
        // no backgrounds at all.
        assert!(dark.contains(" bg=#"), "{dark}");
        assert!(!fallback.contains(" bg="), "{fallback}");
    }

    #[test]
    fn styles_name_colors_and_modifiers_and_skip_the_default() {
        use ratatui::style::Modifier;
        assert_eq!(describe(Style::new()), None);
        assert_eq!(describe(Style::new().fg(Color::Reset)), None);
        assert_eq!(
            describe(
                Style::new()
                    .fg(Color::Rgb(1, 2, 255))
                    .bg(Color::Indexed(236))
                    .add_modifier(Modifier::BOLD | Modifier::ITALIC)
            )
            .as_deref(),
            Some("fg=#0102ff bg=i236 bold italic")
        );
        assert_eq!(
            describe(Style::new().fg(Color::DarkGray)).as_deref(),
            Some("fg=darkgray")
        );
    }
}
