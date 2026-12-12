//! The startup listing of a chat with many skills, the owner's case: 31
//! skills, 12 of them kept with the same text in both `~/.codex/skills` and
//! `~/.claude/skills`, which the daemon no longer reports, and 2 kept with
//! different text, which it reports as collisions. Collapsed, the listing is
//! a row that counts what loaded and a row for the collisions, so the header
//! and logo stay on a 120x40 and an 80x24 screen; Ctrl+O lists every skill and
//! collision, from the top of the screen.

use super::{super::*, Goldens};
use crate::app::listing::{ClientDiagnostic, ClientSection};
use crate::{app::render::Clock, palette::TestPalette};
use quip_types::{
    DiagnosticSeverity, ExtensionInfo, PromptTemplateInfo, ResourceCollision, ResourceDiagnostic,
    ResourceInventory, ResourceScope, SkillInfo,
};

const HOME: &str = "/work/fixture/home";
const PROJECT: &str = "/work/fixture/project";
const SIZES: [(u16, u16); 2] = [(120, 40), (80, 24)];
/// The skills that load, the first 25 from `~/.codex/skills` and the rest
/// only in `~/.claude/skills`.
const SKILLS: [&str; 31] = [
    "api-design",
    "bash-scripts",
    "changelog",
    "code-review",
    "commit-messages",
    "css-layout",
    "data-viz",
    "debugging",
    "docker",
    "docs-style",
    "durable-objects",
    "email",
    "git-worktrees",
    "go-modules",
    "incident-notes",
    "json-schema",
    "kubernetes",
    "migrations",
    "perf-audit",
    "postgres",
    "python-tests",
    "release",
    "rust-async",
    "sandbox",
    "security-review",
    "sql-tuning",
    "terraform",
    "web-perf",
    "workers",
    "wrangler",
    "zig-build",
];
/// Kept in `~/.claude/skills` too, with the same text.
const IDENTICAL: [&str; 12] = [
    "api-design",
    "changelog",
    "code-review",
    "data-viz",
    "debugging",
    "docker",
    "durable-objects",
    "email",
    "kubernetes",
    "postgres",
    "sandbox",
    "security-review",
];
/// Kept in `~/.claude/skills` too, with different text.
const DIFFERENT: [&str; 2] = ["docs-style", "release"];

fn skill_path(root: &str, name: &str) -> String {
    format!("{HOME}/.{root}/skills/{name}/SKILL.md")
}

/// The chat's inventory, with a collision for each of `collided`.
fn inventory(collided: &[&str]) -> ResourceInventory {
    let skills = SKILLS
        .iter()
        .enumerate()
        .map(|(index, name)| SkillInfo {
            name: (*name).into(),
            description: format!("The {name} skill"),
            path: skill_path(if index < 25 { "codex" } else { "claude" }, name),
            scope: ResourceScope::User,
            package: None,
            model_invocable: true,
        })
        .collect();
    let skill_diagnostics = collided
        .iter()
        .map(|name| {
            let loser = skill_path("claude", name);
            ResourceDiagnostic {
                severity: DiagnosticSeverity::Warning,
                path: Some(loser.clone()),
                message: format!("name \"{name}\" collision"),
                collision: Some(ResourceCollision {
                    name: (*name).into(),
                    winner_path: skill_path("codex", name),
                    loser_path: loser,
                }),
            }
        })
        .collect();
    let template = |name: &str, scope| PromptTemplateInfo {
        name: name.into(),
        description: format!("The {name} prompt"),
        argument_hint: None,
        path: match scope {
            ResourceScope::Project => format!("{PROJECT}/.quip/prompts/{name}.md"),
            _ => format!("{HOME}/.quip/prompts/{name}.md"),
        },
        scope: Some(scope),
    };
    let extension = |name: &str| ExtensionInfo {
        name: name.into(),
        path: format!("{HOME}/bin/{name}-extension"),
        scope: ResourceScope::User,
    };
    ResourceInventory {
        instructions: vec![
            format!("{HOME}/.quip/AGENTS.md"),
            format!("{PROJECT}/AGENTS.md"),
            format!("{PROJECT}/docs/AGENTS.md"),
        ],
        templates: vec![
            template("fix", ResourceScope::Project),
            template("review", ResourceScope::Project),
            template("standup", ResourceScope::User),
            template("summarize", ResourceScope::User),
        ],
        skills,
        skill_diagnostics,
        extensions: vec![extension("lint"), extension("notes")],
        ..Default::default()
    }
}

/// A fullscreen app attached to an empty chat in the project, with `resources`.
fn attached(resources: ResourceInventory) -> App {
    let session_id = SessionId::new();
    let branch_id = BranchId::new();
    let mut app = App {
        fullscreen: true,
        launch_cwd: PROJECT.into(),
        profile: Some(DisplayProfile {
            model: "local-qwen4".into(),
            thinking: "high".into(),
            context_tokens: 1_048_576,
            automatic_compaction: true,
            context_policy: None,
        }),
        clock: Clock::Fixed {
            since_start: Duration::ZERO,
            now_ms: 1_000,
        },
        ..App::default()
    };
    app.update(Update::Attached {
        ephemeral: false,
        session: Box::new(Session {
            id: session_id,
            root_id: session_id,
            parent_id: None,
            copied_from: None,
            cwd: PROJECT.into(),
            name: String::new(),
            environment: None,
            active_branch: branch_id,
            metadata_revision: 1,
            created_at: 1,
            updated_at: 1,
            archived: false,
            binding: None,
        }),
        branch: Branch {
            id: branch_id,
            session_id,
            head: None,
            context_revision: 0,
        },
        nodes: Vec::new(),
        run: None,
        summaries: Vec::new(),
        names: Default::default(),
    });
    app.git_branch = Some("main".into());
    app.status.clear();
    app.update(Update::Resources {
        session_id,
        inventory: resources,
    });
    app
}

fn screen(app: &mut App, width: u16, height: u16) -> Vec<String> {
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| {
            (0..width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect()
}

/// Whether the header's version row and its hints are on the screen, in
/// fullscreen and in regular mode, where the terminal shows the last
/// `height - 1` rows of the document and the editor below it. In regular
/// mode, a row above the screen must be blank: at 80 columns the header
/// starts with a blank row, beside which the wide logo would start.
fn header_on_screen(app: &mut App, width: u16, height: u16) -> bool {
    let version = format!("v{}", env!("CARGO_PKG_VERSION"));
    let shown = screen(app, width, height);
    let fullscreen = shown.iter().any(|row| row.ends_with(&version))
        && shown.iter().any(|row| row.contains("escape interrupt"));
    app.fullscreen = false;
    let document: Vec<String> = app
        .inline_document(width, height)
        .iter()
        .map(ToString::to_string)
        .collect();
    app.fullscreen = true;
    let first = document.len().saturating_sub(usize::from(height) - 1);
    let regular = document[first..].iter().any(|row| row.contains(&version))
        && document[..first].iter().all(|row| row.trim().is_empty());
    fullscreen && regular
}

/// The daemon reports only the two skills whose copies differ, and the
/// collapsed listing counts the skills, prompts, extensions and context files
/// in one row and the collisions in another, below a header that stays on
/// screen. Ctrl+O draws every section in full, as before.
#[test]
fn many_skills_keep_the_startup_header_on_screen() {
    let _palette = TestPalette::Dark.install();
    let mut goldens = Goldens::new();
    for (width, height) in SIZES {
        let mut app = attached(inventory(&DIFFERENT));
        goldens.check("startup-listing-01-collapsed", &mut app, width, height);
        assert!(
            header_on_screen(&mut app, width, height),
            "{width}x{height}"
        );
        // Expanded and collapsed again, it still is, below the notice
        // Ctrl+O adds.
        let (actions, _received) = mpsc::channel(4);
        let ctrl_o = crossterm::event::KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
        let mut again = attached(inventory(&DIFFERENT));
        again.key(ctrl_o, &actions);
        again.key(ctrl_o, &actions);
        assert!(
            header_on_screen(&mut again, width, height),
            "{width}x{height}"
        );
        let rows = screen(&mut app, width, height);
        let listing = rows
            .iter()
            .position(|row| row == " Loaded 31 skills, 4 prompts, 2 extensions, 3 context files")
            .unwrap_or_else(|| panic!("{rows:#?}"));
        // At 80 columns the row and its hint would fill the last column,
        // which the scrollbar takes once the view scrolls, so the hint
        // starts the next row.
        let count = " 2 skills have differing copies; first copies used";
        let expected: &[&str] = if width == 80 {
            &[count, " ctrl+o or click for details", ""]
        } else {
            &[
                " 2 skills have differing copies; first copies used · ctrl+o or click for details",
                "",
            ]
        };
        assert_eq!(
            rows[listing + 1..listing + 1 + expected.len()],
            *expected,
            "{rows:#?}"
        );
    }
    let mut app = attached(inventory(&DIFFERENT));
    let (actions, _received) = mpsc::channel(4);
    app.key(
        crossterm::event::KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
        &actions,
    );
    // The view starts at the top, with the header and the start of the
    // listing, rather than following the end of the listing.
    goldens.check("startup-listing-02-expanded", &mut app, 120, 40);
    // A tall screen shows the expanded header and the whole listing.
    goldens.check("startup-listing-02-expanded", &mut app, 120, 100);
    goldens.finish("startup-listing-");
}

/// A daemon that still reports the identical copies, as one before this
/// change does, adds nothing but a larger count: the header stays on screen
/// at both sizes. At 80 columns the hint no longer fits after the count and
/// starts the next row.
#[test]
fn every_collision_still_fits_below_the_header() {
    let _palette = TestPalette::Dark.install();
    let collided: Vec<&str> = IDENTICAL.iter().chain(&DIFFERENT).copied().collect();
    for (width, height) in SIZES {
        let mut app = attached(inventory(&collided));
        assert!(
            header_on_screen(&mut app, width, height),
            "{width}x{height}"
        );
        let rows = screen(&mut app, width, height);
        let count = " 14 skills have differing copies; first copies used";
        let row = rows
            .iter()
            .position(|row| row.starts_with(count))
            .unwrap_or_else(|| panic!("{rows:#?}"));
        let expected: &[&str] = if width == 80 {
            &[count, " ctrl+o or click for details"]
        } else {
            &[" 14 skills have differing copies; first copies used · ctrl+o or click for details"]
        };
        assert_eq!(rows[row..row + expected.len()], *expected, "{rows:#?}");
    }
}

/// With `expand_tool_output` on, the header and the listing still start
/// collapsed, so the header stays on screen. The first Ctrl+O expands them
/// and leaves the tool output expanded; the next collapses both.
#[test]
fn expanded_tool_output_leaves_the_startup_listing_collapsed() {
    let _palette = TestPalette::Dark.install();
    for (width, height) in SIZES {
        let mut app = attached(inventory(&DIFFERENT));
        app.apply_appearance(quip_types::Appearance {
            expand_tool_output: true,
            ..quip_types::Appearance::default()
        });
        assert!(app.tools && !app.startup_expanded);
        assert!(
            header_on_screen(&mut app, width, height),
            "{width}x{height}"
        );
        let rows = screen(&mut app, width, height);
        assert!(!rows.iter().any(|row| row == "[Skills]"), "{rows:#?}");
        let (actions, _received) = mpsc::channel(4);
        let ctrl_o = crossterm::event::KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
        app.key(ctrl_o, &actions);
        assert!(app.tools && app.startup_expanded);
        let rows: Vec<String> = app
            .inline_document(width, height)
            .iter()
            .map(ToString::to_string)
            .collect();
        assert!(rows.iter().any(|row| row == "[Skills]"), "{rows:#?}");
        app.key(ctrl_o, &actions);
        assert!(!app.tools && !app.startup_expanded);
        assert!(
            header_on_screen(&mut app, width, height),
            "{width}x{height}"
        );
    }
}

/// Every diagnostic section reporting, with a problem and a collision where
/// a section can have both, still leaves the header on an 80x24 screen,
/// before Ctrl+O and after a second Ctrl+O adds its notice.
#[test]
fn every_section_reporting_fits_below_the_header() {
    let _palette = TestPalette::Dark.install();
    let warning = |path: &str, message: &str| ResourceDiagnostic {
        severity: DiagnosticSeverity::Warning,
        path: Some(path.into()),
        message: message.into(),
        collision: None,
    };
    let collision = |name: &str, root: &str| ResourceDiagnostic {
        severity: DiagnosticSeverity::Warning,
        path: Some(format!("{root}/b/{name}")),
        message: format!("name \"{name}\" collision"),
        collision: Some(ResourceCollision {
            name: name.into(),
            winner_path: format!("{root}/a/{name}"),
            loser_path: format!("{root}/b/{name}"),
        }),
    };
    let mut resources = inventory(&DIFFERENT);
    resources.skill_diagnostics.push(warning(
        &skill_path("claude", "bad"),
        "description is missing",
    ));
    resources.prompt_diagnostics = vec![
        collision("fix.md", PROJECT),
        warning(
            &format!("{HOME}/.quip/prompts/x.md"),
            "resource is not valid UTF-8",
        ),
    ];
    resources.context_diagnostics = vec![warning(
        &format!("{PROJECT}/AGENTS.md"),
        "resource exceeds its byte limit",
    )];
    for (width, height) in SIZES {
        let mut app = attached(resources.clone());
        app.extension_issues = vec!["Extension broken: extension could not start".into()];
        app.client_resources.diagnostics = vec![
            ClientDiagnostic {
                section: ClientSection::ThemeConflicts,
                diagnostic: collision("ocean.json", HOME),
            },
            ClientDiagnostic {
                section: ClientSection::ThemeConflicts,
                diagnostic: warning(&format!("{HOME}/.quip/themes/bad.json"), "Invalid theme"),
            },
            ClientDiagnostic {
                section: ClientSection::KeybindingIssues,
                diagnostic: warning(&format!("{HOME}/.quip/keybindings.toml"), "unknown action"),
            },
        ];
        assert!(
            header_on_screen(&mut app, width, height),
            "{width}x{height}"
        );
        let (actions, _received) = mpsc::channel(4);
        let ctrl_o = crossterm::event::KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL);
        app.key(ctrl_o, &actions);
        app.key(ctrl_o, &actions);
        assert!(
            header_on_screen(&mut app, width, height),
            "{width}x{height}: {:#?}",
            screen(&mut app, width, height)
        );
    }
}

/// A project folder that no trust decision trusts, holding two MCP servers
/// and an extension that do not start and a server that never can, as the
/// daemon reads it once the chat is shown.
fn untrusted(session_id: SessionId) -> quip_types::ProjectTrustView {
    use quip_types::{
        DecisionSource, DefaultProjectTrust, FolderDecision, ProjectResourceInfo,
        ProjectResourceKind, ResourceTrustState,
    };
    let resource = |kind, name: &str, source: &str, summary: &str, state| ProjectResourceInfo {
        id: match kind {
            ProjectResourceKind::Extension => format!("extension/{name}"),
            _ => format!("mcp/{name}"),
        },
        kind,
        name: name.into(),
        source: source.into(),
        summary: summary.into(),
        state,
        admitted: false,
    };
    quip_types::ProjectTrustView {
        session_id,
        root: PROJECT.into(),
        parent: Some("/work/fixture".into()),
        saved: None,
        session_grant: None,
        folder: FolderDecision {
            trusted: false,
            source: DecisionSource::Undecided,
        },
        effective_trusted: false,
        child_of: None,
        policy: DefaultProjectTrust::Ask,
        prompt: None,
        manifest_digest: "sha256:fixture".into(),
        resources: vec![
            resource(
                ProjectResourceKind::Extension,
                "fmt",
                ".quip/extensions/fmt",
                ".quip/extensions/fmt",
                ResourceTrustState::New,
            ),
            resource(
                ProjectResourceKind::McpHttp,
                "docs",
                ".quip/mcp.json",
                "https://host/mcp",
                ResourceTrustState::Invalid {
                    reason: "define authenticated servers in ~/.quip/settings.toml".into(),
                },
            ),
            resource(
                ProjectResourceKind::McpStdio,
                "issues",
                ".quip/mcp.json",
                "./issues.sh --stdio",
                ResourceTrustState::New,
            ),
            resource(
                ProjectResourceKind::McpStdio,
                "notes",
                ".quip/mcp.json",
                "./server.sh --stdio",
                ResourceTrustState::New,
            ),
        ],
        omitted_resources: 0,
        diagnostics: Vec::new(),
        store_problem: None,
    }
}

/// The project resources waiting for trust take one row after the others,
/// and the warning line follows the listing, while the header stays on
/// screen. Ctrl+O names each resource under `[Resource diagnostics]`, and
/// the view still starts at the header, which the warning line, a notice
/// rather than a message, does not change.
#[test]
fn project_resources_waiting_for_trust_take_one_row_below_the_header() {
    let _palette = TestPalette::Dark.install();
    let mut goldens = Goldens::new();
    let shown = |width, height| {
        let mut app = attached(inventory(&DIFFERENT));
        let session_id = app.session.as_ref().unwrap().id;
        app.update(Update::Trust {
            view: Box::new(untrusted(session_id)),
            read: crate::network::trust::Read::Attached,
        });
        assert!(app.transcript.is_empty());
        let rows = screen(&mut app, width, height);
        assert!(
            rows.iter()
                .any(|row| row.contains("This project is not trusted.")),
            "{rows:#?}"
        );
        app
    };
    for (width, height) in SIZES {
        let mut app = shown(width, height);
        goldens.check("startup-trust-01-collapsed", &mut app, width, height);
        assert!(
            header_on_screen(&mut app, width, height),
            "{width}x{height}"
        );
        let rows = screen(&mut app, width, height);
        let row = rows
            .iter()
            .position(|row| row.starts_with(" Project resources ignored until trusted"))
            .unwrap_or_else(|| panic!("{rows:#?}"));
        assert_eq!(
            rows[row - 1],
            " 2 skills have differing copies; first copies used"
        );
        // A row breaks between its counts, and the hint, which does not fit
        // after them at either width, starts the next row.
        let expected: &[&str] = if width == 80 {
            &[
                " Project resources ignored until trusted: 2 MCP servers, 1 extension (/trust)",
                " 1 project trust problem · ctrl+o or click for details",
            ]
        } else {
            &[
                " Project resources ignored until trusted: 2 MCP servers, 1 extension (/trust) · \
                 1 project trust problem",
                " ctrl+o or click for details",
            ]
        };
        assert_eq!(rows[row..row + expected.len()], *expected, "{rows:#?}");
        assert_eq!(rows[row + expected.len()], "");
    }
    let mut app = shown(120, 40);
    let (actions, _received) = mpsc::channel(4);
    app.key(
        crossterm::event::KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
        &actions,
    );
    goldens.check("startup-trust-02-expanded", &mut app, 120, 40);
    let rows: Vec<String> = app
        .inline_document(120, 100)
        .iter()
        .map(|row| row.to_string().trim_end().to_owned())
        .collect();
    let heading = rows
        .iter()
        .position(|row| row == "[Resource diagnostics]")
        .unwrap_or_else(|| panic!("{rows:#?}"));
    assert_eq!(
        rows[heading + 1..heading + 5],
        [
            "  .quip/extensions/fmt fmt: ignored until trusted (/trust)",
            "  .quip/mcp.json docs: define authenticated servers in ~/.quip/settings.toml",
            "  .quip/mcp.json issues: ignored until trusted (/trust)",
            "  .quip/mcp.json notes: ignored until trusted (/trust)",
        ]
    );
    goldens.finish("startup-trust-");
}
