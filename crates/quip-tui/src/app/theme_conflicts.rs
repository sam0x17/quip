//! Pi's `[Theme conflicts]` section (`interactive-mode.js` `formatDiagnostics` and
//! `formatPathWithSource`), drawn after the header whether or not it is expanded, as Pi shows
//! diagnostics even when startup is quiet.
//!
//! mcp MR11's startup listing takes this section over. Its `ClientResources` is filled from
//! [`Registry::sources`] and [`Registry::diagnostics`], which are already in its shape, and
//! this module goes.

use crate::{
    palette::role,
    theme::registry::{Registry, ThemeCollision, ThemeSource},
    transcript::text_lines,
};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use std::path::Path;

/// The section's rows, then a blank row, or nothing without diagnostics. Each name that
/// several files define comes first, with its winning file and each skipped one, then each
/// path that loaded nothing, with why.
pub(super) fn rows(registry: &Registry, width: u16) -> Vec<Line<'static>> {
    if !registry.has_diagnostics() {
        return Vec::new();
    }
    let sources: Vec<ThemeSource<'_>> = registry.sources().collect();
    let path = |path: &Path| with_source(path, &sources);
    let (warning, dim) = (role("warning"), role("dim"));
    let mut lines = text_lines(&[Span::styled("[Theme conflicts]", warning)], width);
    let mut add = |spans: &[Span<'_>]| lines.extend(text_lines(spans, width));
    // Pi nests the mark's color in the line's `dim`; closing it resets the foreground, so the
    // rest of the line takes the terminal's default color.
    let marked = |mark: &'static str, color: &str, rest: String| {
        let (mark_style, rest_style) = nested(dim, role(color));
        [
            Span::styled("    ", dim),
            Span::styled(mark, mark_style),
            Span::styled(rest, rest_style),
        ]
    };
    let diagnostics = registry.diagnostics();
    let mut collisions: Vec<(&str, Vec<&ThemeCollision<'_>>)> = Vec::new();
    for collision in diagnostics
        .iter()
        .filter_map(|item| item.collision.as_ref())
    {
        match collisions
            .iter_mut()
            .find(|(name, _)| *name == collision.name)
        {
            Some((_, group)) => group.push(collision),
            None => collisions.push((collision.name, vec![collision])),
        }
    }
    for (name, group) in collisions {
        add(&[Span::styled(format!("  \"{name}\" collision:"), warning)]);
        add(&marked(
            "✓",
            "success",
            format!(" {}", path(group[0].winner_path)),
        ));
        for collision in group {
            add(&marked(
                "✗",
                "warning",
                format!(" {} (skipped)", path(collision.loser_path)),
            ));
        }
    }
    for item in diagnostics.iter().filter(|item| item.collision.is_none()) {
        add(&[Span::styled(format!("  {}", path(item.path)), warning)]);
        add(&[Span::styled(format!("    {}", item.message), warning)]);
    }
    lines.push(Line::raw(""));
    lines
}

/// Pi's `formatPathWithSource` with `findSourceInfoForPath`: the path after the label of the
/// loaded theme at it or at its nearest ancestor, else the path alone.
fn with_source(path: &Path, sources: &[ThemeSource<'_>]) -> String {
    let label = path
        .ancestors()
        .find_map(|ancestor| sources.iter().find(|source| source.path == ancestor));
    match label {
        Some(source) => format!("{} {}", source.label, display(path)),
        None => display(path),
    }
}

/// Pi's `formatDisplayPath`: a path under the home directory as `~/…`.
pub(super) fn display(path: &Path) -> String {
    let home = std::env::var_os("HOME");
    match home.as_ref().and_then(|home| path.strip_prefix(home).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~/{}", rest.display()),
        None => path.to_string_lossy().into_owned(),
    }
}

/// The styles of Pi's `theme.fg(outer, … + theme.fg(inner, mark) + rest)`: the mark takes the
/// inner color over the outer style, and the inner close (`39m`, with `22m` for a faint token)
/// leaves `rest` in the default color, faint only if the outer token is and the inner is not.
fn nested(outer: Style, inner: Style) -> (Style, Style) {
    let mut modifiers = outer.add_modifier;
    if inner.add_modifier.contains(Modifier::DIM) {
        modifiers.remove(Modifier::DIM);
    }
    (outer.patch(inner), Style::new().add_modifier(modifiers))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::tests::{attached, screen},
        theme::{
            BUILTINS,
            controller::ThemeController,
            registry::{self, Sources},
        },
    };
    use ratatui::{Terminal, backend::TestBackend};
    use std::path::PathBuf;

    /// A copy of Pi's dark theme under another name.
    fn theme(name: &str) -> String {
        let mut document: serde_json::Value = serde_json::from_str(BUILTINS[0].1).unwrap();
        document["name"] = name.into();
        document.to_string()
    }

    fn build(root: &Path, cli: &[PathBuf]) -> Registry {
        registry::build(&Sources {
            config: root,
            pi_agent_dir: None,
            home: None,
            cwd: root,
            settings: &[],
            cli,
            no_themes: false,
        })
    }

    #[test]
    fn collisions_then_failed_paths_with_pi_s_labels_and_colors() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("themes");
        std::fs::create_dir_all(&dir).unwrap();
        // Theme names are drawn without the terminal sequences they may hold.
        let name = "e\u{1b}]52;c;aGk=\u{7}vil";
        let winner = dir.join("a.json");
        let loser = root.path().join("flag.json");
        let broken = dir.join("broken.json");
        std::fs::write(&winner, theme(name)).unwrap();
        std::fs::write(&loser, theme(name)).unwrap();
        std::fs::write(&broken, "{").unwrap();
        let lines = rows(&build(root.path(), std::slice::from_ref(&loser)), 200);
        let text: Vec<String> = lines.iter().map(Line::to_string).collect();
        assert!(text.iter().all(|row| !row.contains('\u{1b}')), "{text:?}");
        assert_eq!(
            text[..4],
            [
                "[Theme conflicts]".to_owned(),
                "  \"evil\" collision:".into(),
                format!("    ✓ auto (user) {}", winner.display()),
                // Pi labels a path only at a theme it loaded.
                format!("    ✗ {} (skipped)", loser.display()),
            ]
        );
        assert_eq!(text[4], format!("  {}", broken.display()));
        assert!(
            text[5].starts_with(&format!("    Failed to parse theme {}: ", broken.display())),
            "{}",
            text[5]
        );
        assert_eq!(text[6..], [String::new()]);
        assert_eq!(lines[0].spans[0].style, role("warning"));
        assert_eq!(lines[1].spans[0].style, role("warning"));
        let (mark, rest) = nested(role("dim"), role("success"));
        let styles: Vec<_> = lines[2].spans.iter().map(|span| span.style).collect();
        assert_eq!(styles, [role("dim"), mark, rest]);
        let (mark, _) = nested(role("dim"), role("warning"));
        assert_eq!(lines[3].spans[1].style, mark);
        assert_eq!(lines[4].spans[0].style, role("warning"));
        assert_eq!(lines[5].spans[0].style, role("warning"));
        // Without diagnostics there is no section.
        assert!(rows(&Registry::default(), 200).is_empty());
    }

    #[test]
    fn a_file_loaded_twice_labels_its_skipped_copy_too() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("themes");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("z.json");
        std::fs::write(&file, theme("twice")).unwrap();
        // The theme directory loads it, and `--theme` naming the directory loads it again.
        let text: Vec<String> = rows(&build(root.path(), &[dir]), 200)
            .iter()
            .map(Line::to_string)
            .collect();
        assert_eq!(
            text,
            [
                "[Theme conflicts]".to_owned(),
                "  \"twice\" collision:".into(),
                format!("    ✓ auto (user) {}", file.display()),
                format!("    ✗ auto (user) {} (skipped)", file.display()),
                String::new(),
            ]
        );
    }

    #[test]
    fn the_section_follows_the_header_collapsed_and_expanded() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("themes")).unwrap();
        std::fs::write(root.path().join("themes/broken.json"), "{").unwrap();
        let mut app = attached();
        app.fullscreen = true;
        app.extension_issues = vec!["Extension broken: extension could not start".into()];
        app.theme = ThemeController::new(build(root.path(), &[]), None, None, None);
        for expanded in [false, true] {
            app.tools = expanded;
            let mut terminal = Terminal::new(TestBackend::new(200, 60)).unwrap();
            terminal.draw(|frame| app.draw(frame)).unwrap();
            let rows: Vec<String> = screen(&terminal)
                .iter()
                .map(|row| row.trim().to_owned())
                .collect();
            let section = rows
                .iter()
                .position(|row| row == "[Theme conflicts]")
                .unwrap_or_else(|| panic!("{}", rows.join("\n")));
            // The header ends with its intro and a blank row. Extension issues show above the
            // intro, and only when expanded.
            assert_eq!(rows[section - 1], "");
            assert_eq!(
                rows[section - 2],
                "Quip can explain its own features and look up its docs. Ask it how to use or \
                 extend Quip.",
                "{}",
                rows.join("\n")
            );
            assert_eq!(rows.iter().any(|row| row == "[Extension issues]"), expanded);
            assert!(rows[section + 1].ends_with("themes/broken.json"));
        }
    }

    #[test]
    fn a_nested_mark_resets_the_rest_of_the_line_to_the_default_color() {
        use ratatui::style::Color;
        let dim = Style::new()
            .fg(Color::Indexed(8))
            .add_modifier(Modifier::DIM);
        let plain = Style::new().fg(Color::Indexed(2));
        assert_eq!(
            nested(dim, plain),
            (
                Style::new()
                    .fg(Color::Indexed(2))
                    .add_modifier(Modifier::DIM),
                Style::new().add_modifier(Modifier::DIM)
            )
        );
        let faint = plain.add_modifier(Modifier::DIM);
        assert_eq!(nested(dim, faint).1, Style::new());
    }
}
