//! The expanded listing's expected rows come from the reference agent 1.8.0:
//! `InteractiveMode.showLoadedResources` run with Node over the same resources,
//! with `HOME=/home/u`, and drawn by the reference TUI's `Container` at the
//! same width. The reference agent's sources are local (`user`, `project`),
//! `cli` for Quip's `path` scope, and `plugin:x` drawn as the reference agent
//! draws an npm or git package. The fixture's hidden directories are renamed
//! to others of the same length. The wrapping cases are the reference agent's
//! collapsed name lists, drawn by the same rows. The collapsed listing's count
//! rows are Quip's own. Each row is its style runs, with trailing spaces
//! trimmed.

use super::*;
use crate::{
    app::tests::{attached, fullscreen_chat, key, redraw, screen, wheel},
    network::Update,
};
use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEventKind};
use quip_types::{EnvironmentSource, ExtensionInfo, PromptTemplateInfo, SessionBinding, SkillInfo};
use ratatui::style::Color;
use ratatui::{Terminal, backend::TestBackend};

type Expected = &'static [&'static [(&'static str, &'static str)]];

/// The listing's palette under test: a style of its own for each role, so a
/// row drawn with the wrong role fails even where the terminal's fallback
/// palette draws both roles alike. A screen test that installed a test
/// palette, such as a golden's, gets that palette's styles instead.
pub(super) fn role(name: &str) -> Style {
    if crate::palette::TestPalette::installed().is_some() {
        return crate::palette::role(name);
    }
    let index = ROLES
        .iter()
        .position(|role| *role == name)
        .unwrap_or_else(|| panic!("the listing does not draw with {name}"));
    Style::new().fg(Color::Indexed(16 + index as u8))
}

#[test]
fn listing_roles_are_distinct_palette_roles() {
    for (index, name) in ROLES.iter().enumerate() {
        assert_ne!(crate::palette::role(name), Style::default(), "{name}");
        assert!(
            ROLES[..index].iter().all(|other| role(other) != role(name)),
            "{name}"
        );
    }
}

const HOME: &str = "/home/u";
const CWD: &str = "/home/u/proj";

fn skill(name: &str, path: &str, scope: ResourceScope, package: Option<&str>) -> SkillInfo {
    SkillInfo {
        name: name.into(),
        description: format!("The {name} skill"),
        path: path.into(),
        scope,
        package: package.map(Into::into),
        model_invocable: true,
    }
}

fn template(name: &str, path: &str) -> PromptTemplateInfo {
    PromptTemplateInfo {
        name: name.into(),
        description: String::new(),
        argument_hint: None,
        path: path.into(),
        scope: None,
    }
}

fn collision(name: &str, winner: &str, loser: &str) -> ResourceDiagnostic {
    ResourceDiagnostic {
        severity: DiagnosticSeverity::Warning,
        path: Some(loser.into()),
        message: format!("name \"{name}\" collision"),
        collision: Some(ResourceCollision {
            name: name.into(),
            winner_path: winner.into(),
            loser_path: loser.into(),
        }),
    }
}

fn diagnostic(
    severity: DiagnosticSeverity,
    path: Option<&str>,
    message: &str,
) -> ResourceDiagnostic {
    ResourceDiagnostic {
        severity,
        path: path.map(Into::into),
        message: message.into(),
        collision: None,
    }
}

/// The resources the reference fixture loads.
fn fixture() -> ResourceInventory {
    use ResourceScope::{Path, Project, User};
    ResourceInventory {
        instructions: vec![
            "/home/u/.ag/agent/AGENTS.md".into(),
            "/home/u/AGENTS.md".into(),
            "/home/u/proj/AGENTS.md".into(),
            "/home/u/proj/sub/CLAUDE.md".into(),
        ],
        templates: vec![
            template(
                "review",
                &format!("/home/u/proj/{}/prompts/review.md", compat::PROJECT_DIR),
            ),
            template("fix", "/home/u/.ag/agent/prompts/fix.md"),
            template("draft", "/home/u/proj/.quip/prompts/draft.md"),
            template("extra", "/home/u/more/extra.md"),
        ],
        skills: vec![
            skill("zeta", "/home/u/.quip/skills/zeta/SKILL.md", User, None),
            skill(
                "alpha",
                "/home/u/proj/.ag/skills/alpha/SKILL.md",
                Project,
                None,
            ),
            skill("beta", "/opt/skills/beta/SKILL.md", User, None),
            skill(
                "docs",
                "/home/u/.claude/plugins/cache/x/skills/docs/SKILL.md",
                User,
                Some("plugin:x"),
            ),
            skill("cli-skill", "/tmp/cli-skill/SKILL.md", Path, None),
        ],
        skill_diagnostics: vec![
            collision(
                "zeta",
                "/home/u/.quip/skills/zeta/SKILL.md",
                "/home/u/.ag/agent/skills/zeta/SKILL.md",
            ),
            diagnostic(
                DiagnosticSeverity::Warning,
                Some("/opt/skills/beta/SKILL.md"),
                "description exceeds 1024 characters",
            ),
            collision(
                "docs",
                "/home/u/.claude/plugins/cache/x/skills/docs/SKILL.md",
                "/home/u/.codex/skills/docs/SKILL.md",
            ),
            diagnostic(DiagnosticSeverity::Error, None, "skill index exceeds 2 MiB"),
            collision(
                "zeta",
                "/home/u/.quip/skills/zeta/SKILL.md",
                "/home/u/.claude/skills/zeta/SKILL.md",
            ),
        ],
        prompt_diagnostics: vec![collision(
            "fix",
            "/home/u/.ag/agent/prompts/fix.md",
            "/home/u/more/fix.md",
        )],
        extensions: vec![ExtensionInfo {
            name: "ext-one".into(),
            path: "/home/u/bin/ext-one".into(),
            scope: User,
        }],
        ..Default::default()
    }
}

const ISSUES: &[&str] = &["Extension broken: extension could not start: NotFound"];

/// No theme or keybinding loads.
static NO_CLIENT: ClientResources = ClientResources {
    sources: Vec::new(),
    diagnostics: Vec::new(),
};

fn listing<'a>(
    inventory: &'a ResourceInventory,
    issues: &'a [String],
    client: &'a ClientResources,
) -> Listing<'a> {
    Listing {
        inventory,
        extension_issues: issues,
        trust: &NO_TRUST,
        client,
        cwd: Some(Path::new(CWD)),
        home: Some(Path::new(HOME)),
        agent: None,
        quiet: false,
        fullscreen: false,
        expand: "ctrl+o",
    }
}

/// Each row's style runs, adjacent runs of one style merged, with trailing
/// spaces and empty runs removed.
fn runs(lines: &[Line<'_>]) -> Vec<Vec<(Style, String)>> {
    lines
        .iter()
        .map(|line| {
            let mut row: Vec<(Style, String)> = Vec::new();
            for span in &line.spans {
                let style = line.style.patch(span.style);
                match row.last_mut().filter(|(last, _)| *last == style) {
                    Some((_, text)) => text.push_str(&span.content),
                    None => row.push((style, span.content.to_string())),
                }
            }
            if let Some((_, text)) = row.last_mut() {
                let trimmed = text.trim_end().len();
                text.truncate(trimmed);
            }
            row.retain(|(_, text)| !text.is_empty());
            row
        })
        .collect()
}

fn expected(rows: Expected) -> Vec<Vec<(Style, String)>> {
    rows.iter()
        .map(|row| {
            row.iter()
                .map(|&(name, text)| {
                    let style = if name == "default" {
                        Style::default()
                    } else {
                        role(name)
                    };
                    (style, text.to_owned())
                })
                .collect()
        })
        .collect()
}

fn text(lines: &[Line<'_>]) -> Vec<String> {
    lines
        .iter()
        .map(|line| line.to_string().trim_end().to_owned())
        .collect()
}

fn assert_rows(actual: &[Line<'_>], rows: Expected) {
    let expected = expected(rows);
    let actual = runs(actual);
    for (index, (actual, expected)) in actual.iter().zip(&expected).enumerate() {
        assert_eq!(actual, expected, "row {index}");
    }
    assert_eq!(actual.len(), expected.len());
}

fn fixture_rows(width: u16, expanded: bool) -> Vec<Line<'static>> {
    let inventory = fixture();
    let issues: Vec<String> = ISSUES.iter().map(|issue| (*issue).to_owned()).collect();
    listing(&inventory, &issues, &NO_CLIENT).rows(width, expanded)
}

/// Collapsed, the listing counts what loaded in one row and each diagnostic
/// section's problems in another: problems in the warning color, or the error
/// color when one is an error, and names with later copies dimmed. The last
/// row names the key that lists the details. A part that does not fit starts
/// a new row, a column in from the edge.
#[test]
fn collapsed_listing_counts_what_loaded_and_each_section_s_problems() {
    assert_rows(&fixture_rows(60, false), COLLAPSED_60);
    assert_eq!(
        text(&fixture_rows(120, false)),
        [
            " Loaded 5 skills, 4 prompts, 1 extension, 4 context files",
            " 2 problems loading skills · 2 skills have differing copies; first copies used",
            " 1 prompt has a differing copy; first copy used",
            " 1 problem loading extensions · ctrl+o for details",
            "",
        ]
    );
}

/// Kinds with nothing loaded are left out, one of a kind is singular, and the
/// kinds come in a fixed order whatever the inventory holds. With nothing to
/// report, the count row names the key that lists what loaded.
#[test]
fn the_count_row_names_only_what_loaded() {
    let one = ResourceInventory {
        instructions: vec!["/home/u/proj/AGENTS.md".into()],
        skills: vec![skill(
            "only",
            "/home/u/.quip/skills/only/SKILL.md",
            ResourceScope::User,
            None,
        )],
        ..Default::default()
    };
    assert_eq!(
        text(&listing(&one, &[], &NO_CLIENT).rows(100, false)),
        [" Loaded 1 skill, 1 context file · ctrl+o to list", ""]
    );
    let templates = ResourceInventory {
        templates: vec![
            template("a", "/home/u/.quip/prompts/a.md"),
            template("b", "/home/u/.quip/prompts/b.md"),
        ],
        ..Default::default()
    };
    let rows = listing(&templates, &[], &NO_CLIENT).rows(100, false);
    assert_eq!(text(&rows), [" Loaded 2 prompts · ctrl+o to list", ""]);
    assert_eq!(
        runs(&rows[..1]),
        expected(&[&[
            ("default", " "),
            ("dim", "Loaded 2 prompts · ctrl+o to list"),
        ]])
    );
    assert!(
        listing(&ResourceInventory::default(), &[], &NO_CLIENT)
            .rows(100, false)
            .is_empty()
    );
}

/// Each diagnostic section collapses to one row of counts, in the sections'
/// order, and expands to the full section. Names with later copies are
/// counted once each, however many copies they have.
#[test]
fn diagnostics_collapse_to_counts_and_expand_in_full() {
    let issues = vec![
        "Extension broken: extension could not start".to_owned(),
        "Extension slow: timed out".to_owned(),
    ];
    let inventory = ResourceInventory {
        skill_diagnostics: vec![
            collision(
                "a",
                "/home/u/.codex/skills/a/SKILL.md",
                "/home/u/.claude/skills/a/SKILL.md",
            ),
            collision(
                "b",
                "/home/u/.codex/skills/b/SKILL.md",
                "/home/u/.claude/skills/b/SKILL.md",
            ),
            collision(
                "b",
                "/home/u/.codex/skills/b/SKILL.md",
                "/home/u/.agents/skills/b/SKILL.md",
            ),
        ],
        prompt_diagnostics: vec![diagnostic(
            DiagnosticSeverity::Warning,
            Some("/home/u/proj/.quip/prompts/bad.md"),
            "resource is not valid UTF-8",
        )],
        context_diagnostics: vec![diagnostic(
            DiagnosticSeverity::Error,
            None,
            "settings.toml error: expected a table",
        )],
        ..Default::default()
    };
    let client = ClientResources {
        sources: Vec::new(),
        diagnostics: vec![
            ClientDiagnostic {
                section: ClientSection::ThemeConflicts,
                diagnostic: collision(
                    "ocean",
                    "/home/u/.quip/themes/ocean.json",
                    "/home/u/work/ocean.json",
                ),
            },
            ClientDiagnostic {
                section: ClientSection::ThemeConflicts,
                diagnostic: diagnostic(
                    DiagnosticSeverity::Warning,
                    Some("/home/u/.quip/themes/broken.json"),
                    "Variable reference not found: base03",
                ),
            },
            ClientDiagnostic {
                section: ClientSection::KeybindingIssues,
                diagnostic: diagnostic(
                    DiagnosticSeverity::Error,
                    Some("/home/u/.quip/keybindings.toml"),
                    "\"app.sesion.new\": unknown keybinding action",
                ),
            },
        ],
    };
    let rows = listing(&inventory, &issues, &client).rows(120, false);
    assert_rows(&rows, DIAGNOSTICS_COLLAPSED);
    let expanded = text(&listing(&inventory, &issues, &client).rows(120, true));
    assert_eq!(
        expanded,
        [
            "[Skill warnings]",
            "  \"a\" collision:",
            "    ✓ ~/.codex/skills/a/SKILL.md",
            "    ✗ ~/.claude/skills/a/SKILL.md (skipped)",
            "  \"b\" collision:",
            "    ✓ ~/.codex/skills/b/SKILL.md",
            "    ✗ ~/.claude/skills/b/SKILL.md (skipped)",
            "    ✗ ~/.agents/skills/b/SKILL.md (skipped)",
            "",
            "[Prompt conflicts]",
            "  ~/proj/.quip/prompts/bad.md",
            "    resource is not valid UTF-8",
            "",
            "[Extension issues]",
            "  Extension broken: extension could not start",
            "  Extension slow: timed out",
            "",
            "[Theme conflicts]",
            "  \"ocean\" collision:",
            "    ✓ ~/.quip/themes/ocean.json",
            "    ✗ ~/work/ocean.json (skipped)",
            "  ~/.quip/themes/broken.json",
            "    Variable reference not found: base03",
            "",
            "[Keybinding issues]",
            "  ~/.quip/keybindings.toml",
            "    \"app.sesion.new\": unknown keybinding action",
            "",
            "[Resource diagnostics]",
            "  settings.toml error: expected a table",
            "",
        ]
    );

    // A quiet startup leaves out the count of what loaded, never the
    // diagnostics, collapsed or expanded.
    let quiet = |inventory: &ResourceInventory, expanded| {
        Listing {
            quiet: true,
            ..listing(inventory, &issues, &client)
        }
        .rows(120, expanded)
    };
    let loaded = ResourceInventory {
        skills: fixture().skills,
        ..inventory.clone()
    };
    assert_rows(&quiet(&loaded, false), DIAGNOSTICS_COLLAPSED);
    assert_eq!(text(&quiet(&loaded, true)), expanded);
    let mut listed = text(&listing(&loaded, &issues, &client).rows(120, false));
    assert_eq!(listed.remove(0), " Loaded 5 skills");
    assert_eq!(listed, text(&quiet(&loaded, false)));
    // With only the count of what loaded to show, a quiet startup shows
    // nothing.
    let only_loaded = ResourceInventory {
        skills: fixture().skills,
        ..Default::default()
    };
    assert!(
        Listing {
            quiet: true,
            ..listing(&only_loaded, &[], &NO_CLIENT)
        }
        .rows(120, false)
        .is_empty()
    );
}

/// When the daemon shortens a long inventory, it ends a list with a note of
/// what it left out. Skills left out loaded all the same, so the count row
/// counts them and the note is no problem; warnings left out are counted as
/// not listed. Expanded, the notes show as they are.
#[test]
fn the_daemon_s_notes_of_what_it_left_out_are_counted_not_reported() {
    let mut skill_diagnostics: Vec<ResourceDiagnostic> = (0..128)
        .map(|index| {
            collision(
                &format!("s{index}"),
                &format!("/home/u/.codex/skills/s{index}/SKILL.md"),
                &format!("/home/u/.claude/skills/s{index}/SKILL.md"),
            )
        })
        .collect();
    skill_diagnostics.push(OmissionNote::Skills(9).diagnostic());
    skill_diagnostics.push(OmissionNote::Warnings(70).diagnostic());
    let inventory = ResourceInventory {
        skills: vec![
            skill(
                "s",
                "/home/u/.quip/skills/s/SKILL.md",
                ResourceScope::User,
                None
            );
            3
        ],
        skill_diagnostics,
        context_diagnostics: vec![OmissionNote::Warnings(1).diagnostic()],
        ..Default::default()
    };
    let rows = listing(&inventory, &[], &NO_CLIENT).rows(200, false);
    assert_rows(
        &rows,
        &[
            &[("default", " "), ("dim", "Loaded 12 skills")],
            &[
                ("default", " "),
                (
                    "dim",
                    "128 skills have differing copies; first copies used · ",
                ),
                ("warning", "70 more warnings not listed"),
            ],
            &[
                ("default", " "),
                ("warning", "1 more warning not listed"),
                ("dim", " · ctrl+o for details"),
            ],
            &[],
        ],
    );
    let expanded = text(&listing(&inventory, &[], &NO_CLIENT).rows(200, true));
    for note in [
        "  9 more skills were left out of the listing.",
        "  70 more warnings were left out.",
        "[Resource diagnostics]",
        "  1 more warning was left out.",
    ] {
        assert!(expanded.contains(&note.to_owned()), "{note} {expanded:#?}");
    }

    // A note of skills alone adds a row to nothing but the count.
    let unlisted = ResourceInventory {
        skill_diagnostics: vec![OmissionNote::Skills(1).diagnostic()],
        ..Default::default()
    };
    assert_eq!(
        text(&listing(&unlisted, &[], &NO_CLIENT).rows(100, false)),
        [" Loaded 1 skill · ctrl+o to list", ""]
    );
}

/// At 80 columns and narrower, the count rows break between their counts
/// and phrases rather than inside them, each row a column in. The owner's
/// case, a count row and a row of skills with differing copies, takes two
/// rows at 80 columns.
#[test]
fn count_rows_wrap_between_their_parts() {
    let inventory = ResourceInventory {
        instructions: vec!["/home/u/proj/AGENTS.md".into(); 12],
        templates: vec![template("t", "/home/u/.quip/prompts/t.md"); 256],
        skills: vec![
            skill(
                "s",
                "/home/u/.quip/skills/s/SKILL.md",
                ResourceScope::User,
                None
            );
            128
        ],
        extensions: vec![
            ExtensionInfo {
                name: "e".into(),
                path: "/home/u/bin/e".into(),
                scope: ResourceScope::User,
            };
            3
        ],
        skill_diagnostics: vec![
            diagnostic(
                DiagnosticSeverity::Warning,
                Some("/opt/s/SKILL.md"),
                "skill description is missing",
            ),
            collision(
                "a",
                "/home/u/.codex/skills/a/SKILL.md",
                "/home/u/.claude/skills/a/SKILL.md",
            ),
        ],
        ..Default::default()
    };
    let rows = |width| text(&listing(&inventory, &[], &NO_CLIENT).rows(width, false));
    assert_eq!(
        rows(80),
        [
            " Loaded 128 skills, 256 prompts, 3 extensions, 12 context files",
            " 1 problem loading skills · 1 skill has a differing copy; first copy used",
            " ctrl+o for details",
            "",
        ]
    );
    assert_eq!(
        rows(40),
        [
            " Loaded 128 skills, 256 prompts,",
            " 3 extensions, 12 context files",
            " 1 problem loading skills",
            " 1 skill has a differing copy;",
            " first copy used · ctrl+o for details",
            "",
        ]
    );
    // A phrase wider than a row wraps at its spaces, and no row is wider than
    // the screen, which a one-column screen draws without the indent.
    let narrow = rows(20);
    let problem = narrow
        .iter()
        .position(|row| row == " 1 problem loading")
        .unwrap_or_else(|| panic!("{narrow:#?}"));
    assert_eq!(narrow[problem + 1], " skills");
    for width in [1, 2, 3, 8, 20, 30, 80] {
        let rows = listing(&inventory, &[], &NO_CLIENT).rows(width, false);
        for row in &rows {
            assert!(row.width() <= usize::from(width), "{width}: {row:?}");
        }
    }
    assert_eq!(rows(1)[..3], ["L", "o", "a"]);
    assert_eq!(rows(2)[..3], [" L", " o", " a"]);

    // Twelve skills with differing copies still fit in one row at 80
    // columns.
    let owner = ResourceInventory {
        instructions: vec!["/home/u/proj/AGENTS.md".into(); 3],
        templates: vec![template("t", "/home/u/.quip/prompts/t.md"); 4],
        skills: vec![
            skill(
                "s",
                "/home/u/.quip/skills/s/SKILL.md",
                ResourceScope::User,
                None
            );
            31
        ],
        extensions: inventory.extensions[..2].to_vec(),
        skill_diagnostics: (0..12)
            .map(|index| {
                collision(
                    &format!("s{index}"),
                    &format!("/home/u/.codex/skills/s{index}/SKILL.md"),
                    &format!("/home/u/.claude/skills/s{index}/SKILL.md"),
                )
            })
            .collect(),
        ..Default::default()
    };
    assert_eq!(
        text(&listing(&owner, &[], &NO_CLIENT).rows(80, false)),
        [
            " Loaded 31 skills, 4 prompts, 2 extensions, 3 context files",
            " 12 skills have differing copies; first copies used · ctrl+o for details",
            "",
        ]
    );
}

#[test]
fn expanded_listing_matches_the_reference() {
    assert_rows(&fixture_rows(60, true), EXPANDED_60);
}

#[test]
fn narrow_listing_wraps_as_the_reference() {
    assert_rows(&fixture_rows(30, true), EXPANDED_30);
}

/// The rows the listing draws for `sections` at `width`, after a blank row:
/// each a title, its lines and a blank row.
fn drawn(width: u16, sections: Vec<(&'static str, Vec<Spans>)>) -> Vec<Line<'static>> {
    let mut out = Rows {
        width: usize::from(width),
        rows: Vec::new(),
    };
    out.blank();
    for (title, lines) in sections {
        out.section(title, role("mdHeading"), lines);
    }
    out.rows
}

/// The reference agent's collapsed `[Context]` and `[Skills]` lists, which
/// Quip no longer draws, still pin down how its rows wrap.
#[test]
fn wrapping_keeps_empty_rows_and_breaks_around_cjk() {
    let rows = drawn(
        20,
        vec![
            (
                "[Context]",
                vec![dim("  資料/日本語のメモ.md, notes/日本語/AGENTS.md".into())],
            ),
            ("[Skills]", vec![dim("  café, 한국어스킬".into())]),
        ],
    );
    assert_rows(&rows, CJK_20);

    // A colored row broken at a space keeps the reference agent's escape codes,
    // so the word wider than a row after it leaves an empty row; the
    // default-colored path after a collision mark does not.
    let mut rows = drawn(
        30,
        vec![(
            "[Context]",
            vec![dim(format!("  {}, {}", "a".repeat(27), "b".repeat(39)))],
        )],
    );
    let inventory = ResourceInventory {
        skill_diagnostics: vec![collision(
            "n",
            "/w/c",
            &format!("/w/{} {}", "d".repeat(21), "e".repeat(39)),
        )],
        ..Default::default()
    };
    rows.extend(
        Listing {
            inventory: &inventory,
            extension_issues: &[],
            trust: &NO_TRUST,
            client: &NO_CLIENT,
            cwd: Some(Path::new("/w")),
            home: Some(Path::new(HOME)),
            agent: None,
            quiet: false,
            expand: "ctrl+o",
            fullscreen: false,
        }
        .rows(30, true),
    );
    assert_rows(&rows, WRAPPED_30);
}

#[test]
fn trailing_spaces_leave_an_empty_row_only_while_the_color_stays_open() {
    // The reference agent's color closes with a line's trailing spaces, so
    // dropping them at a break leaves no escape codes for another row. Before a
    // newline the color is still open, and the next row starts with its codes.
    let issues = vec!["0I2to 料국料の中 어のメ킬本メ   ".to_owned()];
    let inventory = ResourceInventory {
        skill_diagnostics: vec![
            diagnostic(DiagnosticSeverity::Warning, None, "abcdefgh   \nxyz"),
            diagnostic(DiagnosticSeverity::Error, None, "abcdefgh   "),
        ],
        ..Default::default()
    };
    assert_rows(
        &listing(&inventory, &issues, &NO_CLIENT).rows(11, true),
        TRAILING_SPACES_11,
    );
}

#[test]
fn quip_sections_follow_the_daemon_diagnostics_in_order() {
    let inventory = ResourceInventory {
        context_diagnostics: vec![diagnostic(
            DiagnosticSeverity::Warning,
            Some("/home/u/proj/AGENTS.md"),
            "resource exceeds its byte limit",
        )],
        diagnostics: vec!["/home/u/proj/AGENTS.md: resource exceeds its byte limit".into()],
        ..fixture()
    };
    let issues = vec!["Extension commands are unavailable: timed out".to_owned()];
    // The loaded theme carries its source, as the reference agent's loaded
    // themes do; the skipped one does not.
    let client = ClientResources {
        sources: vec![
            ClientSource {
                path: "/home/u/.quip/themes/solarized.json".into(),
                scope: ResourceScope::User,
                label: None,
            },
            ClientSource {
                path: "/home/u/proj/.ag/themes/dark.json".into(),
                scope: ResourceScope::Project,
                label: None,
            },
        ],
        diagnostics: vec![
            ClientDiagnostic {
                section: ClientSection::KeybindingIssues,
                diagnostic: diagnostic(
                    DiagnosticSeverity::Error,
                    Some("/home/u/.quip/keybindings.toml"),
                    "\"app.sesion.new\": unknown keybinding action",
                ),
            },
            ClientDiagnostic {
                section: ClientSection::ThemeConflicts,
                diagnostic: collision(
                    "solarized",
                    "/home/u/.quip/themes/solarized.json",
                    "/home/u/.ag/agent/themes/solarized.json",
                ),
            },
        ],
    };
    let rows = text(&listing(&inventory, &issues, &client).rows(60, true));
    let tail = &rows[rows
        .iter()
        .position(|row| row == "[Extension issues]")
        .unwrap()..];
    assert_eq!(
        tail,
        [
            "[Extension issues]",
            "  Extension commands are unavailable: timed out",
            "",
            "[Theme conflicts]",
            "  \"solarized\" collision:",
            "    ✓ user ~/.quip/themes/solarized.json",
            "    ✗ ~/.ag/agent/themes/solarized.json (skipped)",
            "",
            "[Keybinding issues]",
            "  ~/.quip/keybindings.toml",
            "    \"app.sesion.new\": unknown keybinding action",
            "",
            "[Resource diagnostics]",
            "  ~/proj/AGENTS.md",
            "    resource exceeds its byte limit",
            "",
        ]
    );
    let lines = listing(&inventory, &issues, &client).rows(60, true);
    let heading = rows
        .iter()
        .position(|row| row == "[Keybinding issues]")
        .unwrap();
    assert_eq!(lines[heading].spans[0].style, role("warning"));
    assert_eq!(lines[heading + 1].spans[0].style, role("error"));
    assert_eq!(lines[heading + 2].spans[0].style, role("error"));
}

/// Project resources that do not start, the folder's own problems and an
/// unreadable trust store follow the context files' warnings: collapsed, as
/// a row of their own that counts them, and expanded, in full under
/// `[Resource diagnostics]`.
#[test]
fn resource_diagnostics_name_the_project_resources_that_do_not_start() {
    let inventory = ResourceInventory {
        instructions: vec!["/home/u/proj/AGENTS.md".into()],
        context_diagnostics: vec![diagnostic(
            DiagnosticSeverity::Warning,
            Some("/home/u/proj/AGENTS.md"),
            "resource exceeds its byte limit",
        )],
        ..Default::default()
    };
    let trust = TrustListing {
        lines: vec![
            ".quip/mcp.json notes: ignored until trusted (/trust)".to_owned(),
            ".quip/mcp.json lint: ignored until trusted (/trust)".to_owned(),
            ".quip/extensions/fmt fmt: ignored until trusted (/trust)".to_owned(),
            ".quip/mcp.json docs: define authenticated servers in ~/.quip/settings.toml".to_owned(),
            "saved trust decisions cannot be read: fixture".to_owned(),
        ],
        ignored: vec![("MCP server", 2), ("extension", 1)],
        problems: 2,
        omitted: 0,
    };
    let rows = Listing {
        trust: &trust,
        ..listing(&inventory, &[], &NO_CLIENT)
    }
    .rows(100, true);
    assert_eq!(
        text(&rows)[text(&rows)
            .iter()
            .position(|row| row == "[Resource diagnostics]")
            .unwrap()..],
        [
            "[Resource diagnostics]",
            "  ~/proj/AGENTS.md",
            "    resource exceeds its byte limit",
            "  .quip/mcp.json notes: ignored until trusted (/trust)",
            "  .quip/mcp.json lint: ignored until trusted (/trust)",
            "  .quip/extensions/fmt fmt: ignored until trusted (/trust)",
            "  .quip/mcp.json docs: define authenticated servers in ~/.quip/settings.toml",
            "  saved trust decisions cannot be read: fixture",
            "",
        ]
    );
    let heading = text(&rows)
        .iter()
        .position(|row| row == "[Resource diagnostics]")
        .unwrap();
    assert_eq!(rows[heading].spans[0].style, role("warning"));
    assert_eq!(rows[heading + 3].spans[0].style, role("warning"));

    // Collapsed, the context file's warning keeps its row, and the trust
    // gets one that counts what does not start, by kind, and its problems.
    // A quiet startup shows it too.
    for quiet in [false, true] {
        let rows = Listing {
            trust: &trust,
            quiet,
            ..listing(&inventory, &[], &NO_CLIENT)
        }
        .rows(140, false);
        let expected = [
            " Loaded 1 context file",
            " 1 problem loading context files or settings",
            " Project resources ignored until trusted: 2 MCP servers, 1 extension (/trust) · \
             2 project trust problems · ctrl+o for details",
            "",
        ];
        assert_eq!(text(&rows), expected[usize::from(quiet)..], "{quiet}");
        let row = &rows[2 - usize::from(quiet)];
        assert!(
            row.spans
                .iter()
                .filter(|span| !span.content.trim().is_empty() && span.content != " · ")
                .take(4)
                .all(|span| span.style == role("warning")),
            "{row:?}"
        );
    }
    // Only resources that wait for trust, or only problems, and at 80
    // columns the row breaks between its counts.
    let waiting = TrustListing {
        problems: 0,
        ..trust.clone()
    };
    assert_eq!(
        text(
            &Listing {
                trust: &waiting,
                quiet: true,
                ..listing(&ResourceInventory::default(), &[], &NO_CLIENT)
            }
            .rows(80, false)
        ),
        [
            " Project resources ignored until trusted: 2 MCP servers, 1 extension (/trust)",
            " ctrl+o for details",
            "",
        ]
    );
    let problems = TrustListing {
        ignored: Vec::new(),
        problems: 1,
        ..trust.clone()
    };
    assert_eq!(
        text(
            &Listing {
                trust: &problems,
                quiet: true,
                ..listing(&ResourceInventory::default(), &[], &NO_CLIENT)
            }
            .rows(80, false)
        ),
        [" 1 project trust problem · ctrl+o for details", ""]
    );
    // Resources the trust view left out follow the counts they are not in,
    // and alone add no row.
    let omitted = TrustListing {
        omitted: 5,
        ..trust.clone()
    };
    assert_eq!(
        text(
            &Listing {
                trust: &omitted,
                quiet: true,
                ..listing(&ResourceInventory::default(), &[], &NO_CLIENT)
            }
            .rows(80, false)
        ),
        [
            " Project resources ignored until trusted: 2 MCP servers, 1 extension (/trust)",
            " 2 project trust problems · 5 more project resources not listed",
            " ctrl+o for details",
            "",
        ]
    );
    let alone = TrustListing {
        lines: Vec::new(),
        ignored: Vec::new(),
        problems: 0,
        omitted: 5,
    };
    assert!(
        Listing {
            trust: &alone,
            quiet: true,
            ..listing(&ResourceInventory::default(), &[], &NO_CLIENT)
        }
        .rows(80, false)
        .is_empty()
    );
    // Nothing to report adds no row.
    assert!(
        Listing {
            quiet: true,
            ..listing(&ResourceInventory::default(), &[], &NO_CLIENT)
        }
        .rows(80, false)
        .is_empty()
    );
}

/// `quip theme check` prints the `[Theme conflicts]` rows a chat's listing
/// draws for the same theme loads, multi-line messages, labels and control
/// characters included, without wrapping them.
#[test]
fn theme_text_gives_the_listing_s_theme_conflicts_rows() {
    let message = "Invalid theme \"/home/u/.quip/themes/bad.json\":\n\n\nOther errors:\n  - /colors/bogus: schema is false\u{1b}[2J";
    let client = ClientResources {
        sources: vec![ClientSource {
            path: "/home/u/.quip/themes/solarized.json".into(),
            scope: ResourceScope::User,
            label: Some("auto (user)"),
        }],
        diagnostics: vec![
            ClientDiagnostic {
                section: ClientSection::ThemeConflicts,
                diagnostic: diagnostic(
                    DiagnosticSeverity::Warning,
                    Some("/home/u/.quip/themes/bad.json"),
                    message,
                ),
            },
            ClientDiagnostic {
                section: ClientSection::ThemeConflicts,
                diagnostic: collision(
                    "solarized",
                    "/home/u/.quip/themes/solarized.json",
                    "/home/u/proj/.ag/themes/solarized.json",
                ),
            },
        ],
    };
    let inventory = ResourceInventory::default();
    let rows = text(&listing(&inventory, &[], &client).rows(400, true));
    let start = rows
        .iter()
        .position(|row| row == "[Theme conflicts]")
        .unwrap();
    let mut section = rows[start..].to_vec();
    assert_eq!(section.pop().as_deref(), Some(""));
    let shown = ThemeText {
        cwd: Some(Path::new(CWD)),
        home: Some(Path::new(HOME)),
        agent: None,
    };
    assert_eq!(shown.conflicts(&client), section);
    assert_eq!(
        section,
        [
            "[Theme conflicts]",
            "  \"solarized\" collision:",
            "    ✓ auto (user) ~/.quip/themes/solarized.json",
            "    ✗ ~/proj/.ag/themes/solarized.json (skipped)",
            "  ~/.quip/themes/bad.json",
            "    Invalid theme \"/home/u/.quip/themes/bad.json\":",
            "",
            "",
            "Other errors:",
            "  - /colors/bogus: schema is false",
        ]
    );
    assert_eq!(
        shown.source(&client, "/home/u/.quip/themes/solarized.json"),
        "auto (user) ~/.quip/themes/solarized.json"
    );
    assert!(shown.conflicts(&NO_CLIENT).is_empty());
}

/// An older daemon sends its prompt and context file warnings only as
/// strings. Collapsed, its template collisions count as names found more than
/// once, since it reports every later template of a loaded name, and its
/// other warnings as problems.
#[test]
fn an_older_daemon_lists_its_warnings_under_resource_diagnostics() {
    let legacy = ResourceInventory {
        diagnostics: vec![
            "/home/u/proj/.ag/prompts/fix.md: prompt /fix already loaded from /home/u/a.md".into(),
        ],
        ..Default::default()
    };
    let rows = listing(&legacy, &[], &NO_CLIENT).rows(100, true);
    assert_eq!(
        text(&rows),
        [
            "[Resource diagnostics]",
            "  /home/u/proj/.ag/prompts/fix.md: prompt /fix already loaded from /home/u/a.md",
            "",
        ]
    );
    assert_eq!(rows[1].spans[0].style, role("warning"));
    assert_rows(
        &listing(&legacy, &[], &NO_CLIENT).rows(100, false),
        &[
            &[
                ("default", " "),
                (
                    "dim",
                    "1 prompt is found more than once; first copy used · ctrl+o for details",
                ),
            ],
            &[],
        ],
    );
    let mixed = ResourceInventory {
        diagnostics: vec![
            "/home/u/b.md: prompt /fix already loaded from /home/u/a.md".into(),
            "/home/u/c.md: prompt /fix already loaded from /home/u/a.md".into(),
            "/home/u/d.md: prompt /draft already loaded from /home/u/e.md".into(),
            "/home/u/AGENTS.md: resource exceeds its byte limit".into(),
        ],
        ..Default::default()
    };
    assert_rows(
        &listing(&mixed, &[], &NO_CLIENT).rows(200, false),
        &[
            &[
                ("default", " "),
                (
                    "warning",
                    "1 problem loading prompts, context files or settings",
                ),
                (
                    "dim",
                    " · 2 prompts are found more than once; first copies used · ctrl+o for details",
                ),
            ],
            &[],
        ],
    );

    // A daemon that sends the structured lists also sends the strings for
    // older clients; the listing draws only the structured lists.
    let structured = ResourceInventory {
        prompt_diagnostics: vec![diagnostic(
            DiagnosticSeverity::Warning,
            Some("/home/u/a.md"),
            "could not read prompt path",
        )],
        diagnostics: vec!["/home/u/a.md: could not read prompt path".into()],
        ..Default::default()
    };
    assert_eq!(
        text(&listing(&structured, &[], &NO_CLIENT).rows(100, true)),
        [
            "[Prompt conflicts]",
            "  ~/a.md",
            "    could not read prompt path",
            "",
        ]
    );
    assert!(
        listing(&ResourceInventory::default(), &[], &NO_CLIENT)
            .rows(100, true)
            .is_empty()
    );
}

#[test]
fn a_template_lists_in_the_group_the_daemon_sends() {
    let sent = |name: &str, path: &str, scope| PromptTemplateInfo {
        scope: Some(scope),
        ..template(name, path)
    };
    let inventory = ResourceInventory {
        templates: vec![
            // A global prompt_paths entry inside the project's prompts.
            sent(
                ".hidden",
                "/home/u/proj/.quip/prompts/.hidden.md",
                ResourceScope::User,
            ),
            sent("cli", "/tmp/cli.md", ResourceScope::Path),
            sent(
                "local",
                "/home/u/proj/.quip/prompts/local.md",
                ResourceScope::Project,
            ),
            // From a daemon that predates the field.
            template(
                "guessed",
                &format!("/home/u/proj/{}/prompts/guessed.md", compat::PROJECT_DIR),
            ),
        ],
        prompt_diagnostics: vec![diagnostic(
            DiagnosticSeverity::Warning,
            Some("/tmp/cli.md"),
            "unused argument hint",
        )],
        ..Default::default()
    };
    assert_eq!(
        text(&listing(&inventory, &[], &NO_CLIENT).rows(100, true)),
        [
            "[Prompts]",
            "  project",
            "    /guessed",
            "    /local",
            "  user",
            "    /.hidden",
            "  path",
            "    /cli",
            "",
            "[Prompt conflicts]",
            "  path /tmp/cli.md",
            "    unused argument hint",
            "",
        ]
    );
}

#[test]
fn extensions_are_counted_collapsed_and_listed_by_path_and_name_expanded() {
    let extension = |name: &str, path: &str, scope| ExtensionInfo {
        name: name.into(),
        path: path.into(),
        scope,
    };
    use ResourceScope::{Project, User};
    let inventory = ResourceInventory {
        extensions: vec![
            extension("notes", "/home/u/bin/notes", User),
            extension("notes-two", "/opt/tools/bin/notes", User),
            extension("node", "/srv/ext/index.js", User),
            extension("py-a", "/usr/bin/python3", User),
            extension("py-b", "/usr/bin/python3", User),
            extension(
                "lint",
                "/home/u/proj/.quip/extensions/lint/index.ts",
                Project,
            ),
            extension("slash", "/home/u/a\\b", User),
            extension("home", "/home/u", User),
        ],
        ..Default::default()
    };
    let rows = |expanded| listing(&inventory, &[], &NO_CLIENT).rows(100, expanded);
    assert_eq!(
        text(&rows(false)),
        [" Loaded 8 extensions · ctrl+o to list", ""]
    );
    assert_rows(&rows(true), EXTENSIONS_EXPANDED);
}

/// Expanded, a skill shows its name after its path when its frontmatter
/// names it otherwise than its directory, or than its file for a skill that
/// is not a `SKILL.md`.
#[test]
fn a_skill_named_otherwise_than_its_path_shows_its_name() {
    use ResourceScope::User;
    let inventory = ResourceInventory {
        skills: vec![
            skill("tidy", "/home/u/.quip/skills/tidy/SKILL.md", User, None),
            skill("Review", "/home/u/.quip/skills/review/SKILL.md", User, None),
            skill("notes", "/home/u/more/notes.md", User, None),
            skill("draft", "/home/u/more/writing.md", User, None),
        ],
        ..Default::default()
    };
    assert_eq!(
        text(&listing(&inventory, &[], &NO_CLIENT).rows(100, true)),
        [
            "[Skills]",
            "  user",
            "    ~/.quip/skills/review/SKILL.md (Review)",
            "    ~/.quip/skills/tidy/SKILL.md",
            "    ~/more/notes.md",
            "    ~/more/writing.md (draft)",
            "",
        ]
    );
}

#[test]
fn working_directory_templates_are_project_templates() {
    let inventory = ResourceInventory::default();
    let listing = listing(&inventory, &[], &NO_CLIENT);
    let legacy = |rest: &str| format!("/home/u/proj/{}/prompts/{rest}", compat::PROJECT_DIR);
    for (path, scope) in [
        (
            "/home/u/proj/.quip/prompts/a.md".to_owned(),
            ResourceScope::Project,
        ),
        (legacy("a.md"), ResourceScope::Project),
        (legacy("nested/a.md"), ResourceScope::User),
        ("/home/u/proj/prompts/a.md".to_owned(), ResourceScope::User),
        ("/home/u/.quip/prompts/a.md".to_owned(), ResourceScope::User),
        (
            "/home/u/.ag/agent/prompts/a.md".to_owned(),
            ResourceScope::User,
        ),
    ] {
        assert_eq!(listing.guessed_template_scope(&path), scope, "{path}");
    }
    let unknown = Listing {
        cwd: None,
        ..listing
    };
    assert_eq!(
        unknown.guessed_template_scope(&legacy("a.md")),
        ResourceScope::User
    );
}

#[test]
fn paths_shorten_under_the_home_directory() {
    let inventory = ResourceInventory::default();
    let listing = listing(&inventory, &[], &NO_CLIENT);
    assert_eq!(listing.display("/home/u"), "~");
    assert_eq!(listing.display("/home/u/a/../b.md"), "~/b.md");
    assert_eq!(listing.display("/home/user/b.md"), "/home/user/b.md");
    assert_eq!(listing.display("relative/b.md"), "relative/b.md");
    let homeless = Listing {
        home: None,
        cwd: None,
        ..listing
    };
    assert_eq!(homeless.display("/home/u/b.md"), "/home/u/b.md");
}

#[test]
fn listing_text_is_terminal_safe() {
    let inventory = ResourceInventory {
        instructions: vec!["/home/u/proj/\u{1b}[31mAGENTS.md".into()],
        skills: vec![skill(
            "evil\u{1b}]0;title\u{7}",
            "/opt/\u{1b}[2Jskill/SKILL.md",
            ResourceScope::User,
            Some("plugin:\u{7}x"),
        )],
        skill_diagnostics: vec![diagnostic(
            DiagnosticSeverity::Warning,
            Some("/opt/\u{1b}[2Jskill/SKILL.md"),
            "bad\u{7} name",
        )],
        ..Default::default()
    };
    for expanded in [false, true] {
        for row in text(&listing(&inventory, &[], &NO_CLIENT).rows(80, expanded)) {
            assert!(
                !row.chars().any(|character| character.is_control()),
                "{row:?}"
            );
        }
    }
    let rows = text(&listing(&inventory, &[], &NO_CLIENT).rows(80, true));
    assert!(rows.contains(&"  ~/proj/AGENTS.md".to_owned()), "{rows:?}");
    assert!(rows.contains(&"    plugin:x".to_owned()), "{rows:?}");
    assert!(
        rows.contains(&"      /opt/skill/SKILL.md (evil)".to_owned()),
        "{rows:?}"
    );
    assert!(
        rows.contains(&"  plugin:x (user) /opt/skill/SKILL.md".to_owned()),
        "{rows:?}"
    );
}

#[test]
fn tabs_are_three_spaces() {
    let inventory = ResourceInventory {
        instructions: vec!["/home/u/proj/a\tb.md".into()],
        skill_diagnostics: vec![diagnostic(
            DiagnosticSeverity::Warning,
            Some("/opt/x\ty.md"),
            "bad\tname",
        )],
        ..Default::default()
    };
    // Extension diagnostics are made safe as they arrive.
    let mut app = attached();
    app.set_extension_commands(Err("x\ty".into()));
    assert_eq!(
        app.extension_issues,
        ["Extension commands are unavailable: x   y"]
    );
    assert_eq!(
        text(&listing(&inventory, &["x\ty".to_owned()], &NO_CLIENT).rows(60, true)),
        [
            "",
            "[Context]",
            "  ~/proj/a   b.md",
            "",
            "[Skill warnings]",
            "  /opt/x   y.md",
            "    bad   name",
            "",
            "[Extension issues]",
            "  x   y",
            "",
        ]
    );
}

#[test]
fn the_listing_is_drawn_again_only_when_an_input_changes() {
    let mut app = attached();
    let draw = |app: &mut App, width| {
        let rows = text(app.loaded_resources(width));
        (rows, app.listing.draws)
    };
    assert_eq!(draw(&mut app, 60), (Vec::new(), 1));
    assert_eq!(draw(&mut app, 60), (Vec::new(), 1));

    // The listing reads each of these fields, and changes with each.
    app.resources.templates = vec![template(
        "review",
        "/project with spaces/.quip/prompts/review.md",
    )];
    assert_eq!(
        draw(&mut app, 60),
        (strings(&[" Loaded 1 prompt · ctrl+o to list", ""]), 2)
    );
    app.extension_issues = vec!["Extension broken".into()];
    app.client_resources.diagnostics.push(ClientDiagnostic {
        section: ClientSection::KeybindingIssues,
        diagnostic: diagnostic(DiagnosticSeverity::Error, None, "unknown action"),
    });
    let collapsed = strings(&[
        " Loaded 1 prompt",
        " 1 problem loading extensions",
        " 1 problem loading keybindings · ctrl+o for details",
        "",
    ]);
    assert_eq!(draw(&mut app, 60), (collapsed.clone(), 3));
    assert_eq!(draw(&mut app, 60), (collapsed, 3));
    app.startup_expanded = true;
    let (rows, draws) = draw(&mut app, 60);
    assert_eq!(
        (&rows[..4], draws),
        (
            &strings(&["[Prompts]", "  project", "    /review", ""])[..],
            4
        )
    );
    // Outside the working directory, the template is a user template.
    app.session.as_mut().unwrap().cwd = "/elsewhere".into();
    let (rows, draws) = draw(&mut app, 60);
    assert_eq!(
        (&rows[..4], draws),
        (&strings(&["[Prompts]", "  user", "    /review", ""])[..], 5)
    );
    let (rows, draws) = draw(&mut app, 8);
    assert_eq!(
        (&rows[..3], draws),
        (&strings(&["[Prompts", "]", "  user"])[..], 6)
    );
    assert_eq!(draw(&mut app, 8).1, 6);
}

/// A chat that continues in another directory lists project resources
/// against that directory, where the daemon found them, as the footer and
/// the git branch follow it; the stored directory stays the chat's identity.
#[test]
fn the_listing_follows_the_directory_a_chat_continues_in() {
    let mut app = attached();
    app.resources = ResourceInventory {
        instructions: vec!["/moved/AGENTS.md".into()],
        templates: vec![template("review", "/moved/.quip/prompts/review.md")],
        ..Default::default()
    };
    let session = app.session.as_mut().unwrap();
    assert_ne!(session.cwd, "/moved");
    session.binding = Some(SessionBinding {
        environment_revision: 1,
        environment_bound_at: 5,
        environment_source: EnvironmentSource::Created,
        cwd_override: Some("/moved".into()),
    });
    assert_eq!(
        text(app.loaded_resources(60)),
        strings(&[" Loaded 1 prompt, 1 context file · ctrl+o to list", ""])
    );
    app.startup_expanded = true;
    let rows = text(app.loaded_resources(60));
    assert_eq!(
        &rows[4..8],
        strings(&["[Prompts]", "  project", "    /review", ""]),
        "{rows:?}"
    );
}

fn strings(rows: &[&str]) -> Vec<String> {
    rows.iter().map(|row| (*row).to_owned()).collect()
}

#[test]
fn listing_follows_the_header_and_ctrl_o() {
    let mut app = attached();
    let session_id = app.session.as_ref().unwrap().id;
    app.update(Update::Resources {
        session_id,
        inventory: ResourceInventory {
            instructions: vec!["/project with spaces/AGENTS.md".into()],
            templates: vec![template(
                "review",
                "/project with spaces/.quip/prompts/review.md",
            )],
            ..Default::default()
        },
    });
    app.extension_issues = vec!["Extension broken: extension could not start".into()];
    app.transcript.add_error("Error: after the listing".into());
    let rows = |app: &mut App| text(&app.inline_document(100, 40));
    let collapsed = rows(&mut app);
    let intro = collapsed
        .iter()
        .position(|row| row.contains("Quip can explain its own features"))
        .unwrap();
    // The header ends with a blank row, which the count rows follow.
    assert_eq!(
        collapsed[intro + 1..intro + 5],
        [
            "",
            " Loaded 1 prompt, 1 context file",
            " 1 problem loading extensions · ctrl+o for details",
            "",
        ]
    );
    let error = collapsed
        .iter()
        .position(|row| row.contains("Error: after the listing"))
        .unwrap();
    assert!(collapsed[intro + 5..error].iter().all(String::is_empty));

    let (actions, _) = tokio::sync::mpsc::channel(1);
    app.key(key(KeyCode::Char('o'), KeyModifiers::CONTROL), &actions);
    let expanded = rows(&mut app);
    let context = expanded.iter().position(|row| row == "[Context]").unwrap();
    // The path is absolute unless the test's home directory contains it.
    let path = Listing {
        inventory: &app.resources,
        extension_issues: &[],
        trust: &NO_TRUST,
        client: &NO_CLIENT,
        cwd: None,
        home: std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .as_deref()
            .map(Path::new),
        agent: None,
        quiet: false,
        fullscreen: false,
        expand: "ctrl+o",
    }
    .display("/project with spaces/AGENTS.md");
    assert_eq!(
        expanded[context..context + 7],
        [
            "[Context]",
            &format!("  {path}"),
            "",
            "[Prompts]",
            "  project",
            "    /review",
            "",
        ]
    );
    assert!(expanded.contains(&"[Extension issues]".to_owned()));
    assert!(
        !expanded[..context]
            .iter()
            .any(|row| row.contains("[Context]") || row.contains("Extension broken"))
    );
}

const COLLAPSED_60: Expected = &[
    &[
        ("default", " "),
        (
            "dim",
            "Loaded 5 skills, 4 prompts, 1 extension, 4 context files",
        ),
    ],
    &[
        ("default", " "),
        ("error", "2 problems loading skills"),
        ("dim", " · 2 skills have differing copies;"),
    ],
    &[("default", " "), ("dim", "first copies used")],
    &[
        ("default", " "),
        ("dim", "1 prompt has a differing copy; first copy used"),
    ],
    &[
        ("default", " "),
        ("warning", "1 problem loading extensions"),
        ("dim", " · ctrl+o for details"),
    ],
    &[],
];

/// The collapsed rows of `diagnostics_collapse_to_counts_and_expand_in_full`.
const DIAGNOSTICS_COLLAPSED: Expected = &[
    &[
        ("default", " "),
        ("dim", "2 skills have differing copies; first copies used"),
    ],
    &[("default", " "), ("warning", "1 problem loading prompts")],
    &[
        ("default", " "),
        ("warning", "2 problems loading extensions"),
    ],
    &[
        ("default", " "),
        ("warning", "1 problem loading themes"),
        ("dim", " · 1 theme is found more than once; first copy used"),
    ],
    &[("default", " "), ("error", "1 problem loading keybindings")],
    &[
        ("default", " "),
        ("error", "1 problem loading context files or settings"),
        ("dim", " · ctrl+o for details"),
    ],
    &[],
];

const EXPANDED_60: Expected = &[
    &[],
    &[("mdHeading", "[Context]")],
    &[("dim", "  ~/.ag/agent/AGENTS.md")],
    &[("dim", "  ~/AGENTS.md")],
    &[("dim", "  ~/proj/AGENTS.md")],
    &[("dim", "  ~/proj/sub/CLAUDE.md")],
    &[],
    &[("mdHeading", "[Skills]")],
    &[("default", "  "), ("accent", "project")],
    &[("dim", "    ~/proj/.ag/skills/alpha/SKILL.md")],
    &[("default", "  "), ("accent", "user")],
    &[("dim", "    ~/.quip/skills/zeta/SKILL.md")],
    &[("dim", "    /opt/skills/beta/SKILL.md")],
    &[("default", "    "), ("mdLink", "plugin:x")],
    &[(
        "dim",
        "      ~/.claude/plugins/cache/x/skills/docs/SKILL.md",
    )],
    &[("default", "  "), ("accent", "path")],
    &[("dim", "    /tmp/cli-skill/SKILL.md")],
    &[],
    &[("mdHeading", "[Prompts]")],
    &[("default", "  "), ("accent", "project")],
    &[("dim", "    /review")],
    &[("dim", "    /draft")],
    &[("default", "  "), ("accent", "user")],
    &[("dim", "    /fix")],
    &[("dim", "    /extra")],
    &[],
    &[("mdHeading", "[Extensions]")],
    &[("default", "  "), ("accent", "user")],
    &[("dim", "    ~/bin/ext-one")],
    &[],
    &[("warning", "[Skill warnings]")],
    &[("warning", "  \"zeta\" collision:")],
    &[
        ("dim", "    "),
        ("success", "✓"),
        ("default", " user ~/.quip/skills/zeta/SKILL.md"),
    ],
    &[
        ("dim", "    "),
        ("warning", "✗"),
        ("default", " ~/.ag/agent/skills/zeta/SKILL.md (skipped)"),
    ],
    &[
        ("dim", "    "),
        ("warning", "✗"),
        ("default", " ~/.claude/skills/zeta/SKILL.md (skipped)"),
    ],
    &[("warning", "  \"docs\" collision:")],
    &[
        ("dim", "    "),
        ("success", "✓"),
        ("default", " plugin:x (user)"),
    ],
    &[("default", "~/.claude/plugins/cache/x/skills/docs/SKILL.md")],
    &[
        ("dim", "    "),
        ("warning", "✗"),
        ("default", " ~/.codex/skills/docs/SKILL.md (skipped)"),
    ],
    &[("warning", "  user /opt/skills/beta/SKILL.md")],
    &[("warning", "    description exceeds 1024 characters")],
    &[("error", "  skill index exceeds 2 MiB")],
    &[],
    &[("warning", "[Prompt conflicts]")],
    &[("warning", "  \"fix\" collision:")],
    &[
        ("dim", "    "),
        ("success", "✓"),
        ("default", " user ~/.ag/agent/prompts/fix.md"),
    ],
    &[
        ("dim", "    "),
        ("warning", "✗"),
        ("default", " ~/more/fix.md (skipped)"),
    ],
    &[],
    &[("warning", "[Extension issues]")],
    &[(
        "warning",
        "  Extension broken: extension could not start: NotFound",
    )],
    &[],
];

const EXPANDED_30: Expected = &[
    &[],
    &[("mdHeading", "[Context]")],
    &[("dim", "  ~/.ag/agent/AGENTS.md")],
    &[("dim", "  ~/AGENTS.md")],
    &[("dim", "  ~/proj/AGENTS.md")],
    &[("dim", "  ~/proj/sub/CLAUDE.md")],
    &[],
    &[("mdHeading", "[Skills]")],
    &[("default", "  "), ("accent", "project")],
    &[],
    &[("dim", "~/proj/.ag/skills/alpha/SKILL.")],
    &[("dim", "md")],
    &[("default", "  "), ("accent", "user")],
    &[],
    &[("dim", "~/.quip/skills/zeta/SKILL.md")],
    &[("dim", "    /opt/skills/beta/SKILL.md")],
    &[("default", "    "), ("mdLink", "plugin:x")],
    &[],
    &[("dim", "~/.claude/plugins/cache/x/skil")],
    &[("dim", "ls/docs/SKILL.md")],
    &[("default", "  "), ("accent", "path")],
    &[("dim", "    /tmp/cli-skill/SKILL.md")],
    &[],
    &[("mdHeading", "[Prompts]")],
    &[("default", "  "), ("accent", "project")],
    &[("dim", "    /review")],
    &[("dim", "    /draft")],
    &[("default", "  "), ("accent", "user")],
    &[("dim", "    /fix")],
    &[("dim", "    /extra")],
    &[],
    &[("mdHeading", "[Extensions]")],
    &[("default", "  "), ("accent", "user")],
    &[("dim", "    ~/bin/ext-one")],
    &[],
    &[("warning", "[Skill warnings]")],
    &[("warning", "  \"zeta\" collision:")],
    &[("dim", "    "), ("success", "✓"), ("default", " user")],
    &[("default", "~/.quip/skills/zeta/SKILL.md")],
    &[("dim", "    "), ("warning", "✗")],
    &[("default", "~/.ag/agent/skills/zeta/SKILL.")],
    &[("default", "md (skipped)")],
    &[("dim", "    "), ("warning", "✗")],
    &[("default", "~/.claude/skills/zeta/SKILL.md")],
    &[("default", "(skipped)")],
    &[("warning", "  \"docs\" collision:")],
    &[
        ("dim", "    "),
        ("success", "✓"),
        ("default", " plugin:x (user)"),
    ],
    &[("default", "~/.claude/plugins/cache/x/skil")],
    &[("default", "ls/docs/SKILL.md")],
    &[("dim", "    "), ("warning", "✗")],
    &[("default", "~/.codex/skills/docs/SKILL.md")],
    &[("default", "(skipped)")],
    &[("warning", "  user")],
    &[("warning", "/opt/skills/beta/SKILL.md")],
    &[("warning", "    description exceeds 1024")],
    &[("warning", "characters")],
    &[("error", "  skill index exceeds 2 MiB")],
    &[],
    &[("warning", "[Prompt conflicts]")],
    &[("warning", "  \"fix\" collision:")],
    &[("dim", "    "), ("success", "✓"), ("default", " user")],
    &[("default", "~/.ag/agent/prompts/fix.md")],
    &[
        ("dim", "    "),
        ("warning", "✗"),
        ("default", " ~/more/fix.md (skipped)"),
    ],
    &[],
    &[("warning", "[Extension issues]")],
    &[("warning", "  Extension broken: extension")],
    &[("warning", "could not start: NotFound")],
    &[],
];

const CJK_20: Expected = &[
    &[],
    &[("mdHeading", "[Context]")],
    &[("dim", "  資料/日本語のメモ")],
    &[("dim", ".md, notes/日本語")],
    &[("dim", "/AGENTS.md")],
    &[],
    &[("mdHeading", "[Skills]")],
    &[("dim", "  café, 한국어스킬")],
    &[],
];

const TRAILING_SPACES_11: Expected = &[
    &[("warning", "[Skill")],
    &[("warning", "warnings]")],
    &[("warning", "  abcdefgh")],
    &[],
    &[("warning", "xyz")],
    &[("error", "  abcdefgh")],
    &[],
    &[("warning", "[Extension")],
    &[("warning", "issues]")],
    &[("warning", "  0I2to 料")],
    &[("warning", "국料の中 어")],
    &[("warning", "のメ킬本メ")],
    &[],
];

const WRAPPED_30: Expected = &[
    &[],
    &[("mdHeading", "[Context]")],
    &[("dim", "  aaaaaaaaaaaaaaaaaaaaaaaaaaa,")],
    &[],
    &[("dim", "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")],
    &[("dim", "bbbbbbbbb")],
    &[],
    &[("warning", "[Skill warnings]")],
    &[("warning", "  \"n\" collision:")],
    &[("dim", "    "), ("success", "✓"), ("default", " /w/c")],
    &[
        ("dim", "    "),
        ("warning", "✗"),
        ("default", " /w/ddddddddddddddddddddd"),
    ],
    &[("default", "eeeeeeeeeeeeeeeeeeeeeeeeeeeeee")],
    &[("default", "eeeeeeeee (skipped)")],
    &[],
];

/// The rows for the extensions of
/// `extensions_are_counted_collapsed_and_listed_by_path_and_name_expanded`:
/// the reference agent's display paths in scope groups, each followed by
/// the extension's name when the path does not end in it, so two that run
/// one interpreter can be told apart.
const EXTENSIONS_EXPANDED: Expected = &[
    &[("mdHeading", "[Extensions]")],
    &[("default", "  "), ("accent", "project")],
    &[("dim", "    ~/proj/.quip/extensions/lint")],
    &[("default", "  "), ("accent", "user")],
    &[("dim", "    ~ (home)")],
    &[("dim", "    ~/a\\b (slash)")],
    &[("dim", "    ~/bin/notes")],
    &[("dim", "    /opt/tools/bin/notes (notes-two)")],
    &[("dim", "    /srv/ext (node)")],
    &[("dim", "    /usr/bin/python3 (py-a)")],
    &[("dim", "    /usr/bin/python3 (py-b)")],
    &[],
];

/// A file in the compatible agent directory or the working directory's
/// legacy project directory shows by that directory's label in every
/// section, in diagnostics and in an older daemon's plain warnings.
#[test]
fn legacy_directories_show_by_their_labels() {
    use ResourceScope::{Project, User};
    let agent = Path::new(HOME).join(compat::HOME_AGENT_DIR);
    let project = Path::new(CWD).join(compat::PROJECT_DIR);
    let at = |root: &Path, rest: &str| root.join(rest).to_string_lossy().into_owned();
    let inventory = ResourceInventory {
        instructions: vec![
            at(&agent, "AGENTS.md"),
            at(&project, "APPEND_SYSTEM.md"),
            at(Path::new(CWD), "AGENTS.md"),
        ],
        templates: vec![template("review", &at(&project, "prompts/review.md"))],
        skills: vec![
            skill("tidy", &at(&agent, "skills/tidy/SKILL.md"), User, None),
            skill(
                "local",
                &at(&project, "skills/local/SKILL.md"),
                Project,
                None,
            ),
        ],
        skill_diagnostics: vec![collision(
            "tidy",
            &at(&agent, "skills/tidy/SKILL.md"),
            "/home/u/.claude/skills/tidy/SKILL.md",
        )],
        context_diagnostics: vec![diagnostic(
            DiagnosticSeverity::Warning,
            Some(&at(&project, "SYSTEM.md")),
            "a project SYSTEM.md is not used; put project guidance in AGENTS.md or APPEND_SYSTEM.md",
        )],
        ..Default::default()
    };
    let shown = |inventory: &ResourceInventory, expanded| {
        let listing = Listing {
            agent: Some(&agent),
            ..listing(inventory, &[], &NO_CLIENT)
        };
        text(&listing.rows(100, expanded))
    };
    let collapsed = shown(&inventory, false);
    let expanded = shown(&inventory, true);
    for row in [
        "  compatible agent directory/AGENTS.md",
        "  legacy project directory/APPEND_SYSTEM.md",
        "    compatible agent directory/skills/tidy/SKILL.md",
        "    legacy project directory/skills/local/SKILL.md",
        "    ✓ user compatible agent directory/skills/tidy/SKILL.md",
        "  legacy project directory/SYSTEM.md",
    ] {
        assert!(expanded.contains(&row.to_owned()), "{row}\n{expanded:#?}");
    }
    let raw = |rows: &[String]| {
        rows.iter()
            .any(|row| row.contains(compat::PROJECT_DIR) || row.contains(compat::HOME_AGENT_DIR))
    };
    assert!(!raw(&collapsed) && !raw(&expanded), "{expanded:#?}");

    // An older daemon sends its warnings as `<path>: <message>` strings.
    let older = ResourceInventory {
        diagnostics: vec![format!(
            "{}: resource is not valid UTF-8",
            at(&agent, "prompts/bad.md")
        )],
        ..Default::default()
    };
    assert_eq!(
        shown(&older, true),
        [
            "[Resource diagnostics]",
            "  compatible agent directory/prompts/bad.md: resource is not valid UTF-8",
            "",
        ]
    );

    // A relative agent directory is resolved against the working directory.
    let relative = Path::new("tools/agent");
    let listing = Listing {
        agent: Some(relative),
        ..listing(&inventory, &[], &NO_CLIENT)
    };
    assert_eq!(
        listing.display("/home/u/proj/tools/agent/AGENTS.md"),
        "compatible agent directory/AGENTS.md"
    );
}

/// Two skills and a skill that could not be read, which collapse to a count
/// row and a row of problems, for an attached chat.
fn clickable_inventory() -> ResourceInventory {
    ResourceInventory {
        skills: vec![
            skill(
                "alpha",
                "/home/u/.codex/skills/alpha/SKILL.md",
                ResourceScope::User,
                None,
            ),
            skill(
                "beta",
                "/home/u/.codex/skills/beta/SKILL.md",
                ResourceScope::User,
                None,
            ),
        ],
        skill_diagnostics: vec![diagnostic(
            DiagnosticSeverity::Warning,
            Some("/home/u/.codex/skills/gone"),
            "broken link: /home/u/old/gone does not exist; remove the link or restore its target",
        )],
        ..Default::default()
    }
}

/// The skill warnings for a broken link and for frontmatter that is not
/// valid YAML, as discovery words them, count as problems collapsed and show
/// under their paths expanded.
#[test]
fn skill_warnings_show_broken_links_and_invalid_yaml() {
    let inventory = ResourceInventory {
        skill_diagnostics: vec![
            diagnostic(
                DiagnosticSeverity::Warning,
                Some("/home/u/.codex/skills/gone"),
                "broken link: /home/u/old/gone does not exist; remove the link or restore its \
                 target",
            ),
            diagnostic(
                DiagnosticSeverity::Warning,
                Some("/home/u/.claude/skills/colon/SKILL.md"),
                "invalid YAML frontmatter at line 3: a value contains ': '; quote the value",
            ),
        ],
        ..clickable_inventory()
    };
    let rows = |expanded| text(&listing(&inventory, &[], &NO_CLIENT).rows(100, expanded));
    assert_eq!(
        rows(false),
        [
            " Loaded 2 skills",
            " 2 problems loading skills · ctrl+o for details",
            "",
        ]
    );
    let expanded = rows(true);
    let heading = expanded
        .iter()
        .position(|row| row == "[Skill warnings]")
        .unwrap_or_else(|| panic!("{expanded:#?}"));
    assert_eq!(
        expanded[heading..],
        [
            "[Skill warnings]",
            "  ~/.codex/skills/gone",
            "    broken link: /home/u/old/gone does not exist; remove the link or restore its target",
            "  ~/.claude/skills/colon/SKILL.md",
            "    invalid YAML frontmatter at line 3: a value contains ': '; quote the value",
            "",
        ]
    );
}

/// In fullscreen, where the mouse is captured, the last collapsed row names
/// the click beside Ctrl+O. Regular mode captures no mouse and names the key
/// alone. A row that holds the counts and the hint stays one row, short of
/// the last column in fullscreen, which the scrollbar takes.
#[test]
fn fullscreen_names_the_click_beside_ctrl_o() {
    let inventory = clickable_inventory();
    let rows = |fullscreen, width| {
        text(
            &Listing {
                fullscreen,
                ..listing(&inventory, &[], &NO_CLIENT)
            }
            .rows(width, false),
        )
    };
    assert_eq!(
        rows(true, 80),
        [
            " Loaded 2 skills",
            " 1 problem loading skills · ctrl+o or click for details",
            "",
        ]
    );
    // The row of problems takes 55 columns, so on a 55-column screen the
    // hint starts a row of its own and the last column stays free.
    assert_eq!(
        rows(true, 56)[1],
        " 1 problem loading skills · ctrl+o or click for details"
    );
    assert_eq!(
        rows(true, 55),
        [
            " Loaded 2 skills",
            " 1 problem loading skills",
            " ctrl+o or click for details",
            "",
        ]
    );
    // Regular mode, which draws no scrollbar, fills the last column.
    assert_eq!(
        rows(false, 47)[1],
        " 1 problem loading skills · ctrl+o for details"
    );
    assert_eq!(
        rows(false, 80),
        [
            " Loaded 2 skills",
            " 1 problem loading skills · ctrl+o for details",
            "",
        ]
    );
    let loaded = ResourceInventory {
        skill_diagnostics: Vec::new(),
        ..clickable_inventory()
    };
    assert_eq!(
        text(
            &Listing {
                fullscreen: true,
                ..listing(&loaded, &[], &NO_CLIENT)
            }
            .rows(80, false)
        ),
        [" Loaded 2 skills · ctrl+o or click to list", ""]
    );
    // Expanded, no row names a key.
    assert!(
        !text(
            &Listing {
                fullscreen: true,
                ..listing(&inventory, &[], &NO_CLIENT)
            }
            .rows(80, true)
        )
        .iter()
        .any(|row| row.contains("ctrl+o"))
    );

    // The terminal draws the hint its mode allows, in a fullscreen frame
    // and in the regular-mode document.
    let mut app = attached();
    let session_id = app.session.as_ref().unwrap().id;
    app.update(Update::Resources {
        session_id,
        inventory: clickable_inventory(),
    });
    let problems = |rows: Vec<String>| {
        rows.into_iter()
            .find(|row| row.starts_with(" 1 problem loading skills"))
            .unwrap_or_else(|| panic!("no row of problems"))
    };
    let regular = problems(text(&app.inline_document(80, 24)));
    assert_eq!(regular, " 1 problem loading skills · ctrl+o for details");
    app.fullscreen = true;
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
    redraw(&mut app, &mut terminal);
    let fullscreen = problems(
        screen(&terminal)
            .iter()
            .map(|row| row.trim_end().to_owned())
            .collect(),
    );
    assert_eq!(
        fullscreen,
        " 1 problem loading skills · ctrl+o or click for details"
    );
}

/// The screen row that starts with `prefix`.
fn screen_row(terminal: &Terminal<TestBackend>, prefix: &str) -> u16 {
    let rows = screen(terminal);
    let row = rows
        .iter()
        .position(|row| row.starts_with(prefix))
        .unwrap_or_else(|| panic!("no row starts with {prefix:?}: {rows:#?}"));
    u16::try_from(row).unwrap()
}

/// In fullscreen, a click on a row of the collapsed listing expands it as
/// Ctrl+O does, and a click on a row of the expanded listing collapses it
/// again. The rows are the ones the frame drew, wherever the view is
/// scrolled. A click on the header or on a blank row, a drag across a row,
/// which selects its text, and a click where the listing was before the
/// transcript scrolled it off the screen change nothing.
#[test]
fn a_click_on_a_listing_row_expands_or_collapses_it_in_fullscreen() {
    // Tall enough for the expanded header and listing.
    let (mut app, mut terminal) = fullscreen_chat(30, 80, 60);
    let session_id = app.session.as_ref().unwrap().id;
    app.update(Update::Resources {
        session_id,
        inventory: clickable_inventory(),
    });
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let left = MouseButton::Left;
    let click = |app: &mut App, terminal: &mut Terminal<TestBackend>, column, row| {
        app.event(wheel(MouseEventKind::Down(left), column, row), &tx);
        app.event(wheel(MouseEventKind::Up(left), column, row), &tx);
        redraw(app, terminal);
    };

    // The chat follows its end, below the listing.
    redraw(&mut app, &mut terminal);
    assert!(
        !screen(&terminal)
            .iter()
            .any(|row| row.starts_with(" Loaded 2 skills"))
    );
    app.scroll.scroll_to(0, true);
    redraw(&mut app, &mut terminal);
    let loaded = screen_row(&terminal, " Loaded 2 skills");
    let problems = screen_row(&terminal, " 1 problem loading skills");
    assert_eq!(problems, loaded + 1);
    // The scrollbar takes the last column.
    assert!(
        screen(&terminal)[usize::from(problems)].contains("skills · ctrl+o or click for details ")
    );

    // The header above the listing and the blank row after it are not
    // listing rows.
    let intro = screen_row(&terminal, " Quip can explain its own features");
    click(&mut app, &mut terminal, 3, intro);
    click(&mut app, &mut terminal, 3, problems + 1);
    assert!(!app.startup_expanded);
    // A drag across a row selects its text instead.
    app.event(wheel(MouseEventKind::Down(left), 2, loaded), &tx);
    app.event(wheel(MouseEventKind::Drag(left), 9, loaded), &tx);
    app.event(wheel(MouseEventKind::Up(left), 9, loaded), &tx);
    redraw(&mut app, &mut terminal);
    assert!(!app.startup_expanded);

    // A click on either row expands the listing, and the tool output with
    // it, as Ctrl+O does.
    click(&mut app, &mut terminal, 40, problems);
    assert!(app.startup_expanded && app.tools);
    let heading = screen_row(&terminal, "[Skill warnings]");
    assert!(
        screen(&terminal)
            .iter()
            .any(|row| row.contains("broken link: /home/u/old/gone does not exist"))
    );
    // A click on an expanded row collapses it again.
    click(&mut app, &mut terminal, 1, heading);
    assert!(!app.startup_expanded && !app.tools);
    assert_eq!(screen_row(&terminal, " Loaded 2 skills"), loaded);

    // Scrolled two rows down, the listing's rows are two rows higher.
    app.scroll.scroll_to(2, true);
    redraw(&mut app, &mut terminal);
    assert_eq!(screen_row(&terminal, " Loaded 2 skills"), loaded - 2);
    click(&mut app, &mut terminal, 3, loaded);
    assert!(!app.startup_expanded);
    click(&mut app, &mut terminal, 5, loaded - 2);
    assert!(app.startup_expanded);
    app.key(key(KeyCode::Char('o'), KeyModifiers::CONTROL), &tx);
    assert!(!app.startup_expanded);

    // Once the transcript scrolls the listing off the screen, a click where
    // its rows were reaches the transcript instead.
    app.scroll.scroll_to_end();
    redraw(&mut app, &mut terminal);
    assert!(
        !screen(&terminal)
            .iter()
            .any(|row| row.starts_with(" Loaded 2 skills"))
    );
    for row in [loaded, problems] {
        click(&mut app, &mut terminal, 7, row);
        assert!(!app.startup_expanded, "row {row}");
    }

    // Regular mode captures no mouse, so a click does nothing there.
    app.scroll.scroll_to(0, true);
    redraw(&mut app, &mut terminal);
    app.fullscreen = false;
    app.event(wheel(MouseEventKind::Down(left), 3, loaded), &tx);
    app.event(wheel(MouseEventKind::Up(left), 3, loaded), &tx);
    assert!(!app.startup_expanded);
}

/// A project folder no trust decision trusts, whose one project MCP server
/// waits for a decision, and with more resources than its trust view holds.
fn untrusted_with_more(session_id: quip_types::SessionId) -> quip_types::ProjectTrustView {
    use quip_types::{
        DecisionSource, DefaultProjectTrust, FolderDecision, ProjectResourceInfo,
        ProjectResourceKind, ResourceTrustState, TrustPromptReason,
    };
    quip_types::ProjectTrustView {
        session_id,
        root: "/work/foo".into(),
        parent: Some("/work".into()),
        saved: None,
        session_grant: None,
        folder: FolderDecision {
            trusted: false,
            source: DecisionSource::Undecided,
        },
        effective_trusted: false,
        child_of: None,
        policy: DefaultProjectTrust::Ask,
        prompt: Some(TrustPromptReason::FirstSeen),
        manifest_digest: "sha256:one".into(),
        resources: vec![ProjectResourceInfo {
            id: "mcp/notes".into(),
            kind: ProjectResourceKind::McpStdio,
            name: "notes".into(),
            source: ".quip/mcp.json".into(),
            summary: "./server.sh --stdio".into(),
            state: ResourceTrustState::New,
            admitted: false,
        }],
        omitted_resources: 3,
        diagnostics: Vec::new(),
        store_problem: None,
    }
}

/// The project trust's row is one of the collapsed rows. As the last one in
/// fullscreen it ends with the hint, after the count of resources the trust
/// view left out, and a click on it expands the listing as Ctrl+O does,
/// while a click on the expanded listing collapses it again. The progress
/// row of a daemon restart, drawn above the editor, and the trust notice
/// after the listing do not move the rows a click reaches, and a click on
/// the progress row changes nothing.
#[test]
fn a_click_on_the_trust_row_toggles_the_listing_beside_a_progress_row() {
    let (mut app, mut terminal) = fullscreen_chat(30, 80, 60);
    let session_id = app.session.as_ref().unwrap().id;
    app.update(Update::Resources {
        session_id,
        inventory: clickable_inventory(),
    });
    app.update(Update::Trust {
        view: Box::new(untrusted_with_more(session_id)),
        read: crate::network::trust::Read::Attached,
    });
    // A stopped clock, so the progress row's elapsed time stays `(0s)`
    // however long the test takes.
    const NOW: u64 = 1_800_000_000_000;
    app.clock = super::super::render::Clock::Fixed {
        since_start: std::time::Duration::ZERO,
        now_ms: NOW,
    };
    app.connection = Some(crate::network::ConnectionView {
        transition: quip_runtime::daemon_state::DaemonTransition::Restarting,
        since_ms: NOW,
        draining: false,
        verification: Default::default(),
    });
    let (tx, _rx) = tokio::sync::mpsc::channel(8);
    let left = MouseButton::Left;
    let click = |app: &mut App, terminal: &mut Terminal<TestBackend>, column, row| {
        app.event(wheel(MouseEventKind::Down(left), column, row), &tx);
        app.event(wheel(MouseEventKind::Up(left), column, row), &tx);
        redraw(app, terminal);
    };

    app.scroll.scroll_to(0, true);
    redraw(&mut app, &mut terminal);
    let rows = screen(&terminal);
    let progress = |terminal: &Terminal<TestBackend>| {
        let rows = screen(terminal);
        let row = rows
            .iter()
            .position(|row| row.contains(" Restarting the daemon… (0s)"))
            .unwrap_or_else(|| panic!("no progress row: {rows:#?}"));
        u16::try_from(row).unwrap()
    };
    // The trust notice follows the transcript, after the listing's rows.
    let notice = app
        .view
        .document
        .iter()
        .position(|line| line.to_string().contains("This project is not trusted."))
        .unwrap_or_else(|| panic!("no trust notice"));
    assert!(notice >= app.view.transcript.start && app.view.listing.end <= notice);
    // A row as drawn, without the scrollbar's column.
    let body = |row: u16| {
        rows[usize::from(row)]
            .chars()
            .take(79)
            .collect::<String>()
            .trim_end()
            .to_owned()
    };
    // The count row, the skill warnings' row, then the trust row, which
    // breaks between its counts; the hint follows the count of resources
    // the trust view left out. These rows are too short to reach the
    // scrollbar's column, which the 80x24 golden covers.
    let loaded = screen_row(&terminal, " Loaded 2 skills");
    let problems = screen_row(&terminal, " 1 problem loading skills");
    let trust = screen_row(&terminal, " Project resources ignored until trusted");
    assert_eq!((problems, trust), (loaded + 1, loaded + 2), "{rows:#?}");
    assert_eq!(body(problems), " 1 problem loading skills");
    assert_eq!(
        body(trust),
        " Project resources ignored until trusted: 1 MCP server (/trust)"
    );
    let last = trust + 1;
    assert_eq!(
        body(last),
        " 3 more project resources not listed · ctrl+o or click for details"
    );
    assert_eq!(body(last + 1), "");

    // The progress row is not a listing row.
    let progress_row = progress(&terminal);
    click(&mut app, &mut terminal, 3, progress_row);
    assert!(!app.startup_expanded);
    // Either trust row expands the listing, with the trust view's lines.
    click(&mut app, &mut terminal, 3, last);
    assert!(app.startup_expanded && app.tools);
    let more = screen_row(&terminal, "  3 more project resources not listed;");
    assert_eq!(screen_row(&terminal, "[Resource diagnostics]"), more - 2);
    assert!(progress(&terminal) > more);
    click(&mut app, &mut terminal, 3, more);
    assert!(!app.startup_expanded && !app.tools);
    assert_eq!(
        screen_row(&terminal, " Project resources ignored until trusted"),
        trust
    );
    click(&mut app, &mut terminal, 3, trust);
    assert!(app.startup_expanded);
}
