#![cfg(feature = "skills")]
//! The user and project skill roots: their order, their collection rules and
//! ignore files, and the project roots' share of the discovery limits.

use quip_tools::skills::{
    DiscoveryLimits, Invocation, SkillCatalog, SkillCollision, SkillPaths, SkillSettings,
    SkillSource, body, discover, invocation_text,
};
// The legacy project directory, a path another tool writes. In the home
// directory it holds the compatible agent directory.
use quip_types::compat::{HOME_AGENT_DIR, PROJECT_DIR as COMPAT_PROJECT};
use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};
use tempfile::TempDir;

const PROJECT_LIMIT: &str = "project skill limit reached; later project skills were not loaded";
/// A home with Quip's config directory and the compatible agent directory in it,
/// and a Git repository whose `packages/app` is the chat's working directory.
struct Roots {
    _directory: TempDir,
    base: PathBuf,
    home: PathBuf,
    config: PathBuf,
    legacy: PathBuf,
    repo: PathBuf,
    cwd: PathBuf,
}

impl Roots {
    fn new() -> Self {
        let directory = tempfile::Builder::new()
            .prefix("quip skill roots ")
            .tempdir()
            .unwrap();
        // Canonical, so paths compare equal whichever way they are reached.
        let base = fs::canonicalize(directory.path()).unwrap();
        let home = base.join("home");
        let repo = base.join("repo");
        let cwd = repo.join("packages/app");
        fs::create_dir_all(&cwd).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&home).unwrap();
        Self {
            _directory: directory,
            config: home.join(".quip"),
            legacy: home.join(HOME_AGENT_DIR),
            base,
            home,
            repo,
            cwd,
        }
    }

    fn paths(&self) -> SkillPaths {
        SkillPaths::from_home(&self.home).with_session(
            &self.cwd,
            &self.config,
            Some(self.legacy.clone()),
        )
    }

    fn catalog(&self, settings: &SkillSettings) -> SkillCatalog {
        discover(&self.paths(), settings, &DiscoveryLimits::default()).unwrap()
    }

    /// Writes `path` with frontmatter naming `name` and describing it.
    fn skill(&self, path: impl AsRef<Path>, name: &str) -> PathBuf {
        let path = path.as_ref().to_owned();
        write(
            &path,
            &format!("---\nname: {name}\ndescription: The {name} skill\n---\n# {name}\n"),
        );
        path
    }

    /// Writes `path` as another skill named `name`, whose text differs from
    /// what [`skill`](Self::skill) writes, so it is a collision rather than
    /// a copy.
    fn rival(&self, path: impl AsRef<Path>, name: &str) -> PathBuf {
        let path = path.as_ref().to_owned();
        write(
            &path,
            &format!("---\nname: {name}\ndescription: Another {name} skill\n---\n# {name}\n"),
        );
        path
    }
}

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn names(catalog: &SkillCatalog) -> Vec<&str> {
    catalog
        .skills
        .iter()
        .map(|skill| skill.name.as_str())
        .collect()
}

fn kind(source: &SkillSource) -> &'static str {
    match source {
        SkillSource::Additional => "additional",
        SkillSource::Codex => "codex",
        SkillSource::Claude => "claude",
        SkillSource::ClaudePlugin { .. } => "plugin",
        SkillSource::User { .. } => "user",
        SkillSource::Project { .. } => "project",
        SkillSource::Builtin => "builtin",
    }
}

#[test]
fn user_roots_come_before_codex_and_claude_and_project_roots_come_last() {
    let roots = Roots::new();
    let quip = roots.skill(roots.config.join("skills/quip/SKILL.md"), "quip-user");
    roots.skill(roots.legacy.join("skills/legacy/SKILL.md"), "legacy-user");
    roots.skill(
        roots.home.join(".agents/skills/agents/SKILL.md"),
        "agents-user",
    );
    let codex = roots.skill(roots.home.join(".codex/skills/codex/SKILL.md"), "codex");
    roots.skill(roots.home.join(".claude/skills/claude/SKILL.md"), "claude");
    roots.skill(roots.cwd.join(".quip/skills/a/SKILL.md"), "quip-project");
    roots.skill(
        roots.cwd.join(COMPAT_PROJECT).join("skills/b/SKILL.md"),
        "legacy-project",
    );
    roots.skill(roots.cwd.join(".agents/skills/c/SKILL.md"), "near");
    roots.skill(
        roots.repo.join("packages/.agents/skills/d/SKILL.md"),
        "middle",
    );
    roots.skill(roots.repo.join(".agents/skills/e/SKILL.md"), "far");
    // Until a folder is trusted, a project cannot shadow a user's skill,
    // and a later user root cannot shadow an earlier one.
    let shadowed = roots.rival(roots.repo.join(".agents/skills/codex/SKILL.md"), "codex");
    let duplicate = roots.rival(roots.home.join(".agents/skills/dup/SKILL.md"), "quip-user");

    let catalog = roots.catalog(&SkillSettings::default());
    assert_eq!(
        names(&catalog),
        [
            "quip-user",
            "legacy-user",
            "agents-user",
            "codex",
            "claude",
            "quip-project",
            "legacy-project",
            "near",
            "middle",
            "far",
        ]
    );
    let kinds: Vec<_> = catalog
        .skills
        .iter()
        .map(|skill| kind(&skill.source))
        .collect();
    assert_eq!(
        kinds,
        [
            "user", "user", "user", "codex", "claude", "project", "project", "project", "project",
            "project",
        ]
    );
    let source_roots: Vec<_> = catalog
        .skills
        .iter()
        .filter_map(|skill| match &skill.source {
            SkillSource::User { root } | SkillSource::Project { root } => Some(root.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        source_roots,
        [
            roots.config.join("skills"),
            roots.legacy.join("skills"),
            roots.home.join(".agents/skills"),
            roots.cwd.join(".quip/skills"),
            roots.cwd.join(COMPAT_PROJECT).join("skills"),
            roots.cwd.join(".agents/skills"),
            roots.repo.join("packages/.agents/skills"),
            roots.repo.join(".agents/skills"),
        ]
    );
    let collisions: Vec<_> = catalog
        .diagnostics
        .iter()
        .map(|diagnostic| (diagnostic.path.clone(), diagnostic.collision.clone()))
        .collect();
    assert_eq!(
        collisions,
        [
            (
                duplicate,
                Some(SkillCollision {
                    name: "quip-user".into(),
                    winner: quip,
                })
            ),
            (
                shadowed,
                Some(SkillCollision {
                    name: "codex".into(),
                    winner: codex,
                })
            ),
        ]
    );
}

/// Each skill's name and source kind.
fn listed(catalog: &SkillCatalog) -> Vec<(&str, &'static str)> {
    catalog
        .skills
        .iter()
        .map(|skill| (skill.name.as_str(), kind(&skill.source)))
        .collect()
}

/// Each collision's skipped copy and the copy that kept the name.
fn collisions(catalog: &SkillCatalog) -> Vec<(PathBuf, PathBuf)> {
    catalog
        .diagnostics
        .iter()
        .map(|diagnostic| {
            let collision = diagnostic.collision.as_ref().unwrap_or_else(|| {
                panic!("expected only collisions, got {:?}", catalog.diagnostics)
            });
            (diagnostic.path.clone(), collision.winner.clone())
        })
        .collect()
}

#[test]
fn a_trusted_folders_project_roots_come_before_every_other_root() {
    let roots = Roots::new();
    let additional = roots.base.join("additional");
    let builtin = roots.base.join("builtin");
    roots.skill(additional.join("extra/SKILL.md"), "extra");
    let extra_far = roots.skill(additional.join("far/SKILL.md"), "far");
    let user_edit = roots.skill(roots.home.join(".agents/skills/edit/SKILL.md"), "edit");
    // The other copies of `edit` and `far` are the same skill; `review`'s
    // differ.
    let codex_review = roots.rival(roots.home.join(".codex/skills/review/SKILL.md"), "review");
    roots.skill(roots.home.join(".claude/skills/claude/SKILL.md"), "claude");
    let project_review = roots.skill(roots.cwd.join(".quip/skills/review/SKILL.md"), "review");
    let project_edit = roots.skill(roots.cwd.join(".agents/skills/edit/SKILL.md"), "edit");
    let project_far = roots.skill(roots.repo.join(".agents/skills/far/SKILL.md"), "far");
    roots.skill(builtin.join("shipped/SKILL.md"), "shipped");
    roots.skill(builtin.join("edit/SKILL.md"), "edit");
    let settings = SkillSettings {
        additional_dirs: vec![additional],
        ..SkillSettings::default()
    };
    let catalog = |paths: SkillPaths, settings: &SkillSettings| {
        discover(
            &paths.with_builtin(&builtin),
            settings,
            &DiscoveryLimits::default(),
        )
        .unwrap()
    };

    // Until the folder is trusted its project skills come after the user's,
    // and each copy a project holds of a name taken earlier is skipped and
    // reported, even when it is the same skill.
    let untrusted = catalog(roots.paths(), &settings);
    assert_eq!(
        listed(&untrusted),
        [
            ("extra", "additional"),
            ("far", "additional"),
            ("edit", "user"),
            ("review", "codex"),
            ("claude", "claude"),
            ("shipped", "builtin"),
        ]
    );
    assert_eq!(
        collisions(&untrusted),
        [
            (project_review.clone(), codex_review.clone()),
            (project_edit.clone(), user_edit),
            (project_far.clone(), extra_far),
        ]
    );

    // A trusted folder's project roots come first, in their own order, and
    // every other root keeps its place behind them. A copy they replace is
    // reported when it differs, and passed over when it is the same skill;
    // a built-in skill of a project skill's name is still replaced without
    // a warning.
    let trusted = catalog(roots.paths().with_project_first(true), &settings);
    assert_eq!(
        listed(&trusted),
        [
            ("review", "project"),
            ("edit", "project"),
            ("far", "project"),
            ("extra", "additional"),
            ("claude", "claude"),
            ("shipped", "builtin"),
        ]
    );
    assert_eq!(collisions(&trusted), [(codex_review, project_review)]);
    // Which copy loads never depends on the comparison: each name keeps the
    // first copy found, the project's.
    for (name, path) in [("edit", &project_edit), ("far", &project_far)] {
        let skill = trusted.skills.iter().find(|skill| skill.name == name);
        assert_eq!(
            skill.map(|skill| skill.origin()),
            Some(path.as_path()),
            "{name}"
        );
    }

    // With the project roots off the order is the same either way.
    let no_project = SkillSettings {
        project: false,
        ..settings.clone()
    };
    assert_eq!(
        names(&catalog(
            roots.paths().with_project_first(true),
            &no_project
        )),
        names(&catalog(roots.paths(), &no_project)),
    );
}

/// Two project roots' copies of one skill, two that differ, and a user skill
/// with a copy in the project. In a folder no trust decision trusts, the
/// project's copy of the user skill is reported even though it is the same
/// skill, since trusting the folder would let it replace the user's. The
/// same copy in two project roots passes over either way, since trust never
/// changes which of them loads, while the differing ones are reported either
/// way. In a trusted folder the user's copy passes over too. Either way the
/// first copy found loads, and the built-in skills keep their place.
#[test]
fn an_untrusted_folders_project_copy_of_another_roots_skill_is_reported() {
    let roots = Roots::new();
    let builtin = roots.base.join("builtin");
    roots.skill(builtin.join("shipped/SKILL.md"), "shipped");
    let near = roots.skill(roots.cwd.join(".agents/skills/fmt/SKILL.md"), "fmt");
    roots.skill(roots.repo.join(".agents/skills/fmt/SKILL.md"), "fmt");
    let lint = roots.skill(roots.cwd.join(".agents/skills/lint/SKILL.md"), "lint");
    let rival = roots.rival(roots.repo.join(".agents/skills/lint/SKILL.md"), "lint");
    let user = roots.skill(roots.home.join(".agents/skills/notes/SKILL.md"), "notes");
    let project = roots.skill(roots.cwd.join(".quip/skills/notes/SKILL.md"), "notes");
    let catalog = |paths: SkillPaths| {
        discover(
            &paths.with_builtin(&builtin),
            &SkillSettings::default(),
            &DiscoveryLimits::default(),
        )
        .unwrap()
    };
    let origin = |catalog: &SkillCatalog, name: &str| {
        let skill = catalog.skills.iter().find(|skill| skill.name == name);
        skill.map(|skill| skill.origin().to_owned())
    };

    let untrusted = catalog(roots.paths());
    assert_eq!(
        listed(&untrusted),
        [
            ("notes", "user"),
            ("fmt", "project"),
            ("lint", "project"),
            ("shipped", "builtin")
        ]
    );
    assert_eq!(
        collisions(&untrusted),
        [
            (project.clone(), user.clone()),
            (rival.clone(), lint.clone())
        ]
    );
    assert_eq!(origin(&untrusted, "notes"), Some(user));

    let trusted = catalog(roots.paths().with_project_first(true));
    assert_eq!(
        listed(&trusted),
        [
            ("notes", "project"),
            ("fmt", "project"),
            ("lint", "project"),
            ("shipped", "builtin")
        ]
    );
    assert_eq!(collisions(&trusted), [(rival, lint.clone())]);
    assert_eq!(origin(&trusted, "notes"), Some(project));
    for catalog in [&untrusted, &trusted] {
        assert_eq!(origin(catalog, "fmt"), Some(near.clone()));
        assert_eq!(origin(catalog, "lint"), Some(lint.clone()));
    }
}

#[test]
fn the_ancestor_walk_stops_at_the_git_root_and_otherwise_reaches_the_filesystem_root() {
    let roots = Roots::new();
    roots.skill(roots.repo.join(".agents/skills/inside/SKILL.md"), "inside");
    roots.skill(
        roots.base.join(".agents/skills/outside/SKILL.md"),
        "outside",
    );
    // An ancestor whose `.agents` is a file is passed over, as `existsSync`
    // passes over it.
    write(&roots.repo.join("packages/.agents"), "not a directory");
    let settings = SkillSettings::default();
    let catalog = roots.catalog(&settings);
    assert_eq!(names(&catalog), ["inside"]);
    assert!(catalog.diagnostics.is_empty(), "{:?}", catalog.diagnostics);

    // A worktree's `.git` file is a Git root too.
    fs::remove_dir(roots.repo.join(".git")).unwrap();
    fs::write(roots.repo.join(".git"), "gitdir: /elsewhere\n").unwrap();
    assert_eq!(names(&roots.catalog(&settings)), ["inside"]);

    // Outside a repository every ancestor is searched.
    fs::remove_file(roots.repo.join(".git")).unwrap();
    assert_eq!(names(&roots.catalog(&settings)), ["inside", "outside"]);

    // A `.git` in the working directory itself searches only there.
    fs::create_dir(roots.cwd.join(".git")).unwrap();
    roots.skill(roots.cwd.join(".agents/skills/here/SKILL.md"), "here");
    assert_eq!(names(&roots.catalog(&settings)), ["here"]);
}

#[test]
fn a_user_root_is_never_a_project_root() {
    let mut roots = Roots::new();
    // The chat runs in the home directory, and the compatible agent directory is
    // the working directory's legacy project directory.
    roots.cwd = roots.home.clone();
    roots.legacy = roots.home.join(COMPAT_PROJECT);
    fs::create_dir(roots.home.join(".git")).unwrap();
    roots.skill(roots.home.join(".agents/skills/agents/SKILL.md"), "agents");
    roots.skill(roots.config.join("skills/quip/SKILL.md"), "quip");
    roots.skill(roots.legacy.join("skills/legacy/SKILL.md"), "legacy");
    let all = roots.catalog(&SkillSettings::default());
    assert_eq!(names(&all), ["quip", "legacy", "agents"]);
    assert!(
        all.skills
            .iter()
            .all(|skill| matches!(skill.source, SkillSource::User { .. }))
    );
    assert!(all.diagnostics.is_empty(), "{:?}", all.diagnostics);
    // Turning project roots off keeps them, and turning user roots off
    // does not bring them back as project skills.
    let user_only = SkillSettings {
        project: false,
        ..SkillSettings::default()
    };
    assert_eq!(
        names(&roots.catalog(&user_only)),
        ["quip", "legacy", "agents"]
    );
    let project_only = SkillSettings {
        user: false,
        ..SkillSettings::default()
    };
    assert!(roots.catalog(&project_only).skills.is_empty());

    // A project root that leads to a user root by a symbolic link is the
    // user's too.
    let roots = Roots::new();
    roots.skill(roots.home.join(".agents/skills/agents/SKILL.md"), "agents");
    fs::create_dir_all(roots.cwd.join(".agents")).unwrap();
    symlink(
        roots.home.join(".agents/skills"),
        roots.cwd.join(".agents/skills"),
    )
    .unwrap();
    let catalog = roots.catalog(&project_only);
    assert!(catalog.skills.is_empty() && catalog.diagnostics.is_empty());
    let catalog = roots.catalog(&SkillSettings::default());
    assert_eq!(names(&catalog), ["agents"]);
    assert!(matches!(catalog.skills[0].source, SkillSource::User { .. }));
}

#[test]
fn user_and_project_settings_turn_their_roots_off() {
    let roots = Roots::new();
    roots.skill(roots.home.join(".agents/skills/agents/SKILL.md"), "agents");
    roots.skill(roots.home.join(".codex/skills/codex/SKILL.md"), "codex");
    roots.skill(roots.cwd.join(".agents/skills/local/SKILL.md"), "local");
    let catalog = |user, project| {
        let settings = SkillSettings {
            user,
            project,
            ..SkillSettings::default()
        };
        names(&roots.catalog(&settings))
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert_eq!(catalog(true, true), ["agents", "codex", "local"]);
    assert_eq!(catalog(false, true), ["codex", "local"]);
    assert_eq!(catalog(true, false), ["agents", "codex"]);
    assert_eq!(catalog(false, false), ["codex"]);
    // Paths without a session have user roots in the home directory only,
    // and no project roots.
    let catalog = discover(
        &SkillPaths::from_home(&roots.home),
        &SkillSettings::default(),
        &DiscoveryLimits::default(),
    )
    .unwrap();
    assert_eq!(names(&catalog), ["agents", "codex"]);
}

// The skills and the warning are the ones the reference agent 1.8.0's
// `collectSkillEntries` and `loadSkills` give for the same trees under Node,
// except that it names the root file after its own directory.
#[test]
fn direct_roots_follow_their_collection_rules() {
    let roots = Roots::new();
    let direct_root = roots.config.join("skills");
    let described = "---\ndescription: Described here\n---\nRoot file body\n";
    // A direct root: Markdown files directly in the root are skills when they
    // have a description, named after their directory unless they say.
    let root_file = direct_root.join("root-file.md");
    write(&root_file, described);
    roots.skill(direct_root.join("named.md"), "named");
    write(
        &direct_root.join("no-description.md"),
        "---\nname: quiet\n---\nbody\n",
    );
    write(&direct_root.join("no-frontmatter.md"), "# Notes\n");
    write(
        &direct_root.join("bad-yaml.md"),
        "---\ndescription: [\n---\n",
    );
    write(&direct_root.join("notes.txt"), described);
    // Nested Markdown is not collected in a direct root, a `SKILL.md` is.
    write(&direct_root.join("nested/deep.md"), described);
    roots.skill(direct_root.join("nested/inner/SKILL.md"), "inner");
    // A directory with a `SKILL.md` is one skill, with nothing below it.
    roots.skill(direct_root.join("whole/SKILL.md"), "whole");
    roots.skill(direct_root.join("whole/extra.md"), "extra");
    roots.skill(direct_root.join("whole/sub/SKILL.md"), "below-whole");
    // Hidden entries and `node_modules` are skipped; `target` is not.
    roots.skill(direct_root.join(".hidden/SKILL.md"), "hidden");
    roots.skill(direct_root.join("node_modules/dep/SKILL.md"), "dependency");
    roots.skill(direct_root.join("target/built/SKILL.md"), "built");
    // A broken link is passed over.
    symlink(direct_root.join("missing"), direct_root.join("broken")).unwrap();
    // A declared skill without a description is still reported.
    let undescribed = direct_root.join("undescribed/SKILL.md");
    write(&undescribed, "---\nname: undescribed\n---\nbody\n");

    // `agents` mode: Markdown files below the root, not in it.
    let agents = roots.home.join(".agents/skills");
    write(&agents.join("top.md"), described);
    let nested = agents.join("group/nested.md");
    write(&nested, described);
    write(&agents.join("group/plain.md"), "plain\n");

    let catalog = roots.catalog(&SkillSettings::default());
    assert_eq!(
        names(&catalog),
        ["named", "inner", "skills", "built", "whole", "group"]
    );
    let origins: Vec<_> = catalog.skills.iter().map(|skill| skill.origin()).collect();
    assert_eq!(origins[2], root_file);
    assert_eq!(origins[5], nested);
    assert_eq!(
        catalog
            .diagnostics
            .iter()
            .map(|diagnostic| (diagnostic.path.as_path(), diagnostic.message.as_str()))
            .collect::<Vec<_>>(),
        [(undescribed.as_path(), "skill description is missing")]
    );

    // A skill file of either kind sends its block, which names the file
    // and its directory.
    let loaded = catalog.load("group", Invocation::User).unwrap();
    let text = invocation_text(
        &loaded.skill.name,
        loaded.skill.origin(),
        loaded.skill.origin().parent().unwrap(),
        &body(&loaded.markdown),
        "",
    )
    .unwrap();
    assert_eq!(
        text,
        format!(
            "<skill name=\"group\" location=\"{}\">\nReferences are relative to {}.\n\nRoot file body\n</skill>",
            nested.display(),
            agents.join("group").display()
        )
    );
}

// The reference agent 1.8.0's `collectSkillEntries` and `loadSkills` give the
// same names, in the same order, for the compatible agent directory's root under
// Node.
#[test]
fn a_skill_without_a_name_is_named_after_the_directory_it_was_found_in() {
    let roots = Roots::new();
    let elsewhere = roots.base.join("elsewhere");
    let described = "---\ndescription: Described here\n---\nbody\n";
    let direct_root = roots.legacy.join("skills");
    fs::create_dir_all(&direct_root).unwrap();
    // A linked skill directory, a linked root file and a linked `SKILL.md`
    // are named as the links name them, not as their targets do.
    write(&elsewhere.join("realname/SKILL.md"), described);
    symlink(elsewhere.join("realname"), direct_root.join("linkname")).unwrap();
    write(&elsewhere.join("dir/x.md"), described);
    symlink(elsewhere.join("dir/x.md"), direct_root.join("linked.md")).unwrap();
    let target = elsewhere.join("file-target/SKILL.md");
    write(&target, described);
    fs::create_dir_all(direct_root.join("file-link")).unwrap();
    symlink(&target, direct_root.join("file-link/SKILL.md")).unwrap();
    // The other roots name such a skill the same way.
    let claude = roots.home.join(".claude/skills");
    fs::create_dir_all(&claude).unwrap();
    write(&elsewhere.join("claude-real/SKILL.md"), described);
    symlink(elsewhere.join("claude-real"), claude.join("alias")).unwrap();

    let catalog = roots.catalog(&SkillSettings::default());
    assert_eq!(
        names(&catalog),
        ["file-link", "skills", "linkname", "alias"]
    );
    assert!(catalog.diagnostics.is_empty(), "{:?}", catalog.diagnostics);
    let linked = &catalog.skills[2];
    assert_eq!(linked.origin(), direct_root.join("linkname/SKILL.md"));
    assert_eq!(linked.path, elsewhere.join("realname/SKILL.md"));
    // `/skill:linkname` finds it, and reads the target's text.
    let loaded = catalog.load("linkname", Invocation::User).unwrap();
    assert_eq!(body(&loaded.markdown), "body");
}

// The reference agent 1.8.0's `collectSkillEntries` and `loadSkills` give the
// same three skills for this tree under Node.
#[test]
fn ignore_files_hide_skills_as_the_reference_reads_them() {
    let roots = Roots::new();
    let root = roots.cwd.join(".agents/skills");
    write(&root.join(".gitignore"), "hidden/\n*.draft.md\n# comment\n");
    write(
        &root.join(".ignore"),
        "!keep.draft.md\nmasked/SKILL.md\nUPPER/\n",
    );
    write(&root.join(".fdignore"), "secret\n");
    roots.skill(root.join("hidden/x/SKILL.md"), "hidden");
    roots.skill(root.join("team/notes.draft.md"), "draft");
    roots.skill(root.join("team/keep.draft.md"), "kept-draft");
    roots.skill(root.join("secret/SKILL.md"), "secret");
    roots.skill(root.join("upper/SKILL.md"), "upper");
    // An ignored `SKILL.md` leaves its directory an ordinary one.
    roots.skill(root.join("masked/SKILL.md"), "masked");
    roots.skill(root.join("masked/inner/SKILL.md"), "masked-inner");
    // A nested file's rules are prefixed with its directory, so they hold
    // only below it.
    write(&root.join("team/.gitignore"), "local.md\n");
    roots.skill(root.join("team/local.md"), "team-local");
    roots.skill(root.join("other/local.md"), "other-local");

    let catalog = roots.catalog(&SkillSettings::default());
    assert_eq!(
        names(&catalog),
        ["masked-inner", "other-local", "kept-draft"]
    );
    assert!(catalog.diagnostics.is_empty(), "{:?}", catalog.diagnostics);
}

// The reference agent 1.8.0's `collectSkillEntries` and `loadSkills` find
// only `deeper-kept` for this tree under Node.
#[test]
fn rules_that_hide_their_own_directory_hide_everything_in_it() {
    let roots = Roots::new();
    let root = roots.cwd.join(".agents/skills");
    // The `ignore` package tests a path's parent directories first, so a nested
    // `/`, which becomes the directory's own path, hides all of it, a
    // `SKILL.md` that a later rule re-includes too.
    roots.skill(root.join("slash-sub/x/SKILL.md"), "slash-sub-x");
    write(&root.join("slash-sub/.gitignore"), "/\n");
    roots.skill(root.join("slash-self/SKILL.md"), "slash-self");
    write(&root.join("slash-self/.gitignore"), "/\n!SKILL.md\n");
    roots.skill(root.join("deeper/slash/y/SKILL.md"), "deeper-slash-y");
    write(&root.join("deeper/slash/.gitignore"), "/\n");
    roots.skill(root.join("deeper/kept/SKILL.md"), "deeper-kept");
    // At the top, the pattern names a directory anywhere, as in Git.
    roots.skill(root.join("zlater/slash-sub/q/SKILL.md"), "zlater-q");
    let catalog = roots.catalog(&SkillSettings::default());
    assert_eq!(names(&catalog), ["deeper-kept"]);
    assert!(catalog.diagnostics.is_empty(), "{:?}", catalog.diagnostics);
}

// The reference agent 1.8.0's `collectSkillEntries` and `loadSkills` find
// `team-a` with no diagnostic for this tree under Node.
#[test]
fn an_ignore_file_that_cannot_be_read_is_passed_over() {
    use std::os::unix::fs::PermissionsExt;
    let roots = Roots::new();
    let root = roots.home.join(".agents/skills");
    roots.skill(root.join("team/a/SKILL.md"), "team-a");
    let ignore = root.join("team/.gitignore");
    write(&ignore, "a/\n");
    fs::set_permissions(&ignore, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&ignore).is_ok() {
        // Permissions do not stop this user, such as root, from reading it.
        return;
    }
    let catalog = roots.catalog(&SkillSettings::default());
    assert_eq!(names(&catalog), ["team-a"]);
    assert!(catalog.diagnostics.is_empty(), "{:?}", catalog.diagnostics);
}

// The reference agent 1.8.0's `collectSkillEntries` and `loadSkills` find
// only `zz` here, with no diagnostic, under Node.
#[test]
fn links_and_directories_that_cannot_be_followed_are_passed_over_without_a_warning() {
    use std::os::unix::fs::PermissionsExt;
    let roots = Roots::new();
    let root = roots.legacy.join("skills");
    fs::create_dir_all(&root).unwrap();
    // A link to itself, and a link into it.
    symlink("loop", root.join("loop")).unwrap();
    symlink("loop", root.join("into-loop")).unwrap();
    // A directory that cannot be listed, and one that can be listed but
    // not searched.
    roots.skill(root.join("locked/inner/SKILL.md"), "locked-inner");
    roots.skill(root.join("unsearchable/x/SKILL.md"), "unsearchable-x");
    roots.skill(root.join("zz/SKILL.md"), "zz");
    // A root that is a link to itself.
    fs::create_dir_all(roots.home.join(".agents")).unwrap();
    symlink("skills", roots.home.join(".agents/skills")).unwrap();
    let mode = |path: &str, mode| {
        fs::set_permissions(root.join(path), fs::Permissions::from_mode(mode)).unwrap();
    };
    mode("locked", 0o000);
    mode("unsearchable", 0o444);
    // Permissions do not stop some users, such as root.
    let enforced = fs::read_dir(root.join("locked")).is_err();
    let catalog = roots.catalog(&SkillSettings::default());
    mode("locked", 0o755);
    mode("unsearchable", 0o755);
    if enforced {
        assert_eq!(names(&catalog), ["zz"]);
    } else {
        assert_eq!(names(&catalog), ["locked-inner", "unsearchable-x", "zz"]);
    }
    assert!(catalog.diagnostics.is_empty(), "{:?}", catalog.diagnostics);
}

#[test]
fn an_oversized_ignore_file_leaves_its_directory_out_with_a_warning() {
    let roots = Roots::new();
    let root = roots.cwd.join(".agents/skills");
    roots.skill(root.join("open/SKILL.md"), "open");
    let ignore = root.join("big/.gitignore");
    write(&ignore, &"pattern\n".repeat(10_000));
    roots.skill(root.join("big/inside/SKILL.md"), "inside");
    let catalog = roots.catalog(&SkillSettings::default());
    assert_eq!(names(&catalog), ["open"]);
    assert_eq!(catalog.diagnostics.len(), 1);
    assert_eq!(catalog.diagnostics[0].path, ignore);
    assert_eq!(
        catalog.diagnostics[0].message,
        "skill ignore file exceeds its byte limit"
    );
}

#[test]
fn project_roots_stop_at_a_quarter_of_the_limits_and_leave_global_skills_loaded() {
    let roots = Roots::new();
    for index in 0..3 {
        roots.skill(
            roots
                .home
                .join(format!(".codex/skills/global-{index}/SKILL.md")),
            &format!("global-{index}"),
        );
    }
    let project = roots.cwd.join(".agents/skills");
    for index in 0..300 {
        roots.skill(
            project.join(format!("skill-{index:03}/SKILL.md")),
            &format!("project-{index:03}"),
        );
    }
    let catalog = roots.catalog(&SkillSettings::default());
    let global = catalog
        .skills
        .iter()
        .filter(|skill| skill.source == SkillSource::Codex)
        .count();
    let projects: Vec<_> = catalog
        .skills
        .iter()
        .filter(|skill| matches!(skill.source, SkillSource::Project { .. }))
        .map(|skill| skill.name.as_str())
        .collect();
    assert_eq!(global, 3);
    assert_eq!(projects.len(), 128);
    assert_eq!(projects.first(), Some(&"project-000"));
    assert_eq!(projects.last(), Some(&"project-127"));
    assert_eq!(catalog.diagnostics.len(), 1);
    assert_eq!(
        catalog.diagnostics[0].path,
        project.join("skill-128/SKILL.md")
    );
    assert_eq!(catalog.diagnostics[0].message, PROJECT_LIMIT);

    // The other limits are shared the same way: a project tree of more
    // directories than its quarter stops only the project roots.
    let limits = DiscoveryLimits {
        max_directories: 40,
        ..DiscoveryLimits::default()
    };
    let catalog = discover(&roots.paths(), &SkillSettings::default(), &limits).unwrap();
    assert_eq!(
        catalog
            .skills
            .iter()
            .filter(|skill| skill.source == SkillSource::Codex)
            .count(),
        3
    );
    assert!(
        catalog
            .skills
            .iter()
            .filter(|skill| matches!(skill.source, SkillSource::Project { .. }))
            .count()
            < 10
    );
    assert_eq!(catalog.diagnostics.last().unwrap().message, PROJECT_LIMIT);
}

#[test]
fn a_trusted_folders_project_roots_keep_to_their_quarter_of_the_limits() {
    let roots = Roots::new();
    for index in 0..3 {
        roots.skill(
            roots
                .home
                .join(format!(".codex/skills/global-{index}/SKILL.md")),
            &format!("global-{index}"),
        );
    }
    let project = roots.cwd.join(".agents/skills");
    for index in 0..300 {
        roots.skill(
            project.join(format!("skill-{index:03}/SKILL.md")),
            &format!("project-{index:03}"),
        );
    }
    let paths = roots.paths().with_project_first(true);
    let catalog = discover(
        &paths,
        &SkillSettings::default(),
        &DiscoveryLimits::default(),
    )
    .unwrap();
    // The project skills come first, stop at their quarter, and the global
    // skills searched after them still load.
    let names = names(&catalog);
    assert_eq!(names.len(), 131);
    assert_eq!(names[0], "project-000");
    assert_eq!(names[127], "project-127");
    assert_eq!(names[128..], ["global-0", "global-1", "global-2"]);
    assert_eq!(catalog.diagnostics.len(), 1);
    assert_eq!(
        catalog.diagnostics[0].path,
        project.join("skill-128/SKILL.md")
    );
    assert_eq!(catalog.diagnostics[0].message, PROJECT_LIMIT);

    // A project tree of more directories than its quarter stops only the
    // project roots there too.
    let limits = DiscoveryLimits {
        max_directories: 40,
        ..DiscoveryLimits::default()
    };
    let catalog = discover(&paths, &SkillSettings::default(), &limits).unwrap();
    assert_eq!(
        catalog
            .skills
            .iter()
            .filter(|skill| skill.source == SkillSource::Codex)
            .count(),
        3
    );
    assert!(matches!(
        catalog.skills[0].source,
        SkillSource::Project { .. }
    ));
    assert_eq!(catalog.diagnostics.last().unwrap().message, PROJECT_LIMIT);
}

/// The limits a turn discovers with: the model's skill index takes at most
/// 64 KiB.
fn turn_limits() -> DiscoveryLimits {
    DiscoveryLimits {
        max_index_bytes: 64 * 1024,
        ..DiscoveryLimits::default()
    }
}

/// Each diagnostic's path and message.
fn warnings(catalog: &SkillCatalog) -> Vec<(PathBuf, &str)> {
    catalog
        .diagnostics
        .iter()
        .map(|diagnostic| (diagnostic.path.clone(), diagnostic.message.as_str()))
        .collect()
}

#[test]
fn a_project_skill_too_large_for_the_index_stops_only_the_project_roots() {
    let roots = Roots::new();
    let builtin = roots.base.join("builtin");
    roots.skill(roots.home.join(".agents/skills/edit/SKILL.md"), "edit");
    roots.skill(roots.home.join(".codex/skills/review/SKILL.md"), "review");
    roots.skill(builtin.join("shipped/SKILL.md"), "shipped");
    let big = roots.cwd.join(".agents/skills/big/SKILL.md");
    write(
        &big,
        &format!(
            "---\nname: big\ndescription: {}\n---\n# big\n",
            "x".repeat(70 * 1024)
        ),
    );
    roots.skill(roots.cwd.join(".agents/skills/later/SKILL.md"), "later");
    let paths = roots.paths().with_builtin(&builtin);
    let global = [
        ("edit", "user"),
        ("review", "codex"),
        ("shipped", "builtin"),
    ];

    // An unreviewed project's skill that the index has no room for stops
    // the project roots, and the built-in skills after them still load.
    let untrusted = discover(&paths, &SkillSettings::default(), &turn_limits()).unwrap();
    assert_eq!(listed(&untrusted), global);
    assert_eq!(
        warnings(&untrusted),
        [(big.clone(), "skill metadata index byte limit reached")]
    );

    // A trusted folder's project skills may take a quarter of the index, so
    // the skill finds no room in that quarter, and every root after them
    // still loads.
    let trusted = discover(
        &paths.with_project_first(true),
        &SkillSettings::default(),
        &turn_limits(),
    )
    .unwrap();
    assert_eq!(listed(&trusted), global);
    assert_eq!(warnings(&trusted), [(big, PROJECT_LIMIT)]);
}

#[test]
fn a_trusted_folders_project_skills_take_at_most_a_quarter_of_the_index() {
    let roots = Roots::new();
    let builtin = roots.base.join("builtin");
    roots.skill(roots.home.join(".codex/skills/review/SKILL.md"), "review");
    roots.skill(builtin.join("shipped/SKILL.md"), "shipped");
    let project = roots.cwd.join(".agents/skills");
    let description = "d".repeat(500);
    for index in 0..128 {
        write(
            &project.join(format!("s{index:03}/SKILL.md")),
            &format!("---\nname: p{index:03}\ndescription: {description}\n---\n"),
        );
    }
    let catalog = discover(
        &roots
            .paths()
            .with_builtin(&builtin)
            .with_project_first(true),
        &SkillSettings::default(),
        &turn_limits(),
    )
    .unwrap();
    let loaded = catalog
        .skills
        .iter()
        .take_while(|skill| matches!(skill.source, SkillSource::Project { .. }))
        .count();
    assert!(loaded > 1, "{loaded} project skills loaded");
    // Every project skill's entry has the same size here.
    let entry = serde_json::to_vec(&catalog.skills[0]).unwrap().len();
    // Each entry and the comma before every entry but the first.
    let index_bytes = loaded * (entry + 1) - 1;
    assert!(index_bytes <= 16 * 1024, "{index_bytes} index bytes");
    // The next project skill would not have fitted in the quarter.
    assert!(
        index_bytes + 1 + entry > 16 * 1024,
        "{index_bytes} index bytes"
    );
    assert_eq!(
        listed(&catalog)[loaded..],
        [("review", "codex"), ("shipped", "builtin")]
    );
    assert_eq!(
        warnings(&catalog),
        [(
            project.join(format!("s{loaded:03}/SKILL.md")),
            PROJECT_LIMIT
        )]
    );
}

#[test]
fn other_skills_filling_the_index_never_crowd_out_the_built_in_skills() {
    let roots = Roots::new();
    let builtin = roots.base.join("builtin");
    roots.skill(roots.home.join(".codex/skills/review/SKILL.md"), "review");
    // Larger than a project skill's entry, so the room a project skill
    // leaves short of the limit cannot hold it.
    write(
        &builtin.join("shipped/SKILL.md"),
        &format!(
            "---\nname: shipped\ndescription: {}\n---\n",
            "b".repeat(1000)
        ),
    );
    let project = roots.cwd.join(".agents/skills");
    let description = "d".repeat(500);
    for index in 0..200 {
        write(
            &project.join(format!("s{index:03}/SKILL.md")),
            &format!("---\nname: p{index:03}\ndescription: {description}\n---\n"),
        );
    }
    let index_bytes = |catalog: &SkillCatalog| serde_json::to_vec(&catalog.skills).unwrap().len();
    let paths = roots.paths().with_builtin(&builtin);

    // An unreviewed folder's project skills, about twice what the index
    // holds, take what is left of it after the global skills, short of the
    // built-in skill's entry, which still loads.
    let untrusted = discover(&paths, &SkillSettings::default(), &turn_limits()).unwrap();
    let listed_untrusted = listed(&untrusted);
    assert_eq!(listed_untrusted[0], ("review", "codex"));
    assert_eq!(listed_untrusted.last(), Some(&("shipped", "builtin")));
    let loaded = listed_untrusted.len() - 2;
    assert!(
        (50..200).contains(&loaded),
        "{loaded} project skills loaded"
    );
    assert!(index_bytes(&untrusted) <= 64 * 1024);
    assert_eq!(
        warnings(&untrusted),
        [(
            project.join(format!("s{loaded:03}/SKILL.md")),
            "skill metadata index byte limit reached"
        )]
    );

    // Extra paths searched first that fill the index do not either.
    let settings = SkillSettings {
        additional_dirs: vec![project.clone()],
        project: false,
        ..SkillSettings::default()
    };
    let extra = discover(&paths, &settings, &turn_limits()).unwrap();
    let listed_extra = listed(&extra);
    assert_eq!(listed_extra.last(), Some(&("shipped", "builtin")));
    assert!(!listed_extra.contains(&("review", "codex")));
    assert!(index_bytes(&extra) <= 64 * 1024);

    // Nor do they take the built-in skills' place in the skill count.
    let limits = DiscoveryLimits {
        max_skills: 10,
        ..turn_limits()
    };
    let counted = discover(&paths, &settings, &limits).unwrap();
    let listed_counted = listed(&counted);
    assert_eq!(listed_counted.len(), 10);
    assert_eq!(listed_counted.last(), Some(&("shipped", "builtin")));
}

#[test]
fn a_root_after_a_trusted_folders_project_roots_loads_what_they_left_out() {
    let roots = Roots::new();
    let project = roots.cwd.join(".agents/skills");
    for index in 0..200 {
        roots.skill(
            project.join(format!("s{index:03}/SKILL.md")),
            &format!("p{index:03}"),
        );
    }
    // An extra path that is also a project root loads every skill in it,
    // whichever comes first.
    let settings = SkillSettings {
        additional_dirs: vec![project.clone()],
        ..SkillSettings::default()
    };
    let untrusted = roots.catalog(&settings);
    assert_eq!(untrusted.skills.len(), 200);
    assert!(
        untrusted.diagnostics.is_empty(),
        "{:?}",
        untrusted.diagnostics
    );
    let trusted = discover(
        &roots.paths().with_project_first(true),
        &settings,
        &DiscoveryLimits::default(),
    )
    .unwrap();
    assert_eq!(names(&trusted), names(&untrusted));
    assert!(
        trusted.skills[..128]
            .iter()
            .all(|skill| matches!(skill.source, SkillSource::Project { .. }))
    );
    assert!(
        trusted.skills[128..]
            .iter()
            .all(|skill| skill.source == SkillSource::Additional)
    );
    assert_eq!(
        warnings(&trusted),
        [(project.join("s128/SKILL.md"), PROJECT_LIMIT)]
    );
}

#[test]
fn a_global_skill_linked_from_past_a_trusted_folders_quarter_still_loads() {
    // The first project skill past the quarter is a Codex skill's file, or
    // its directory, through a symbolic link. The project roots leave it
    // out, and the Codex root still loads it.
    for linked_directory in [false, true] {
        let roots = Roots::new();
        let project = roots.cwd.join(".agents/skills");
        for index in 0..128 {
            roots.skill(
                project.join(format!("s{index:03}/SKILL.md")),
                &format!("p{index:03}"),
            );
        }
        let review = roots.skill(
            roots.home.join(".codex/skills/zz-review/SKILL.md"),
            "zz-review",
        );
        let link = project.join("zz-link/SKILL.md");
        if linked_directory {
            symlink(review.parent().unwrap(), link.parent().unwrap()).unwrap();
        } else {
            fs::create_dir_all(link.parent().unwrap()).unwrap();
            symlink(&review, &link).unwrap();
        }
        let untrusted = roots.catalog(&SkillSettings::default());
        assert_eq!(untrusted.skills[0].name, "zz-review");
        assert_eq!(untrusted.skills.len(), 129);
        let trusted = discover(
            &roots.paths().with_project_first(true),
            &SkillSettings::default(),
            &DiscoveryLimits::default(),
        )
        .unwrap();
        assert_eq!(
            trusted.skills.len(),
            129,
            "linked directory: {linked_directory}"
        );
        assert_eq!(trusted.skills[128].name, "zz-review");
        assert_eq!(trusted.skills[128].source, SkillSource::Codex);
        assert_eq!(warnings(&trusted), [(link, PROJECT_LIMIT)]);
    }
}

#[test]
fn only_a_skill_that_would_load_reaches_a_skill_limit() {
    let roots = Roots::new();
    let project = roots.cwd.join(".agents/skills");
    for index in 0..128 {
        roots.skill(
            project.join(format!("s{index:03}/SKILL.md")),
            &format!("p{index:03}"),
        );
    }
    let settings = SkillSettings {
        disabled_skills: vec!["off".to_owned()],
        ..SkillSettings::default()
    };
    let catalog = roots.catalog(&settings);
    assert_eq!(catalog.skills.len(), 128);
    assert!(catalog.diagnostics.is_empty(), "{:?}", catalog.diagnostics);
    // A file that is not a skill, a disabled skill and a duplicate name
    // load nothing, so the project roots' share is not what stops them.
    write(&project.join("zz-notes/README.md"), "# Notes\n");
    roots.skill(project.join("zz-disabled/SKILL.md"), "off");
    let duplicate = roots.rival(project.join("zz-dup/SKILL.md"), "p000");
    let collision = Some(SkillCollision {
        name: "p000".into(),
        winner: project.join("s000/SKILL.md"),
    });
    let catalog = roots.catalog(&settings);
    assert_eq!(catalog.skills.len(), 128);
    let diagnostics: Vec<_> = catalog
        .diagnostics
        .iter()
        .map(|diagnostic| (diagnostic.path.clone(), diagnostic.collision.clone()))
        .collect();
    assert_eq!(diagnostics, [(duplicate.clone(), collision.clone())]);
    // A skill that would load is the one the limit reports.
    let extra = roots.skill(project.join("zz-extra/SKILL.md"), "extra");
    let catalog = roots.catalog(&settings);
    assert_eq!(catalog.skills.len(), 128);
    let diagnostics: Vec<_> = catalog
        .diagnostics
        .iter()
        .map(|diagnostic| {
            (
                diagnostic.path.clone(),
                diagnostic.message.as_str(),
                diagnostic.collision.clone(),
            )
        })
        .collect();
    assert_eq!(
        diagnostics,
        [
            (
                duplicate,
                "duplicate skill name; the earlier source takes precedence",
                collision
            ),
            (extra, PROJECT_LIMIT, None),
        ]
    );

    // The same holds for the global skill limit.
    let roots = Roots::new();
    let codex = roots.home.join(".codex/skills");
    roots.skill(codex.join("a/SKILL.md"), "a");
    roots.skill(codex.join("b/SKILL.md"), "b");
    let duplicate = roots.rival(codex.join("c/SKILL.md"), "a");
    let limits = DiscoveryLimits {
        max_skills: 2,
        ..DiscoveryLimits::default()
    };
    let catalog = discover(&roots.paths(), &SkillSettings::default(), &limits).unwrap();
    assert_eq!(names(&catalog), ["a", "b"]);
    assert_eq!(catalog.diagnostics.len(), 1);
    assert_eq!(catalog.diagnostics[0].path, duplicate);
    assert!(catalog.diagnostics[0].collision.is_some());
    let extra = roots.skill(codex.join("d/SKILL.md"), "d");
    let catalog = discover(&roots.paths(), &SkillSettings::default(), &limits).unwrap();
    assert_eq!(names(&catalog), ["a", "b"]);
    assert_eq!(catalog.diagnostics.len(), 2);
    assert_eq!(catalog.diagnostics[1].path, extra);
    assert_eq!(catalog.diagnostics[1].message, "skill count limit reached");
}

#[test]
fn the_prompt_index_names_only_the_kind_of_a_user_or_project_root() {
    let roots = Roots::new();
    roots.skill(roots.home.join(".agents/skills/agents/SKILL.md"), "agents");
    roots.skill(roots.cwd.join(".agents/skills/local/SKILL.md"), "local");
    let catalog = roots.catalog(&SkillSettings::default());
    let prompt = catalog.prompt_index().unwrap();
    let index: serde_json::Value =
        serde_json::from_str(prompt.rsplit_once("\n\n").unwrap().1).unwrap();
    assert_eq!(index[0]["source"], serde_json::json!({"kind": "user"}));
    assert_eq!(index[1]["source"], serde_json::json!({"kind": "project"}));
    // The roots' paths are not in it, only each skill's own file.
    assert!(!prompt.contains(&format!(
        "\"{}\"",
        roots.cwd.join(".agents/skills").display()
    )));
}

#[test]
fn session_paths_must_be_absolute() {
    let roots = Roots::new();
    let relative =
        SkillPaths::from_home(&roots.home).with_session("relative/cwd", &roots.config, None);
    assert!(
        discover(
            &relative,
            &SkillSettings::default(),
            &DiscoveryLimits::default()
        )
        .is_err()
    );
    let relative = SkillPaths::from_home(&roots.home).with_session(
        &roots.cwd,
        &roots.config,
        Some(PathBuf::from("relative/legacy")),
    );
    assert!(
        discover(
            &relative,
            &SkillSettings::default(),
            &DiscoveryLimits::default()
        )
        .is_err()
    );
}

/// The high-risk classifier in `quip-types` counts a write as an instruction
/// channel where discovery would load the file as a skill, by the same
/// roots and collection rules.
#[test]
fn the_risk_classifier_flags_the_markdown_discovery_loads() {
    let roots = Roots::new();
    let candidates = [
        // Directly in a direct root, any Markdown file; deeper, `SKILL.md`.
        roots.cwd.join(".quip/skills/direct.md"),
        roots.cwd.join(".quip/skills/nested/SKILL.md"),
        roots.cwd.join(".quip/skills/notes/deeper.md"),
        roots.cwd.join(COMPAT_PROJECT).join("skills/legacy.md"),
        roots
            .cwd
            .join(COMPAT_PROJECT)
            .join("skills/notes/deeper.md"),
        roots.config.join("skills/user.md"),
        roots.legacy.join("skills/compatible.md"),
        // Below an `.agents/skills` root, any Markdown file in a directory,
        // but not one directly in the root.
        roots.cwd.join(".agents/skills/top.md"),
        roots.cwd.join(".agents/skills/group/grouped.md"),
        roots.repo.join(".agents/skills/group/sub/deeper.md"),
        roots.repo.join("packages/.agents/skills/team/middle.md"),
        roots.home.join(".agents/skills/mine/own.md"),
        // Hidden files and directories, and `node_modules`, are skipped.
        roots.cwd.join(".quip/skills/.draft.md"),
        roots.cwd.join(".agents/skills/.cache/hidden.md"),
        roots
            .cwd
            .join(".agents/skills/node_modules/pkg/vendored.md"),
    ];
    for (index, path) in candidates.iter().enumerate() {
        roots.skill(path, &format!("skill-{index}"));
    }
    let catalog = roots.catalog(&SkillSettings::default());
    assert!(catalog.diagnostics.is_empty(), "{:?}", catalog.diagnostics);
    let loaded: Vec<&Path> = catalog.skills.iter().map(|skill| skill.origin()).collect();
    for path in &candidates {
        let text = path.to_str().unwrap();
        assert_eq!(
            quip_types::untrusted::risk::instruction_path(text),
            loaded.contains(&path.as_path()),
            "{text}"
        );
    }
    assert_eq!(loaded.len(), 9, "{loaded:#?}");
}
