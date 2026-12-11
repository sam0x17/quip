//! The startup listing of a chat with many skills, the owner's case: 31
//! skills, 12 of them kept with the same text in both `~/.codex/skills` and
//! `~/.claude/skills`, which the daemon no longer reports, and 2 kept with
//! different text, which it reports as collisions. Collapsed, the listing is
//! a row that counts what loaded and a row for the collisions, so the header
//! and logo stay on a 120x40 and an 80x24 screen; Ctrl+O lists every skill and
//! collision.

use super::{super::*, Goldens};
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
/// `height - 1` rows of the document and the editor below it.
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
    let regular = document[first..].iter().any(|row| row.contains(&version));
    fullscreen && regular && first == 0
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
        let rows = screen(&mut app, width, height);
        assert!(
            rows.iter().any(|row| row
                == " Loaded 31 skills, 4 prompts, 2 extensions, 3 context files · ctrl+o to list"),
            "{rows:#?}"
        );
        assert!(
            rows.iter().any(|row| row
                == " 2 skill names found twice; the first copy is used · ctrl+o for details"),
            "{rows:#?}"
        );
    }
    let mut app = attached(inventory(&DIFFERENT));
    let (actions, _received) = mpsc::channel(4);
    app.key(
        crossterm::event::KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
        &actions,
    );
    goldens.check("startup-listing-02-expanded", &mut app, 120, 40);
    // A tall screen shows the expanded header and the whole listing.
    goldens.check("startup-listing-02-expanded", &mut app, 120, 100);
    goldens.finish("startup-listing-");
}

/// A daemon that still reports the identical copies, as one before this
/// change does, adds nothing but a larger count: the header stays on screen
/// at both sizes.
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
        assert!(
            rows.iter().any(|row| row
                == " 14 skill names found twice; the first copy is used · ctrl+o for details"),
            "{rows:#?}"
        );
    }
}
