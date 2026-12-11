#![cfg(feature = "native")]

use quip_tools::resources::{OmittedDiagnostics, ProjectResources};
use quip_types::{DiagnosticSeverity, ResourceDiagnostic, ResourceScope};
use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};

/// The legacy project directory's template directory, a path another tool
/// writes.
const COMPAT_PROMPTS: &str = ".pi/prompts";

struct Fixture {
    _root: tempfile::TempDir,
    project: PathBuf,
    config: PathBuf,
    pi: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let config = root.path().join("quip home");
        let pi = root.path().join("pi agent");
        let project = root.path().join("project 🦀");
        for dir in [&config, &pi, &project] {
            fs::create_dir_all(dir).unwrap();
        }
        Self {
            _root: root,
            project,
            config,
            pi,
        }
    }

    fn load(&self, cwd: &Path, extra: &[PathBuf]) -> ProjectResources {
        ProjectResources::load(cwd, &self.config, Some(&self.pi), extra).unwrap()
    }
}

fn put(path: PathBuf, contents: &str) -> PathBuf {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, contents).unwrap();
    path
}

#[test]
fn global_and_ancestor_instructions_are_ordered_and_do_not_include_templates() {
    let f = Fixture::new();
    let pi = put(f.pi.join("CLAUDE.md"), "pi instructions");
    let quip = put(f.config.join("AGENTS.md"), "quip instructions");
    let project = put(
        f.project.join("AGENTS.override.md"),
        "\u{feff}specific instructions",
    );
    put(f.project.join("AGENTS.md"), "loses override");
    put(f.project.join("CLAUDE.md"), "loses agents");
    let sub = f.project.join("one & two");
    let child = put(sub.join("CLAUDE.md"), "working directory instructions");
    put(
        sub.join(".quip/prompts/a.md"),
        "never injected template body",
    );
    let resources = f.load(&sub, &[]);
    let inventory = resources.manifest();
    assert!(
        inventory
            .instructions
            .ends_with(&[pi, quip, project, child].map(|p| p.to_str().unwrap().to_owned()))
    );
    let prompt = resources.instruction_prompt();
    assert!(prompt.find("pi instructions").unwrap() < prompt.find("quip instructions").unwrap());
    assert!(
        prompt.find("specific instructions").unwrap()
            < prompt.find("working directory instructions").unwrap()
    );
    assert!(prompt.contains("one &amp; two"));
    for excluded in [
        "never injected template body",
        "loses override",
        "loses agents",
        "\u{feff}",
    ] {
        assert!(!prompt.contains(excluded));
    }
    assert_eq!(
        resources.expand("/a").unwrap().as_deref(),
        Some("never injected template body")
    );
    assert_eq!(f.load(&f.project, &[]).expand("/a").unwrap(), None);
}

#[test]
fn project_templates_precede_global_templates_and_cli_paths_fill_missing_names() {
    let f = Fixture::new();
    let extras = f.project.join("other prompts");
    let winner = put(
        f.project.join(".quip/prompts/review.md"),
        "---\r\ndescription: Code review\r\nargument-hint: '[file]'\r\n---\r\nReview $1: ${@:2}!",
    );
    for loser in [
        f.project.join(".pi/prompts/review.md"),
        f.config.join("prompts/review.md"),
        f.pi.join("prompts/review.md"),
        extras.join("review.md"),
    ] {
        put(loser, "wrong body");
    }
    let global = put(f.pi.join("prompts/global.md"), "global body");
    put(f.config.join("prompts/nested/missing.md"), "nested");
    put(f.config.join("prompts/.hidden.md"), "hidden");
    put(f.config.join("prompts/ignored.md"), "ignored");
    put(f.config.join("prompts/.fdignore"), "ignored.md\n");
    put(
        extras.join(".named.md"),
        "explicit directory includes dotfiles",
    );
    let explicit = put(f.project.join("one file.md"), "explicit file");
    symlink(&global, f.project.join(".pi/prompts/link.md")).unwrap();
    let resources = f.load(&f.project, &[PathBuf::from("other prompts"), explicit]);
    let inventory = resources.manifest();
    let info = inventory
        .templates
        .iter()
        .find(|template| template.name == "review")
        .unwrap();
    assert_eq!(info.path, winner.to_str().unwrap());
    assert_eq!(info.description, "Code review");
    assert_eq!(info.argument_hint.as_deref(), Some("[file]"));
    assert_eq!(
        resources
            .expand("/review\u{feff}\"a 🦀\" b '$1'")
            .unwrap()
            .as_deref(),
        Some("Review a 🦀: b $1!")
    );
    assert_eq!(
        resources.expand("/link").unwrap().as_deref(),
        Some("global body")
    );
    assert_eq!(
        resources.expand("/.named").unwrap().as_deref(),
        Some("explicit directory includes dotfiles")
    );
    for command in [
        "/missing",
        "/.hidden",
        "/ignored",
        "/missing command",
        "plain",
        "/ review",
    ] {
        assert!(resources.expand(command).unwrap().is_none());
    }
    assert!(inventory.templates.iter().any(|t| t.name == "one file"));
    assert_eq!(
        inventory
            .diagnostics
            .iter()
            .filter(|d| d.contains("/review already loaded"))
            .count(),
        4
    );
    // Each skipped copy is a structured collision naming the copy that loaded.
    let collisions: Vec<_> = inventory
        .prompt_diagnostics
        .iter()
        .filter_map(|diagnostic| diagnostic.collision.as_ref())
        .collect();
    assert_eq!(collisions.len(), 4);
    for collision in collisions {
        assert_eq!(collision.name, "review");
        assert_eq!(collision.winner_path, winner.to_str().unwrap());
    }
    let review = inventory
        .prompt_diagnostics
        .iter()
        .find(|diagnostic| diagnostic.collision.is_some())
        .unwrap();
    assert_eq!(review.message, "name \"/review\" collision");
    assert_eq!(review.severity, DiagnosticSeverity::Warning);
    assert_eq!(
        review.path.as_deref(),
        Some(
            f.project
                .join(COMPAT_PROMPTS)
                .join("review.md")
                .to_str()
                .unwrap()
        )
    );
    assert!(inventory.context_diagnostics.is_empty());
    let scope = |name: &str| {
        inventory
            .templates
            .iter()
            .find(|template| template.name == name)
            .unwrap()
            .scope
    };
    for (name, expected) in [
        ("review", ResourceScope::Project),
        ("link", ResourceScope::Project),
        ("global", ResourceScope::User),
        (".named", ResourceScope::User),
        ("one file", ResourceScope::User),
    ] {
        assert_eq!(scope(name), Some(expected), "{name}");
    }
}

#[test]
fn a_prompt_path_inside_the_project_prompts_is_a_user_template() {
    // Discovery skips dotfiles in .quip/prompts, so this template comes
    // only from the global prompt_paths.
    let f = Fixture::new();
    let hidden = put(f.project.join(".quip/prompts/.hidden.md"), "hidden body");
    put(f.project.join(".quip/prompts/shown.md"), "shown body");
    let inventory = f.load(&f.project, &[hidden]).manifest();
    let scopes: Vec<_> = inventory
        .templates
        .iter()
        .map(|template| (template.name.as_str(), template.scope))
        .collect();
    assert_eq!(
        scopes,
        [
            (".hidden", Some(ResourceScope::User)),
            ("shown", Some(ResourceScope::Project)),
        ]
    );
}

#[test]
fn nested_linked_worktree_shadows_only_the_matching_main_context() {
    let f = Fixture::new();
    let root_file = put(f.project.join("AGENTS.md"), "main body");
    let nested = f.project.join("worktrees/feature");
    let sub = nested.join("src");
    fs::create_dir_all(&sub).unwrap();
    let gitdir = f.project.join(".git/worktrees/feature");
    put(gitdir.join("HEAD"), "ref: refs/heads/feature");
    put(gitdir.join("commondir"), "../..");
    put(nested.join(".git"), "gitdir: ../../.git/worktrees/feature");
    let wt_file = put(nested.join("AGENTS.md"), "feature body");
    let resources = f.load(&sub, &[]);
    assert!(
        !resources
            .manifest()
            .instructions
            .contains(&root_file.display().to_string())
    );
    assert!(
        resources
            .manifest()
            .instructions
            .contains(&wt_file.display().to_string())
    );
    fs::remove_file(&wt_file).unwrap();
    symlink(&root_file, &wt_file).unwrap();
    let resources = f.load(&sub, &[]);
    assert_eq!(
        resources.instruction_prompt().matches("main body").count(),
        1
    );
    assert!(
        resources
            .manifest()
            .instructions
            .contains(&wt_file.display().to_string())
    );

    fs::remove_file(&wt_file).unwrap();
    put(nested.join("CLAUDE.md"), "other precedence layer");
    let both = f.load(&sub, &[]).instruction_prompt();
    assert!(both.contains("main body") && both.contains("other precedence layer"));
}

#[test]
fn bad_resources_report_paths_and_leave_other_templates_usable() {
    let f = Fixture::new();
    put(
        f.project.join(".quip/prompts/bad.md"),
        "---\ndescription: [}}broken token private-marker\n---\nbody",
    );
    put(
        f.project.join(".quip/prompts/large.md"),
        &"x".repeat(256 * 1024 + 1),
    );
    put(f.project.join(".quip/prompts/good.md"), "ok");
    put(f.project.join("AGENTS.md"), "contains\0invalid");
    let nonexistent = f.project.join("missing prompts");
    let resources = f.load(&f.project, &[nonexistent]);
    let inventory = resources.manifest();
    assert_eq!(resources.expand("/good").unwrap().as_deref(), Some("ok"));
    assert_eq!(inventory.templates.len(), 1);
    for fragment in ["bad.md", "large.md", "missing prompts", "AGENTS.md"] {
        assert!(inventory.diagnostics.iter().any(|d| d.contains(fragment)));
    }
    // The same warnings, split by origin, with their paths apart.
    let paths = |list: &[ResourceDiagnostic]| -> Vec<String> {
        list.iter()
            .map(|diagnostic| {
                assert_eq!(diagnostic.severity, DiagnosticSeverity::Warning);
                assert!(diagnostic.collision.is_none());
                let path = diagnostic.path.clone().unwrap();
                assert!(!diagnostic.message.contains(&path));
                path
            })
            .collect()
    };
    let mut prompts = paths(&inventory.prompt_diagnostics);
    prompts.sort();
    assert_eq!(
        prompts,
        [
            f.project.join(".quip/prompts/bad.md"),
            f.project.join(".quip/prompts/large.md"),
            f.project.join("missing prompts"),
        ]
        .map(|path| path.to_string_lossy().into_owned())
    );
    // A case-insensitive file system reads the file again as AGENTS.MD.
    let context = paths(&inventory.context_diagnostics);
    assert!(!context.is_empty());
    for path in &context {
        assert!(
            path.eq_ignore_ascii_case(&f.project.join("AGENTS.md").to_string_lossy()),
            "{path}"
        );
    }
    assert_eq!(inventory.diagnostics.len(), prompts.len() + context.len());
    assert_eq!(
        resources.omitted_diagnostics(),
        OmittedDiagnostics::default()
    );
    assert!(
        !inventory
            .diagnostics
            .iter()
            .any(|d| d.contains("private-marker"))
    );
}

#[test]
fn instruction_budget_counts_json_escapes_and_preserves_other_sources() {
    let f = Fixture::new();
    put(f.config.join("AGENTS.md"), &"\u{0001}".repeat(30_000));
    put(f.project.join("AGENTS.md"), "local instruction");
    let resources = f.load(&f.project, &[]);
    assert!(resources.instruction_prompt().contains("local instruction"));
    assert!(!resources.instruction_prompt().contains('\u{0001}'));
    assert!(
        resources
            .manifest()
            .diagnostics
            .iter()
            .any(|message| message.contains("quip home/AGENTS.md")
                && message.contains("combined byte limit"))
    );
}

#[test]
fn prompt_and_context_warnings_share_one_limit_and_count_the_rest() {
    let f = Fixture::new();
    // Context files are read first, so their warnings come first.
    put(f.config.join("AGENTS.override.md"), "invalid\0context");
    put(f.project.join("AGENTS.override.md"), "invalid\0context");
    for index in 0..70 {
        put(
            f.project.join(format!(".quip/prompts/bad-{index:02}.md")),
            "---\ndescription: [}}\n---\nbody",
        );
    }
    let resources = f.load(&f.project, &[]);
    let inventory = resources.manifest();
    assert_eq!(inventory.context_diagnostics.len(), 2);
    assert_eq!(inventory.prompt_diagnostics.len(), 62);
    assert_eq!(inventory.diagnostics.len(), 64);
    assert_eq!(
        resources.omitted_diagnostics(),
        OmittedDiagnostics {
            prompt: 8,
            context: 0
        }
    );
}
