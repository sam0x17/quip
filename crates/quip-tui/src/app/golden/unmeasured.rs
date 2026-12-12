//! Startup on an unmeasured host, the owner's case: the daemon runs the
//! conservative 262,144-token context, the capacity banner offers `/probe`,
//! and the collapsed startup listing has skill warnings. The banner takes
//! two rows at 80 columns and the terminal adds no transcript notice of the
//! same ceiling, so the whole logo stays on an 80x24 screen, in fullscreen
//! and in regular mode.

use super::{
    super::{
        tests::{chat_model_update, conservative, model_state},
        *,
    },
    Goldens,
    compact::screen_text,
};
use crate::{app::render::Clock, palette::TestPalette};
use quip_types::{
    CapacityStatus, CapacitySummary, DiagnosticSeverity, EngineBackend, MemoryMode,
    ResourceCollision, ResourceDiagnostic, ResourceInventory, ResourceScope, SkillInfo,
};

const HOME: &str = "/work/fixture/home";
const PROJECT: &str = "/work/fixture/project";
const SIZES: [(u16, u16); 2] = [(80, 24), (120, 40)];
const SKILLS: [&str; 8] = [
    "changelog",
    "code-review",
    "debugging",
    "docs-style",
    "migrations",
    "release",
    "rust-async",
    "sql-tuning",
];

/// Eight skills from `~/.codex/skills`, two of them kept with different
/// text in `~/.claude/skills`, and one there without a description.
fn inventory() -> ResourceInventory {
    let path = |root: &str, name: &str| format!("{HOME}/.{root}/skills/{name}/SKILL.md");
    let skills = SKILLS
        .iter()
        .map(|name| SkillInfo {
            name: (*name).into(),
            description: format!("The {name} skill"),
            path: path("codex", name),
            scope: ResourceScope::User,
            package: None,
            model_invocable: true,
        })
        .collect();
    let mut skill_diagnostics: Vec<ResourceDiagnostic> = ["docs-style", "release"]
        .iter()
        .map(|name| ResourceDiagnostic {
            severity: DiagnosticSeverity::Warning,
            path: Some(path("claude", name)),
            message: format!("name \"{name}\" collision"),
            collision: Some(ResourceCollision {
                name: (*name).into(),
                winner_path: path("codex", name),
                loser_path: path("claude", name),
            }),
        })
        .collect();
    skill_diagnostics.push(ResourceDiagnostic {
        severity: DiagnosticSeverity::Warning,
        path: Some(path("claude", "notes")),
        message: "description is missing".into(),
        collision: None,
    });
    ResourceInventory {
        instructions: vec![
            format!("{HOME}/.quip/AGENTS.md"),
            format!("{PROJECT}/AGENTS.md"),
        ],
        skills,
        skill_diagnostics,
        ..Default::default()
    }
}

/// The daemon's capacity on an unmeasured Mac with 128 GiB.
fn unmeasured() -> CapacityStatus {
    CapacityStatus {
        backend: EngineBackend::Omlx,
        current: Some(CapacitySummary {
            context_tokens: 262_144,
            instances: 1,
            automatic: true,
            measured_at: None,
            reason: "conservative automatic limit; not measured on this host".into(),
            memory: vec![MemoryMode::Resident],
        }),
        run: None,
        work: None,
        health: None,
        auto_probe: Default::default(),
    }
}

/// A fullscreen terminal started on an empty chat in the project, with the
/// updates the worker sends after it attaches: the chat's limits, its
/// resources and the daemon's capacity.
fn started() -> App {
    let session_id = SessionId::new();
    let branch_id = BranchId::new();
    let mut app = App {
        fullscreen: true,
        launch_cwd: PROJECT.into(),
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
    let mut state = model_state(&app);
    conservative(&mut state);
    chat_model_update(&mut app, &state, None);
    app.update(Update::Resources {
        session_id,
        inventory: inventory(),
    });
    app.update(Update::Capacity {
        status: Ok(Box::new(unmeasured())),
        generation: Some("0193a0b0-0000-7000-8000-00000000000a".into()),
        requested: false,
    });
    app
}

/// Whether every row of the logo is on the screen. The logo takes the
/// header's first five rows when wide and its second and third when
/// compact. In fullscreen the screen must show them as the document's own
/// rows; in regular mode, where the terminal shows the last `height - 1`
/// rows of the document and the dock, none of them may be above that.
fn whole_logo_on_screen(app: &mut App, width: u16, height: u16) -> bool {
    let logo = if width >= 96 { 0..5 } else { 1..3 };
    let shown: Vec<String> = screen_text(app, width, height)
        .iter()
        .map(|row| row.trim_end().to_owned())
        .collect();
    app.fullscreen = false;
    let document: Vec<String> = app
        .inline_document(width, height)
        .iter()
        .map(|row| row.to_string().trim_end().to_owned())
        .collect();
    app.fullscreen = true;
    let fullscreen = shown[logo.clone()] == document[logo.clone()];
    let first = document.len().saturating_sub(usize::from(height) - 1);
    fullscreen && first <= logo.start
}

/// The banner is on screen, the transcript holds no notice of the ceiling,
/// and the whole logo stays above the listing and its skill warnings.
#[test]
fn an_unmeasured_host_keeps_the_logo_on_screen_at_startup() {
    let _palette = TestPalette::Dark.install();
    let mut goldens = Goldens::new();
    for (width, height) in SIZES {
        let mut app = started();
        assert!(app.probe.banner.is_some());
        assert!(app.transcript.is_empty());
        goldens.check("unmeasured-startup-01-banner", &mut app, width, height);
        assert!(
            whole_logo_on_screen(&mut app, width, height),
            "{width}x{height}: {:#?}",
            screen_text(&mut app, width, height)
        );
        let rows = screen_text(&mut app, width, height);
        assert!(
            rows.iter()
                .any(|row| row.starts_with(" Capacity not measured: ")),
            "{rows:#?}"
        );
        assert!(
            rows.iter().any(|row| row.starts_with(
                " 1 problem loading skills · 2 skills have differing copies; first copies used"
            )),
            "{rows:#?}"
        );
    }
    goldens.finish("unmeasured-startup-");
}
