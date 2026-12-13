#![cfg(feature = "native")]

use quip_tools::resources::{MAX_SYSTEM_FILE_BYTES, OmittedDiagnostics, ProjectResources};
use quip_types::{DiagnosticSeverity, ResourceDiagnostic, ResourceScope, compat};
use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};

struct Fixture {
    _root: tempfile::TempDir,
    project: PathBuf,
    config: PathBuf,
    agent: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let config = root.path().join("quip home");
        let agent = root.path().join("compatible agent");
        let project = root.path().join("project 🦀");
        for dir in [&config, &agent, &project] {
            fs::create_dir_all(dir).unwrap();
        }
        Self {
            _root: root,
            project,
            config,
            agent,
        }
    }

    fn load(&self, cwd: &Path, extra: &[PathBuf]) -> ProjectResources {
        ProjectResources::load(cwd, &self.config, Some(&self.agent), extra).unwrap()
    }
}

fn put(path: PathBuf, contents: &str) -> PathBuf {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, contents).unwrap();
    path
}

#[test]
fn session_labels_affect_locations_only_and_keep_template_identity() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let f = Fixture::new();
    // APFS requires valid UTF-8 names. Also exercise a raw byte on Linux.
    let agent = f.agent.join(if cfg!(target_os = "linux") {
        OsStr::from_bytes(b"private-\xff")
    } else {
        OsStr::new("private-root")
    });
    let prompts = agent.join("prompts");
    fs::create_dir_all(&prompts).unwrap();
    let body = format!("Leave {} in the document.", f.agent.display());
    fs::write(agent.join("AGENTS.md"), &body).unwrap();
    fs::write(prompts.join("review.md"), &body).unwrap();
    let extra = f.config.join("other");
    fs::create_dir_all(&extra).unwrap();
    fs::write(extra.join("review.md"), &body).unwrap();
    let resources = ProjectResources::load_labeled(
        &f.project,
        &f.config,
        Some(&agent),
        &[extra],
        quip_tools::ResourceLabels::new(Some(&f.agent), None, None, Some(&agent)),
    )
    .unwrap();
    for prompt in [
        resources.instruction_prompt(),
        resources.escaped_instruction_prompt(),
    ] {
        assert!(prompt.contains("path=\"quip-resource://agent/AGENTS.md\""));
        assert!(prompt.contains(&body));
    }
    let inventory = resources.manifest();
    assert!(inventory.diagnostics.is_empty(), "{inventory:?}");
    assert_eq!(
        inventory.templates[0].path,
        "quip-resource://agent/prompts/review.md"
    );
    assert_eq!(resources.expand("/review").unwrap(), Some(body));
}

#[test]
fn global_and_ancestor_instructions_are_ordered_and_do_not_include_templates() {
    let f = Fixture::new();
    let agent = put(f.agent.join("CLAUDE.md"), "agent instructions");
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
            .ends_with(&[agent, quip, project, child].map(|p| p.to_str().unwrap().to_owned()))
    );
    let prompt = resources.instruction_prompt();
    assert!(prompt.find("agent instructions").unwrap() < prompt.find("quip instructions").unwrap());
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
        f.project
            .join(compat::PROJECT_DIR)
            .join("prompts/review.md"),
        f.config.join("prompts/review.md"),
        f.agent.join("prompts/review.md"),
        extras.join("review.md"),
    ] {
        put(loser, "wrong body");
    }
    let global = put(f.agent.join("prompts/global.md"), "global body");
    put(f.config.join("prompts/nested/missing.md"), "nested");
    put(f.config.join("prompts/.hidden.md"), "hidden");
    put(f.config.join("prompts/ignored.md"), "ignored");
    put(f.config.join("prompts/.fdignore"), "ignored.md\n");
    put(
        extras.join(".named.md"),
        "explicit directory includes dotfiles",
    );
    let explicit = put(f.project.join("one file.md"), "explicit file");
    symlink(
        &global,
        f.project.join(compat::PROJECT_DIR).join("prompts/link.md"),
    )
    .unwrap();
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
                .join(compat::PROJECT_DIR)
                .join("prompts")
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

/// A template found again under another root, as the same file through a
/// link or as a byte-for-byte copy, is not a collision; one whose text
/// differs, even at the same length, still is.
#[test]
fn identical_copies_of_a_template_are_not_collisions() {
    let f = Fixture::new();
    let project = f.project.join(".quip/prompts");
    let global = f.config.join("prompts");
    let copied = put(project.join("copied.md"), "Review $1.");
    put(global.join("copied.md"), "Review $1.");
    let linked = put(project.join("linked.md"), "Linked body");
    fs::create_dir_all(&global).unwrap();
    symlink(&linked, global.join("linked.md")).unwrap();
    let kept = put(project.join("edited.md"), "Edit the draft.");
    let edited = put(global.join("edited.md"), "Edit the drafT.");
    // A linked prompt directory finds every template in it again.
    let extra = f.project.join("linked prompts");
    symlink(&project, &extra).unwrap();

    let inventory = f.load(&f.project, &[extra]).manifest();
    let loaded: Vec<_> = inventory
        .templates
        .iter()
        .map(|template| (template.name.as_str(), template.path.as_str()))
        .collect();
    assert_eq!(
        loaded,
        [
            ("copied", copied.to_str().unwrap()),
            ("edited", kept.to_str().unwrap()),
            ("linked", linked.to_str().unwrap()),
        ]
    );
    let collisions: Vec<_> = inventory
        .prompt_diagnostics
        .iter()
        .map(|diagnostic| diagnostic.collision.as_ref().map(|c| c.loser_path.as_str()))
        .collect();
    assert_eq!(collisions, [Some(edited.to_str().unwrap())]);
    assert_eq!(inventory.diagnostics.len(), 1);
}

/// A copy that cannot be read, or a link to another file, is still a
/// collision; a link that leads nowhere or loops is passed over without
/// one; and a copy that matches the loaded template after one that differs
/// is not reported.
#[test]
fn template_copies_that_cannot_be_compared_are_still_collisions() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    let project = f.project.join(".quip/prompts");
    let global = f.config.join("prompts");
    let agent = f.agent.join("prompts");
    put(project.join("locked.md"), "Locked body");
    let locked = put(global.join("locked.md"), "Locked body");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    // Someone who can read any file, such as root, sees an ordinary copy.
    let unreadable = fs::read(&locked).is_err();
    put(project.join("linked.md"), "Linked body");
    let other = put(f.project.join("elsewhere/other.md"), "Other body");
    symlink(&other, global.join("linked.md")).unwrap();
    put(project.join("dangling.md"), "Dangling body");
    symlink(f.project.join("missing.md"), global.join("dangling.md")).unwrap();
    put(project.join("loop.md"), "Loop body");
    symlink(global.join("loop.md"), global.join("loop.md")).unwrap();
    put(project.join("third.md"), "Third body");
    let second = put(global.join("third.md"), "Other body");
    put(agent.join("third.md"), "Third body");

    let inventory = f.load(&f.project, &[]).manifest();
    let mut loaded: Vec<_> = inventory
        .templates
        .iter()
        .map(|template| (template.name.as_str(), template.scope))
        .collect();
    loaded.sort();
    assert_eq!(
        loaded,
        [
            ("dangling", Some(ResourceScope::Project)),
            ("linked", Some(ResourceScope::Project)),
            ("locked", Some(ResourceScope::Project)),
            ("loop", Some(ResourceScope::Project)),
            ("third", Some(ResourceScope::Project)),
        ]
    );
    let mut collisions: Vec<_> = inventory
        .prompt_diagnostics
        .iter()
        .map(|diagnostic| {
            let collision = diagnostic.collision.as_ref().expect("only collisions");
            (
                collision.name.as_str(),
                PathBuf::from(&collision.loser_path),
            )
        })
        .collect();
    collisions.sort();
    let mut expected = vec![("linked", global.join("linked.md")), ("third", second)];
    if unreadable {
        expected.insert(1, ("locked", locked.clone()));
    }
    assert_eq!(collisions, expected);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o644)).unwrap();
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

fn listed(resources: &ProjectResources) -> Vec<String> {
    resources.manifest().instructions
}

fn text(path: &Path) -> String {
    path.to_str().unwrap().to_owned()
}

#[test]
fn system_files_use_the_first_global_candidate_and_list_before_project_instructions() {
    let f = Fixture::new();
    let system = put(f.config.join("SYSTEM.md"), "\u{feff}quip system");
    put(f.agent.join("SYSTEM.md"), "agent system loses");
    let append = put(f.agent.join("APPEND_SYSTEM.md"), "agent append");
    let project_append = put(f.project.join(".quip/APPEND_SYSTEM.md"), "project append");
    put(
        f.project.join(compat::PROJECT_DIR).join("APPEND_SYSTEM.md"),
        "agent project append loses",
    );
    let compat_rules = put(f.agent.join("CLAUDE.md"), "agent rules");
    let rules = put(f.project.join("AGENTS.md"), "project rules");
    let resources = f.load(&f.project, &[]);
    assert_eq!(resources.system_prompt(), Some("quip system"));
    assert_eq!(resources.append_prompt(), Some("agent append"));
    // The [Context] order: SYSTEM.md, the global addendum, then the project files.
    assert_eq!(
        listed(&resources),
        [&system, &append, &project_append, &compat_rules, &rules].map(|path| text(path))
    );
    let prompt = resources.instruction_prompt();
    assert!(
        prompt.starts_with(&format!(
            "Project-specific instructions and guidelines:\n\n<project_instructions path=\"{}\">\nproject append\n</project_instructions>\n\n",
            project_append.display()
        )),
        "{prompt}"
    );
    assert!(prompt.find("agent rules").unwrap() < prompt.find("project rules").unwrap());
    for excluded in ["quip system", "agent append", "loses", "\u{feff}"] {
        assert!(!prompt.contains(excluded), "{excluded}");
    }
    assert!(resources.manifest().diagnostics.is_empty());

    // The compatible agent directory supplies a file Quip's config directory lacks.
    fs::remove_file(&system).unwrap();
    fs::remove_file(&project_append).unwrap();
    let resources = f.load(&f.project, &[]);
    assert_eq!(resources.system_prompt(), Some("agent system loses"));
    assert!(
        resources
            .instruction_prompt()
            .contains("agent project append loses")
    );
}

#[test]
fn unusable_system_files_fall_through_to_the_next_candidate_with_diagnostics() {
    let f = Fixture::new();
    let large = put(
        f.config.join("SYSTEM.md"),
        &"x".repeat(MAX_SYSTEM_FILE_BYTES + 1),
    );
    put(
        f.agent.join("SYSTEM.md"),
        &"y".repeat(MAX_SYSTEM_FILE_BYTES),
    );
    let binary = f.config.join("APPEND_SYSTEM.md");
    fs::write(&binary, b"not \xff UTF-8").unwrap();
    put(f.agent.join("APPEND_SYSTEM.md"), "agent append");
    let nul = put(f.project.join(".quip/APPEND_SYSTEM.md"), "nul\0byte");
    put(
        f.project.join(compat::PROJECT_DIR).join("APPEND_SYSTEM.md"),
        "fallback project append",
    );
    let directory = f.project.join(compat::PROJECT_DIR).join("SYSTEM.md");
    fs::create_dir_all(&directory).unwrap();
    let resources = f.load(&f.project, &[]);
    assert_eq!(
        resources.system_prompt(),
        Some("y".repeat(MAX_SYSTEM_FILE_BYTES).as_str())
    );
    assert_eq!(resources.append_prompt(), Some("agent append"));
    assert!(
        resources
            .instruction_prompt()
            .contains("fallback project append")
    );
    let diagnostics = resources.manifest().diagnostics;
    for (path, reason) in [
        (&large, "resource exceeds its byte limit"),
        (&binary, "resource is not valid UTF-8"),
        (&nul, "resource contains NUL"),
    ] {
        assert!(
            diagnostics.contains(&format!("{}: {reason}", path.display())),
            "{diagnostics:?}"
        );
    }
    // `existsSync` finds a directory, so it is reported like a file.
    assert!(
        diagnostics.contains(&format!(
            "{}: a project SYSTEM.md is not used; put project guidance in AGENTS.md or APPEND_SYSTEM.md",
            directory.display()
        )),
        "{diagnostics:?}"
    );
    assert_eq!(diagnostics.len(), 4, "{diagnostics:?}");

    // A dangling link does not exist for `existsSync` either, so it is not reported.
    fs::remove_dir(&directory).unwrap();
    symlink(f.project.join("missing"), &directory).unwrap();
    let diagnostics = f.load(&f.project, &[]).manifest().diagnostics;
    assert!(
        !diagnostics
            .iter()
            .any(|d| d.contains("SYSTEM.md is not used")),
        "{diagnostics:?}"
    );
    assert_eq!(diagnostics.len(), 3, "{diagnostics:?}");
}

#[test]
fn a_project_system_file_is_reported_and_never_used() {
    let f = Fixture::new();
    let quip = put(f.project.join(".quip/SYSTEM.md"), "project quip system");
    let agent = put(
        f.project.join(compat::PROJECT_DIR).join("SYSTEM.md"),
        "project agent system",
    );
    let resources = f.load(&f.project, &[]);
    assert_eq!(resources.system_prompt(), None);
    assert!(listed(&resources).is_empty());
    assert!(!resources.instruction_prompt().contains("project"));
    assert_eq!(
        resources.manifest().diagnostics,
        [&quip, &agent].map(|path| format!(
            "{}: a project SYSTEM.md is not used; put project guidance in AGENTS.md or APPEND_SYSTEM.md",
            path.display()
        ))
    );
}

#[test]
fn blank_system_files_contribute_nothing_but_still_shadow_later_candidates() {
    let f = Fixture::new();
    let system = put(f.config.join("SYSTEM.md"), " \n\t\n");
    put(f.agent.join("SYSTEM.md"), "agent system is shadowed");
    let append = put(f.config.join("APPEND_SYSTEM.md"), "");
    put(f.agent.join("APPEND_SYSTEM.md"), "agent append is shadowed");
    let project_append = put(f.project.join(".quip/APPEND_SYSTEM.md"), "\n");
    put(
        f.project.join(compat::PROJECT_DIR).join("APPEND_SYSTEM.md"),
        "agent project append is shadowed",
    );
    let resources = f.load(&f.project, &[]);
    assert_eq!(resources.system_prompt(), None);
    assert_eq!(resources.append_prompt(), None);
    assert_eq!(resources.instruction_prompt(), "");
    assert_eq!(
        listed(&resources),
        [&system, &append, &project_append].map(|path| text(path))
    );
}

#[test]
fn home_as_the_working_directory_reads_its_quip_files_once_as_global_files() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let home = fs::canonicalize(root.path()).unwrap();
    let config = home.join(".quip");
    let agent = home.join(compat::HOME_AGENT_DIR);
    fs::create_dir_all(&agent).unwrap();
    let system = put(config.join("SYSTEM.md"), "home system");
    let append = put(config.join("APPEND_SYSTEM.md"), "home append");
    // The project's `APPEND_SYSTEM.md` in the legacy project directory is the
    // project file, apart from the agent directory.
    let project_append = put(
        home.join(compat::PROJECT_DIR).join("APPEND_SYSTEM.md"),
        "home project append",
    );
    let resources = ProjectResources::load(&home, &config, Some(&agent), &[]).unwrap();
    assert_eq!(resources.system_prompt(), Some("home system"));
    assert_eq!(resources.append_prompt(), Some("home append"));
    assert_eq!(
        listed(&resources),
        [&system, &append, &project_append].map(|path| text(path))
    );
    let prompt = resources.instruction_prompt();
    assert!(prompt.contains("home project append"));
    assert!(!prompt.contains("home append\n"));
    assert!(resources.manifest().diagnostics.is_empty());

    // The same holds when the agent directory is the legacy project directory.
    let resources =
        ProjectResources::load(&home, &config, Some(&home.join(compat::PROJECT_DIR)), &[]).unwrap();
    assert_eq!(resources.append_prompt(), Some("home append"));
    assert_eq!(resources.instruction_prompt(), "");
    assert_eq!(
        listed(&resources),
        [&system, &append].map(|path| text(path))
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

/// The high-risk classifier in `quip-types` counts a write as an instruction
/// channel where this loader reads the file, alone in its tree, as a prompt
/// template or a system prompt file. The one exception is a project's
/// `.quip/SYSTEM.md`: its path looks like Quip's configuration directory's,
/// whose `SYSTEM.md` replaces the base prompt, so the classifier counts it.
#[test]
fn the_risk_classifier_flags_the_templates_and_system_files_the_loader_reads() {
    let candidates: [(&str, &str); 17] = [
        ("project", ".quip/prompts/review.md"),
        ("project", ".quip/prompts/team/nested.md"),
        ("project", ".quip/prompts/.hidden.md"),
        ("project", ".quip/prompts/notes.txt"),
        ("legacy", "prompts/review.md"),
        ("config", "prompts/review.md"),
        ("agent", "prompts/review.md"),
        ("agent", "prompts/team/nested.md"),
        ("config", "SYSTEM.md"),
        ("agent", "SYSTEM.md"),
        ("config", "APPEND_SYSTEM.md"),
        ("agent", "APPEND_SYSTEM.md"),
        ("project", ".quip/APPEND_SYSTEM.md"),
        ("legacy", "APPEND_SYSTEM.md"),
        ("legacy", "SYSTEM.md"),
        ("project", ".quip/SYSTEM.md"),
        ("project", "docs/SYSTEM.md"),
    ];
    let mut loaded = 0;
    for (root, inside) in candidates {
        let directory = tempfile::tempdir_in("/tmp").unwrap();
        let home = directory.path().join("home");
        let config = home.join(".quip");
        let agent = home.join(compat::HOME_AGENT_DIR);
        let project = directory.path().join("work/app");
        fs::create_dir_all(&project).unwrap();
        let path = match root {
            "project" => project.join(inside),
            "legacy" => project.join(compat::PROJECT_DIR).join(inside),
            "config" => config.join(inside),
            _ => agent.join(inside),
        };
        put(path.clone(), "Review the change.");
        let inventory = ProjectResources::load(&project, &config, Some(&agent), &[])
            .unwrap()
            .manifest();
        let text = text(&path);
        let read = inventory
            .templates
            .iter()
            .any(|template| template.path == text)
            || inventory.instructions.contains(&text);
        loaded += usize::from(read);
        let flagged = quip_types::untrusted::risk::instruction_path(&text);
        let project_system = root == "project" && inside == ".quip/SYSTEM.md";
        assert_eq!(flagged, read || project_system, "{root}: {inside}");
    }
    assert_eq!(loaded, 10);
}
