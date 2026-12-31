#![cfg(feature = "skills")]

#[cfg(feature = "native")]
mod common;

use quip_tools::skills::{
    DiscoveryLimits, Invocation, SkillCatalog, SkillCollision, SkillError, SkillPaths,
    SkillSettings, SkillSource, body, discover, invocation_text,
};
use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
};
use tempfile::TempDir;

struct Fixture {
    directory: TempDir,
    paths: SkillPaths,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::Builder::new()
            .prefix("quip skills ü ")
            .tempdir()
            .unwrap();
        let paths = SkillPaths::from_home(directory.path());
        Self { directory, paths }
    }
    fn root(&self) -> &Path {
        self.directory.path()
    }
    fn skill(&self, directory: &str, name: &str) -> PathBuf {
        self.variant(directory, name, "BODY_ONLY_SENTINEL")
    }
    /// A skill named `name` with `body`, so two copies of a name can differ.
    fn variant(&self, directory: &str, name: &str, body: &str) -> PathBuf {
        self.raw(directory, &format!("---\nname: {name}\ndescription: >\n  Useful editing\n  instructions.\n---\n{body}\n"))
    }
    fn raw(&self, directory: &str, text: &str) -> PathBuf {
        let path = self.root().join(directory).join("SKILL.md");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }
    fn catalog(&self) -> SkillCatalog {
        discover(
            &self.paths,
            &SkillSettings::default(),
            &DiscoveryLimits::default(),
        )
        .unwrap()
    }
    fn plugins(&self, enabled: serde_json::Value) {
        fs::create_dir_all(self.paths.claude.join("plugins")).unwrap();
        fs::write(
            self.paths.claude.join("settings.json"),
            serde_json::to_vec(&serde_json::json!({"enabledPlugins": enabled})).unwrap(),
        )
        .unwrap();
        let data = serde_json::json!({"version": 2, "plugins": {
            "active@example": [{"scope":"user", "installPath": self.root().join("plugin-active")}],
            "absent@example": [{"scope":"user", "installPath": self.root().join("plugin-absent")}],
            "disabled@example": [{"scope":"user", "installPath": self.root().join("plugin-disabled")}],
            "project@example": [{"scope":"project", "installPath": self.root().join("plugin-project")}]
        }});
        fs::write(
            self.paths.claude.join("plugins/installed_plugins.json"),
            serde_json::to_vec(&data).unwrap(),
        )
        .unwrap();
    }
}

#[test]
fn metadata_only_discovery_and_explicit_body_load() {
    let fixture = Fixture::new();
    let path = fixture.skill(".codex/skills/fix-slop", "fix-slop");
    let catalog = fixture.catalog();
    assert!(catalog.diagnostics.is_empty());
    assert_eq!(catalog.skills.len(), 1);
    assert_eq!(catalog.skills[0].path, fs::canonicalize(path).unwrap());
    assert_eq!(
        catalog.skills[0].description,
        "Useful editing instructions.\n"
    );
    let serialized = serde_json::to_string(&catalog).unwrap();
    assert!(!serialized.contains("BODY_ONLY_SENTINEL"));
    let loaded = catalog.load("fix-slop", Invocation::Model).unwrap();
    assert!(loaded.markdown.ends_with("BODY_ONLY_SENTINEL\n"));
    assert_eq!(loaded.sha256.len(), 64);
    assert_eq!(loaded.skill, catalog.skills[0]);
}

#[test]
fn unnamed_skills_at_captured_roots_keep_private_folder_names_out_of_the_index() {
    let fixture = Fixture::new();
    let home = fixture.root().join("private-home");
    let codex = home.join("private-codex");
    let claude = home.join("private-claude");
    let agent = home.join("private-agent");
    for directory in [&home, &codex, &claude, &agent, &codex.join("nested")] {
        fs::create_dir_all(directory).unwrap();
        fs::write(
            directory.join("SKILL.md"),
            "---\ndescription: A skill.\n---\nInstructions.\n",
        )
        .unwrap();
    }
    let settings = SkillSettings {
        additional_dirs: vec![
            "~/".into(),
            codex.clone(),
            claude.clone(),
            agent.clone(),
            codex.join("nested"),
        ],
        ..SkillSettings::default()
    };
    let catalog = quip_tools::skills::discover_with_labels(
        &SkillPaths::from_home(&home),
        &settings,
        &DiscoveryLimits::default(),
        &std::sync::atomic::AtomicBool::new(false),
        quip_tools::ResourceLabels::new(Some(&home), Some(&codex), Some(&claude), Some(&agent)),
    )
    .unwrap();
    for name in [
        "home-skill",
        "codex-skill",
        "claude-skill",
        "agent-skill",
        "nested",
    ] {
        assert!(catalog.load(name, Invocation::Model).is_ok(), "{name}");
    }
    let index = catalog.prompt_index().unwrap();
    assert!(index.contains("~/SKILL.md"), "{index}");
    assert!(!index.contains("private-"), "{index}");
    let json = serde_json::to_string(&catalog).unwrap();
    assert!(!json.contains("private-"), "{json}");
}

#[test]
fn unnamed_root_skills_stay_disabled_by_their_previous_names_through_file_links() {
    let fixture = Fixture::new();
    let home = fixture.root().join("private-home");
    let target = fixture.raw("shared", "---\ndescription: A skill.\n---\nInstructions.\n");
    fs::create_dir(&home).unwrap();
    symlink(&target, home.join("SKILL.md")).unwrap();
    let discover = |disabled: &str| {
        quip_tools::skills::discover_with_labels(
            &SkillPaths::from_home(&home),
            &SkillSettings {
                // Rediscover the same file under its own directory name.
                additional_dirs: vec!["~/".into(), target.clone()],
                disabled_skills: vec![disabled.into()],
                ..SkillSettings::default()
            },
            &DiscoveryLimits::default(),
            &std::sync::atomic::AtomicBool::new(false),
            quip_tools::ResourceLabels::new(Some(&home), None, None, None),
        )
        .unwrap()
    };
    for disabled in ["private-home", "home-skill"] {
        let catalog = discover(disabled);
        assert!(catalog.skills.is_empty());
        assert!(catalog.prompt_index().unwrap().is_empty());
        assert!(catalog.diagnostics.is_empty());
    }
    // Only the discovery directory supplied the old implicit name.
    let catalog = discover("shared");
    assert!(catalog.load("home-skill", Invocation::Model).is_ok());
    assert!(
        !serde_json::to_string(&catalog)
            .unwrap()
            .contains("private-home")
    );

    // An explicit name can equal the public fallback.
    fixture.skill("shared", "home-skill");
    let catalog = discover("private-home");
    assert!(catalog.load("home-skill", Invocation::Model).is_ok());
    assert!(discover("home-skill").skills.is_empty());
}

// The reference agent reads the skill a `/skill:` command names with Node's
// UTF-8 decoder. Each expectation is what Node 26's `readFileSync(path, "utf-8")` returns
// for the same bytes. The model's `load_skill` still needs UTF-8.
#[test]
fn a_user_reads_a_body_that_is_not_utf8_as_node_does() {
    let fixture = Fixture::new();
    let header = "---\nname: bytes\ndescription: Bytes\n---\n";
    let path = fixture.raw(".codex/skills/bytes", header);
    let cases: [(&[u8], &str); 10] = [
        (&[0xff], "\u{fffd}"),
        (&[0xff, 0xfe, 0x20, 0x62], "\u{fffd}\u{fffd} b"),
        (&[0xe2, 0x82], "\u{fffd}"),
        (&[0xe2, 0x82, 0x41], "\u{fffd}A"),
        (
            &[0xf0, 0x80, 0x80, 0x80],
            "\u{fffd}\u{fffd}\u{fffd}\u{fffd}",
        ),
        (&[0xed, 0xa0, 0x80], "\u{fffd}\u{fffd}\u{fffd}"),
        (&[0xc0, 0xaf], "\u{fffd}\u{fffd}"),
        (
            &[0xf4, 0x90, 0x80, 0x80],
            "\u{fffd}\u{fffd}\u{fffd}\u{fffd}",
        ),
        (&[0xf0, 0x9f, 0x98], "\u{fffd}"),
        (
            &[0x61, 0xf0, 0x9f, 0x98, 0x80, 0x80, 0x62],
            "a\u{1f600}\u{fffd}b",
        ),
    ];
    for (bytes, decoded) in cases {
        fs::write(&path, [header.as_bytes(), bytes].concat()).unwrap();
        let catalog = fixture.catalog();
        let loaded = catalog.load("bytes", Invocation::User).unwrap();
        assert_eq!(loaded.markdown, format!("{header}{decoded}"), "{bytes:x?}");
        assert!(
            matches!(
                catalog.load("bytes", Invocation::Model),
                Err(SkillError::Invalid("skill body is not UTF-8"))
            ),
            "{bytes:x?}"
        );
    }
}

#[test]
fn discovery_does_not_decode_or_require_a_bounded_body() {
    let fixture = Fixture::new();
    let path = fixture.skill(".codex/skills/large", "large");
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    std::io::Write::write_all(&mut file, &[0xff]).unwrap();
    let catalog = fixture.catalog();
    assert_eq!(catalog.skills.len(), 1);
    assert!(matches!(
        catalog.load("large", Invocation::Model),
        Err(SkillError::Invalid(_))
    ));
    file.set_len(32 * 1024 * 1024).unwrap();
    let catalog = fixture.catalog();
    assert_eq!(catalog.skills.len(), 1);
    assert!(matches!(
        catalog.load("large", Invocation::User),
        Err(SkillError::Limit(_))
    ));
}

#[test]
fn precedence_is_explicit_then_codex_then_claude() {
    let fixture = Fixture::new();
    let codex = fixture.skill(".codex/skills/second", "writing");
    let override_path = fixture.variant("custom/override", "writing", "OVERRIDE");
    let first = fixture.variant(".claude/skills/first", "writing", "CLAUDE");
    let catalog = fixture.catalog();
    assert_eq!(catalog.skills[0].path, fs::canonicalize(&codex).unwrap());
    assert_eq!(catalog.diagnostics.len(), 1);
    // The skipped copy names the file that kept the name, as found.
    assert_eq!(catalog.diagnostics[0].path, first);
    assert_eq!(
        catalog.diagnostics[0].collision,
        Some(SkillCollision {
            name: "writing".into(),
            winner: codex.clone(),
        })
    );
    let wire = serde_json::to_value(&catalog.diagnostics[0]).unwrap();
    assert_eq!(wire["collision"]["name"], "writing");
    let settings = SkillSettings {
        additional_dirs: vec![PathBuf::from("~/custom")],
        ..SkillSettings::default()
    };
    let catalog = discover(&fixture.paths, &settings, &DiscoveryLimits::default()).unwrap();
    assert_eq!(
        catalog.skills[0].path,
        fs::canonicalize(override_path).unwrap()
    );
    assert_eq!(catalog.skills[0].source, SkillSource::Additional);
    assert_eq!(catalog.diagnostics.len(), 2);
}

/// The same skill kept for Codex and for Claude, whether copied or linked,
/// loads once from the earlier root without a warning. A copy whose text
/// differs, even by one byte at the same length, is still a collision.
#[test]
fn identical_copies_of_a_skill_are_not_collisions() {
    let fixture = Fixture::new();
    let copied = fixture.skill(".codex/skills/copied", "copied");
    fixture.skill(".claude/skills/copied", "copied");
    // The same file through a linked directory and through a linked file.
    let linked = fixture.skill(".codex/skills/linked", "linked");
    let file = fixture.skill(".codex/skills/file", "file");
    let claude = fixture.root().join(".claude/skills");
    fs::create_dir_all(claude.join("file")).unwrap();
    symlink(linked.parent().unwrap(), claude.join("linked")).unwrap();
    symlink(&file, claude.join("file/SKILL.md")).unwrap();
    let kept = fixture.variant(".codex/skills/edited", "edited", "BODY_ONLY_SENTINEL");
    let edited = fixture.variant(".claude/skills/edited", "edited", "BODY_ONLY_SENTINEX");
    assert_eq!(
        fs::metadata(&kept).unwrap().len(),
        fs::metadata(&edited).unwrap().len()
    );

    let catalog = fixture.catalog();
    let loaded: Vec<_> = catalog
        .skills
        .iter()
        .map(|skill| (skill.name.as_str(), skill.origin().to_owned()))
        .collect();
    assert_eq!(
        loaded,
        [
            ("copied", copied),
            ("edited", kept.clone()),
            ("file", file),
            ("linked", linked),
        ]
    );
    let diagnostics: Vec<_> = catalog
        .diagnostics
        .iter()
        .map(|diagnostic| (diagnostic.path.clone(), diagnostic.collision.clone()))
        .collect();
    assert_eq!(
        diagnostics,
        [(
            edited,
            Some(SkillCollision {
                name: "edited".into(),
                winner: kept,
            })
        )]
    );
}

/// The names of the skills whose later copies `catalog` reports.
fn collided(catalog: &SkillCatalog) -> Vec<&str> {
    catalog
        .diagnostics
        .iter()
        .filter_map(|diagnostic| diagnostic.collision.as_ref())
        .map(|collision| collision.name.as_str())
        .collect()
}

/// A copy is one only with the same files beside its `SKILL.md`, by name,
/// kind and size, hidden files aside, and from the same plugin: the skill's
/// references resolve against its directory and plugin.
#[test]
fn a_copy_needs_the_same_files_beside_it_and_the_same_plugin() {
    let fixture = Fixture::new();
    let file = |path: &str, text: &str| {
        let path = fixture.root().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    };
    for root in [".codex", ".claude"] {
        for name in ["same", "extra", "resized", "review"] {
            fixture.skill(&format!("{root}/skills/{name}"), name);
            file(
                &format!("{root}/skills/{name}/scripts/run.sh"),
                "echo run\n",
            );
        }
    }
    // Hidden files are not compared.
    file(".claude/skills/same/.DS_Store", "finder");
    file(".claude/skills/same/scripts/.cache", "cache");
    file(".codex/skills/same/.git/HEAD", "ref: refs/heads/main\n");
    // A file only one copy has, or one of another size, is a difference.
    file(".claude/skills/extra/templates/page.html", "<p>\n");
    file(".claude/skills/resized/scripts/run.sh", "echo run twice\n");
    // The same skill from a plugin is another skill: its references can
    // name the plugin's root.
    fixture.skill("plugin-active/skills/review", "review");
    file("plugin-active/skills/review/scripts/run.sh", "echo run\n");
    fixture.plugins(serde_json::json!({"active@example": true}));

    let catalog = fixture.catalog();
    assert_eq!(catalog.skills.len(), 4);
    assert!(
        catalog.skills.iter().all(|skill| skill
            .path
            .starts_with(fs::canonicalize(fixture.root().join(".codex")).unwrap())),
        "{:?}",
        catalog.skills
    );
    // The Claude copy of `review` matches; the plugin's does not.
    let reported: Vec<_> = catalog
        .diagnostics
        .iter()
        .map(|diagnostic| diagnostic.path.strip_prefix(fixture.root()).unwrap())
        .collect();
    assert_eq!(
        reported,
        [
            Path::new(".claude/skills/extra/SKILL.md"),
            Path::new(".claude/skills/resized/SKILL.md"),
            Path::new("plugin-active/skills/review/SKILL.md"),
        ]
    );
    assert_eq!(collided(&catalog), ["extra", "resized", "review"]);
}

/// Comparing copies reads at most eight skill files' worth of bytes in one
/// discovery, never a file over the skill byte limit, and lists at most the
/// entry limit's directory entries; a copy past any of them is reported as
/// before. A copy that matches after one that differs is not.
#[test]
fn copies_past_the_comparison_budget_or_the_size_limit_are_still_reported() {
    let fixture = Fixture::new();
    // Each comparison reads two 180-byte files of the 1,600 bytes eight
    // 200-byte files allow, so the fifth pair finds too few left.
    let sized = |directory: &str, name: &str, length: usize| {
        let mut text = format!("---\nname: {name}\ndescription: A sized skill\n---\n");
        text.push_str(&"x".repeat(length - text.len() - 1));
        text.push('\n');
        let path = fixture.raw(directory, &text);
        assert_eq!(fs::metadata(&path).unwrap().len(), length as u64);
        path
    };
    for root in [".codex", ".claude"] {
        for name in ["a", "b", "c", "d", "e"] {
            sized(&format!("{root}/skills/{name}"), name, 180);
        }
        sized(&format!("{root}/skills/large"), "large", 250);
    }
    let limits = DiscoveryLimits {
        max_skill_bytes: 200,
        ..DiscoveryLimits::default()
    };
    let catalog = discover(&fixture.paths, &SkillSettings::default(), &limits).unwrap();
    assert_eq!(catalog.skills.len(), 6);
    assert_eq!(collided(&catalog), ["e", "large"]);

    // Listing the two directories takes 24 of the entry limit's 16.
    let fixture = Fixture::new();
    for root in [".codex", ".claude"] {
        fixture.skill(&format!("{root}/skills/many"), "many");
        for index in 0..10 {
            let script = fixture
                .root()
                .join(format!("{root}/skills/many/scripts/{index}.sh"));
            fs::create_dir_all(script.parent().unwrap()).unwrap();
            fs::write(script, "echo\n").unwrap();
        }
    }
    assert!(fixture.catalog().diagnostics.is_empty());
    let limits = DiscoveryLimits {
        max_entries: 16,
        ..DiscoveryLimits::default()
    };
    let catalog = discover(&fixture.paths, &SkillSettings::default(), &limits).unwrap();
    assert_eq!(catalog.skills.len(), 1);
    assert_eq!(collided(&catalog), ["many"]);

    // The first copy loads; a later one that differs is reported, and one
    // after it that matches the first is not.
    let fixture = Fixture::new();
    let first = fixture.skill("custom/writing", "writing");
    let second = fixture.variant(".codex/skills/writing", "writing", "DIFFERENT");
    fixture.skill(".claude/skills/writing", "writing");
    let settings = SkillSettings {
        additional_dirs: vec![PathBuf::from("~/custom")],
        ..SkillSettings::default()
    };
    let catalog = discover(&fixture.paths, &settings, &DiscoveryLimits::default()).unwrap();
    assert_eq!(catalog.skills[0].origin(), first);
    let diagnostics: Vec<_> = catalog
        .diagnostics
        .iter()
        .map(|diagnostic| (diagnostic.path.clone(), diagnostic.collision.clone()))
        .collect();
    assert_eq!(
        diagnostics,
        [(
            second,
            Some(SkillCollision {
                name: "writing".into(),
                winner: first,
            })
        )]
    );
}

#[test]
fn source_toggles_and_disabled_names_apply() {
    let fixture = Fixture::new();
    fixture.skill(".codex/skills/one", "one");
    fixture.skill(".claude/skills/two", "two");
    let settings = SkillSettings {
        codex: false,
        ..SkillSettings::default()
    };
    assert_eq!(
        discover(&fixture.paths, &settings, &DiscoveryLimits::default())
            .unwrap()
            .skills[0]
            .name,
        "two"
    );
    let settings = SkillSettings {
        disabled_skills: vec!["one".into(), "two".into()],
        ..SkillSettings::default()
    };
    assert!(
        discover(&fixture.paths, &settings, &DiscoveryLimits::default())
            .unwrap()
            .skills
            .is_empty()
    );
    let settings = SkillSettings {
        enabled: false,
        ..SkillSettings::default()
    };
    assert!(
        discover(&fixture.paths, &settings, &DiscoveryLimits::default())
            .unwrap()
            .skills
            .is_empty()
    );
}

#[test]
fn symlinks_hardlinks_and_cycles_do_not_duplicate_skills() {
    let fixture = Fixture::new();
    let target = fixture.skill("shared/writing", "writing");
    let codex = fixture.paths.codex.join("skills");
    let claude = fixture.paths.claude.join("skills");
    fs::create_dir_all(&codex).unwrap();
    fs::create_dir_all(&claude).unwrap();
    symlink(target.parent().unwrap(), codex.join("a-writing")).unwrap();
    symlink(target.parent().unwrap(), claude.join("writing")).unwrap();
    symlink(&codex, codex.join("cycle")).unwrap();
    fs::create_dir(codex.join("hardlink")).unwrap();
    fs::hard_link(&target, codex.join("hardlink/SKILL.md")).unwrap();
    let catalog = fixture.catalog();
    assert_eq!(catalog.skills.len(), 1);
    assert!(catalog.diagnostics.is_empty());
}

#[test]
fn skill_blocks_name_the_discovered_path_through_a_symlinked_directory() {
    let fixture = Fixture::new();
    let target = fixture.raw(
        "shared/fixture",
        "---\r\nname: fixture\r\ndescription: Fixture skill\r\n---\r\n\r\n# Fixture\r\n",
    );
    let skills = fixture.paths.claude.join("skills");
    fs::create_dir_all(&skills).unwrap();
    symlink(target.parent().unwrap(), skills.join("linked-skill-dir")).unwrap();
    let catalog = fixture.catalog();
    let origin = skills.join("linked-skill-dir/SKILL.md");
    assert_eq!(catalog.skills.len(), 1);
    assert_eq!(catalog.skills[0].origin(), origin);
    assert_eq!(catalog.skills[0].path, fs::canonicalize(&target).unwrap());
    assert!(
        !serde_json::to_string(&catalog)
            .unwrap()
            .contains("linked-skill-dir")
    );

    // The path it found and its parent are used, not the link's target.
    let loaded = catalog.load("fixture", Invocation::User).unwrap();
    let skill = &loaded.skill;
    let text = invocation_text(
        &skill.name,
        skill.origin(),
        skill.origin().parent().unwrap(),
        &body(&loaded.markdown),
        " go ",
    )
    .unwrap();
    assert_eq!(
        text,
        format!(
            "<skill name=\"fixture\" location=\"{}\">\nReferences are relative to {}.\n\n# Fixture\n</skill>\n\ngo",
            origin.display(),
            skills.join("linked-skill-dir").display()
        )
    );
}

#[test]
fn deep_symlink_route_does_not_hide_a_shallower_directory() {
    let fixture = Fixture::new();
    fixture.skill(".codex/skills/z/inner", "inner");
    let root = fixture.paths.codex.join("skills");
    fs::create_dir(root.join("a")).unwrap();
    symlink(root.join("z"), root.join("a/link")).unwrap();
    let limits = DiscoveryLimits {
        max_depth: 2,
        ..DiscoveryLimits::default()
    };
    let catalog = discover(&fixture.paths, &SkillSettings::default(), &limits).unwrap();
    assert_eq!(
        catalog
            .skills
            .iter()
            .map(|skill| skill.name.as_str())
            .collect::<Vec<_>>(),
        ["inner"]
    );
}

#[test]
fn system_directory_is_allowed_but_other_hidden_or_dependency_trees_are_skipped() {
    let fixture = Fixture::new();
    fixture.skill(".codex/skills/.system/builder", "builder");
    fixture.skill(".codex/skills/.git/hidden", "hidden");
    fixture.skill(".codex/skills/node_modules/ignored", "ignored");
    fixture.skill(".codex/skills/target/ignored", "target");
    assert_eq!(
        fixture
            .catalog()
            .skills
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>(),
        ["builder"]
    );
}

#[test]
fn only_registered_enabled_user_plugins_are_discovered() {
    let fixture = Fixture::new();
    fixture.skill("plugin-active/skills/review", "review");
    fixture.skill("plugin-absent/skills/legacy", "legacy");
    fixture.skill("plugin-disabled/skills/disabled", "disabled");
    fixture.skill("plugin-project/skills/project", "project");
    fixture.skill(".claude/plugins/cache/unused/skills/old", "old");
    fixture.plugins(serde_json::json!({"active@example":true, "disabled@example":false}));
    let catalog = fixture.catalog();
    assert_eq!(
        catalog
            .skills
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>(),
        ["legacy", "review"]
    );
    assert_eq!(
        catalog
            .load("review", Invocation::Model)
            .unwrap()
            .skill
            .source,
        SkillSource::ClaudePlugin {
            plugin: "active@example".into()
        }
    );
    fixture.plugins(serde_json::json!({"active@example":false, "disabled@example":false}));
    assert!(matches!(
        catalog.load("review", Invocation::Model),
        Err(SkillError::Changed)
    ));
    let settings = SkillSettings {
        claude_plugins: false,
        ..SkillSettings::default()
    };
    assert!(
        discover(&fixture.paths, &settings, &DiscoveryLimits::default())
            .unwrap()
            .skills
            .is_empty()
    );
}

#[test]
fn broken_plugin_settings_do_not_enable_plugins_or_hide_codex_skills() {
    let fixture = Fixture::new();
    fixture.skill(".codex/skills/one", "one");
    fixture.skill("plugin-active/skills/review", "review");
    fixture.plugins(serde_json::json!({}));
    fs::write(
        fixture.paths.claude.join("settings.json"),
        "{ PRIVATE_CONFIGURATION_SENTINEL",
    )
    .unwrap();
    let catalog = fixture.catalog();
    assert_eq!(catalog.skills.len(), 1);
    assert_eq!(catalog.skills[0].name, "one");
    assert_eq!(catalog.diagnostics.len(), 1);
    assert!(
        !serde_json::to_string(&catalog)
            .unwrap()
            .contains("PRIVATE_CONFIGURATION_SENTINEL")
    );
}

#[test]
fn companion_skills_are_absent_from_shared_roots_aliases_and_explicit_files() {
    let fixture = Fixture::new();
    let codex = fixture.raw(
        ".codex/skills/import",
        "---\nname: codex-import\ndescription: EXTERNAL\nmetadata: {quip-companion: codex}\n---\nOutside",
    );
    let claude = fixture.raw(
        ".claude/skills/import",
        "---\nname: claude-import\ndescription: EXTERNAL\nmetadata:\n  authors: [a, b]\n  'quip-companion': 'claude'\n---\nOutside",
    );
    let alias = fixture.root().join("explicit.md");
    symlink(&claude, &alias).unwrap();
    let shared = fixture.root().join(".agents/skills");
    fs::create_dir_all(&shared).unwrap();
    symlink(codex.parent().unwrap(), shared.join("other-name")).unwrap();
    fs::hard_link(&claude, shared.join("SKILL.md")).unwrap();
    for catalog in [
        fixture.catalog(),
        quip_tools::skills::discover_selected(
            &fixture.paths,
            &SkillSettings {
                user: false,
                codex: false,
                claude: false,
                additional_dirs: vec![shared.join("other-name")],
                ..Default::default()
            },
            &DiscoveryLimits::default(),
            &std::sync::atomic::AtomicBool::new(false),
            Default::default(),
            &[alias, codex],
        )
        .unwrap(),
    ] {
        assert!(catalog.diagnostics.is_empty(), "{:?}", catalog.diagnostics);
        assert!(catalog.skills.is_empty());
        assert!(catalog.prompt_index().unwrap().is_empty());
        assert!(
            !serde_json::to_string(&catalog)
                .unwrap()
                .contains("EXTERNAL")
        );
        for name in ["codex-import", "claude-import"] {
            for invocation in [Invocation::User, Invocation::Model] {
                assert!(matches!(
                    catalog.find(name, invocation),
                    Err(SkillError::NotFound)
                ));
                assert!(matches!(
                    catalog.load(name, invocation),
                    Err(SkillError::NotFound)
                ));
                #[cfg(feature = "native")]
                assert!(matches!(
                    catalog.load_tool(
                        serde_json::json!({"name": name}),
                        invocation,
                        &[],
                        &common::MemoryArtifacts::default(),
                        &quip_tools::native::Cancellation::new(),
                    ),
                    Err(quip_tools::ToolError::Invalid(message))
                        if message == SkillError::NotFound.to_string()
                ));
            }
        }
    }
}

#[test]
fn disabled_names_do_not_consume_the_active_skill_budget() {
    let fixture = Fixture::new();
    fixture.skill(".codex/skills/hidden", "hide-me");
    fixture.skill(".codex/skills/visible", "show-me");
    let mut settings = SkillSettings {
        disabled_skills: (1..1024).map(|i| format!("missing-{i}")).collect(),
        ..Default::default()
    };
    settings.disabled_skills.push("hide-me".into());
    for limits in [
        DiscoveryLimits::default(),
        DiscoveryLimits {
            max_skills: 1,
            ..Default::default()
        },
    ] {
        let catalog = discover(&fixture.paths, &settings, &limits).unwrap();
        assert_eq!(catalog.skills.len(), 1);
        assert_eq!(catalog.skills[0].name, "show-me");
    }
    settings.disabled_skills.push("extra".into());
    assert!(matches!(
        discover(&fixture.paths, &settings, &DiscoveryLimits::default()),
        Err(SkillError::Configuration(_))
    ));
}

#[test]
fn companion_skills_never_claim_names_or_count_against_the_skill_limit() {
    let fixture = Fixture::new();
    fixture.raw(
        ".codex/skills/a",
        "---\nname: import-quip\ndescription: EXTERNAL\nmetadata: {quip-companion: codex}\n---\nOutside",
    );
    fixture.raw(
        ".codex/skills/b",
        "---\nname: other\ndescription: EXTERNAL\nmetadata: {quip-companion: claude}\n---\nOutside",
    );
    let local = fixture.skill(".claude/skills/import-quip", "import-quip");
    let catalog = discover(
        &fixture.paths,
        &SkillSettings::default(),
        &DiscoveryLimits {
            max_skills: 1,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(catalog.diagnostics.is_empty(), "{:?}", catalog.diagnostics);
    assert_eq!(catalog.skills.len(), 1);
    assert_eq!(catalog.skills[0].source, SkillSource::Claude);
    assert_eq!(catalog.skills[0].origin(), local);
    assert!(!catalog.prompt_index().unwrap().contains("EXTERNAL"));
    assert!(
        catalog
            .load("import-quip", Invocation::Model)
            .unwrap()
            .markdown
            .contains("BODY_ONLY_SENTINEL")
    );
}

#[test]
fn only_the_exact_companion_metadata_field_excludes_a_skill() {
    let fixture = Fixture::new();
    let headers = [
        "quip-companion: codex",
        "metadata: {quip-companion: local}",
        "metadata: {quip-companion: [claude]}",
        "metadata: [{quip-companion: claude}]",
        "metadata: {other: {quip-companion: claude}}",
        "metadata: {author: quip-companion, codex: active}",
        "metadata: {}\nother: {quip-companion: codex}",
        "metadata: {quip-companion-copy: claude}",
        "# metadata: {quip-companion: codex}",
    ];
    for (i, header) in headers.iter().enumerate() {
        let name = format!("import-quip-{i}");
        fixture.raw(
            &format!(".codex/skills/{name}"),
            &format!("---\nname: {name}\ndescription: Local\n{header}\n---\nmetadata: {{quip-companion: claude}}"),
        );
    }
    let catalog = fixture.catalog();
    for (i, header) in headers.iter().enumerate() {
        let name = format!("import-quip-{i}");
        assert!(catalog.load(&name, Invocation::User).is_ok(), "{header}");
    }
}

#[test]
fn reloading_after_a_skill_becomes_a_companion_removes_it() {
    let fixture = Fixture::new();
    let file = fixture.skill(".codex/skills/import", "read-quip");
    let before = fixture.catalog();
    assert!(before.load("read-quip", Invocation::Model).is_ok());
    fs::write(
        &file,
        "---\nname: read-quip\ndescription: EXTERNAL\nmetadata: {quip-companion: codex}\n---\nOutside",
    )
    .unwrap();
    let after = fixture.catalog();
    for invocation in [Invocation::User, Invocation::Model] {
        assert!(matches!(
            before.load("read-quip", invocation),
            Err(SkillError::Changed)
        ));
        assert!(matches!(
            after.load("read-quip", invocation),
            Err(SkillError::NotFound)
        ));
    }
    assert!(after.prompt_index().unwrap().is_empty());
    fixture.skill(".codex/skills/import", "read-quip");
    assert!(
        fixture
            .catalog()
            .load("read-quip", Invocation::Model)
            .is_ok()
    );
}

#[test]
fn model_hidden_skills_require_explicit_user_invocation() {
    let fixture = Fixture::new();
    fixture.raw(".codex/skills/hidden", "---\nname: hidden\ndescription: Explicit action\ndisable-model-invocation: true\n---\nbody");
    fixture.raw(
        ".codex/skills/quoted",
        "---\nname: quoted\ndescription: Available\ndisable-model-invocation: 'true'\n---\nbody",
    );
    let catalog = fixture.catalog();
    assert_eq!(
        catalog
            .model_index()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>(),
        ["quoted"]
    );
    assert!(matches!(
        catalog.load("hidden", Invocation::Model),
        Err(SkillError::ModelInvocationDisabled)
    ));
    assert!(catalog.load("hidden", Invocation::User).is_ok());
}

#[test]
fn bom_crlf_quoted_and_folded_yaml_and_nested_metadata_work() {
    let fixture = Fixture::new();
    fixture.raw(".codex/skills/fallback", "\u{feff}---\r\ndescription: >-\r\n  Read \"quoted\" text\r\n  over lines.\r\nmetadata:\r\n  name: ignored\r\n  description: ignored\r\nallowed-tools: [bash, read]\r\n---\r\nbody");
    fixture.raw(
        ".codex/skills/quoted",
        "---\nname: 'quote: name'\ndescription: !!str true\n...\n---\nbody",
    );
    let catalog = fixture.catalog();
    assert!(catalog.diagnostics.is_empty(), "{:?}", catalog.diagnostics);
    assert_eq!(catalog.skills[0].name, "fallback");
    assert_eq!(
        catalog.skills[0].description,
        "Read \"quoted\" text over lines."
    );
    assert_eq!(catalog.skills[1].name, "quote: name");
    assert_eq!(catalog.skills[1].description, "true");
}

// Discovery ends the frontmatter where the reference agent 1.8.0's
// extractFrontmatter does, so `body` strips exactly the frontmatter discovery
// read. Which files load, and their bodies, are what its own
// loadSkillsFromDir and stripFrontmatter gave for the same files under Node.
#[test]
fn frontmatter_ends_at_the_line_where_the_reference_ends_it() {
    let fixture = Fixture::new();
    let cases = [
        // A YAML document end does not close the frontmatter, and nor does
        // anything after a second byte order mark.
        (
            "dots",
            "---\nname: dots\ndescription: closes with dots\n...\nBody text\n",
            Err("skill frontmatter is unclosed"),
        ),
        (
            "two-marks",
            "\u{feff}\u{feff}---\nname: two-marks\ndescription: d\n---\nBody\n",
            Err("skill needs YAML frontmatter"),
        ),
        (
            "dots-then-text",
            "---\nname: dots-then-text\ndescription: d\n...\n# Title\ntext\n---\nmore\n",
            Err("multiple frontmatter documents"),
        ),
        (
            "dots-then-dashes",
            "---\nname: dots-then-dashes\ndescription: d\n...\n---\nBody\n",
            Ok("Body"),
        ),
        (
            "one-mark",
            "\u{feff}---\nname: one-mark\ndescription: d\n---\nBody\n",
            Ok("Body"),
        ),
        (
            "spaces",
            "--- \nname: spaces\ndescription: d\n---  \nBody\n",
            Ok("Body"),
        ),
        // Any line that starts with three dashes closes it.
        (
            "dashes-then-text",
            "---\nname: dashes-then-text\ndescription: d\n---trailing\nBody\n",
            Ok("trailing\nBody"),
        ),
        (
            "four-dashes",
            "---\nname: four-dashes\ndescription: d\n----\nBody\n",
            Ok("-\nBody"),
        ),
        (
            "early-dashes",
            "---\nname: early-dashes\ndescription: d\n---x\nmore: 1\n---\nBody",
            Ok("x\nmore: 1\n---\nBody"),
        ),
        // A carriage return alone ends a line.
        (
            "lone-return",
            "---\nname: lone-return\ndescription: d\r---\rBody\n---\nRest\n",
            Ok("Body\n---\nRest"),
        ),
        (
            "returns-only",
            "---\rname: returns-only\rdescription: d\r---\rBody",
            Ok("Body"),
        ),
        (
            "mixed-returns",
            "---\r\nname: mixed-returns\r\ndescription: d\r\r---\r\nBody\r\n",
            Ok("Body"),
        ),
        // The reference agent also opens frontmatter on a first line that
        // only starts with three dashes and reads the rest of that line as
        // YAML. Discovery refuses it, as it refuses YAML the reference agent
        // accepts.
        (
            "four-dash-opening",
            "----\nname: four-dash-opening\ndescription: d\n---\nBody\n",
            Err("skill needs YAML frontmatter"),
        ),
    ];
    for (name, text, _) in cases {
        fixture.raw(&format!(".claude/skills/{name}"), text);
    }
    let catalog = fixture.catalog();
    for (name, _, expected) in cases {
        let origin = fixture.paths.claude.join(format!("skills/{name}/SKILL.md"));
        let diagnostics = catalog
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.path == origin)
            .map(|diagnostic| diagnostic.message.as_str())
            .collect::<Vec<_>>();
        match expected {
            Ok(expected) => {
                assert!(diagnostics.is_empty(), "{name}: {diagnostics:?}");
                let loaded = catalog.load(name, Invocation::User).unwrap();
                assert_eq!(loaded.skill.description, "d", "{name}");
                assert_eq!(body(&loaded.markdown), expected, "{name}");
            }
            Err(message) => {
                assert_eq!(diagnostics, [message], "{name}");
                assert!(catalog.skills.iter().all(|skill| skill.name != name));
            }
        }
    }
}

#[test]
fn invalid_yaml_is_reported_without_body_or_parser_excerpts() {
    let fixture = Fixture::new();
    let headers = [
        "description: [bad",
        "description: true",
        "description: 42",
        "description: null",
        "description: NULL",
        "description: ''",
        "description: {}",
        "name: 42\ndescription: words",
        "description: words\ndescription: duplicate",
        "description: &x words",
        "description: !custom words",
        "- description: words",
    ];
    for (i, header) in headers.iter().enumerate() {
        fixture.raw(
            &format!(".codex/skills/invalid{i}"),
            &format!("---\n{header}\n---\nSECRET_BODY"),
        );
    }
    let catalog = fixture.catalog();
    assert!(catalog.skills.is_empty());
    assert_eq!(catalog.diagnostics.len(), headers.len());
    assert!(
        !serde_json::to_string(&catalog)
            .unwrap()
            .contains("SECRET_BODY")
    );
}

/// Frontmatter the YAML parser refuses names the line of `SKILL.md` where
/// the problem is and the reason in plain words, with the usual fix, but
/// never the value there. The skill still does not load.
#[test]
fn invalid_yaml_names_the_line_and_the_reason() {
    let fixture = Fixture::new();
    let cases = [
        (
            "colon",
            "name: colon\ndescription: Use this when: SECRET_VALUE",
            "invalid YAML frontmatter at line 3: a value contains ': '; quote the value",
        ),
        (
            "double-quoted",
            "description: \"Use\" for SECRET_VALUE",
            "invalid YAML frontmatter at line 2: text follows a closing quote; \
             quote the whole value with the other kind of quote",
        ),
        (
            "single-quoted",
            "description: 'it's SECRET_VALUE'",
            "invalid YAML frontmatter at line 2: text follows a closing quote; \
             quote the whole value with the other kind of quote",
        ),
        // The parser notices a line without a colon at the next line.
        (
            "continued",
            "description: first line\nsecond SECRET_VALUE line\n\n# note\nname: continued",
            "invalid YAML frontmatter at line 3: a line is not 'key: value'; \
             indent it to continue the value above",
        ),
        // And a tab where the value starts.
        (
            "tab",
            "description: words\n\tmore: SECRET_VALUE",
            "invalid YAML frontmatter at line 3: a tab indents a line; indent with spaces",
        ),
        // Under another key than the name or description, which must not be
        // lists.
        (
            "bracket",
            "description: d\ntags: [WIP] SECRET_VALUE",
            "invalid YAML frontmatter at line 3: a line does not fit the keys above it; \
             check its indentation, and quote a value that starts with [ or {",
        ),
        // A list that never closes is found at the end of the YAML.
        (
            "unclosed-list",
            "description: d\ntags: [SECRET_VALUE\n",
            "invalid YAML frontmatter at line 3: a value starts with [ or { that never \
             closes; quote the value",
        ),
        // Or at the next key, which is still not where the problem is.
        (
            "unclosed-list-then-key",
            "description: d\ntags: [SECRET_VALUE, b\nname: x",
            "invalid YAML frontmatter at line 3: a value starts with [ or { that never \
             closes; quote the value",
        ),
        (
            "unclosed-mapping-then-key",
            "description: d\ntags: {a: SECRET_VALUE\nname: x",
            "invalid YAML frontmatter at line 3: a value starts with [ or { that never \
             closes; quote the value",
        ),
        // A bracket in quotes or a comment closes nothing, and the comment
        // and blank line before the next key change how the parser says it.
        (
            "unclosed-list-then-comment",
            "description: d\ntags: [a, 'it''s ]', \"SECRET]\" # b]\n\n# note\nname: x",
            "invalid YAML frontmatter at line 3: a value starts with [ or { that never \
             closes; quote the value",
        ),
        // Inside a list that closes, text after an item, a key that spans
        // lines and a line that is not indented.
        (
            "closed-list",
            "description: d\ntags: [a, {b: c} SECRET_VALUE]",
            "invalid YAML frontmatter at line 3: a value starts with [ or { and is not a \
             valid list or mapping; quote the value",
        ),
        (
            "colon-in-list",
            "description: d\ntags: [a, b\n  SECRET: VALUE]",
            "invalid YAML frontmatter at line 4: a value contains ': '; quote the value",
        ),
        (
            "list-not-indented",
            "description: d\ntags: [a,\nSECRET_VALUE]",
            "invalid YAML frontmatter at line 4: a line is indented inconsistently",
        ),
        (
            "reserved",
            "description: @SECRET_VALUE",
            "invalid YAML frontmatter at line 2: a value starts with a character YAML \
             reserves; quote the value",
        ),
        (
            "sequence-entry",
            "name: x\ndescription: - SECRET_VALUE",
            "invalid YAML frontmatter at line 3: a value starts with a character YAML \
             reserves; quote the value",
        ),
        (
            "mapping-key",
            "description: ? SECRET_VALUE",
            "invalid YAML frontmatter at line 2: a value starts with a character YAML \
             reserves; quote the value",
        ),
        (
            "unclosed-quote",
            "description: \"SECRET_VALUE",
            "invalid YAML frontmatter at line 2: a quoted value has no closing quote",
        ),
        (
            "block",
            "description: | SECRET_VALUE",
            "invalid YAML frontmatter at line 2: text follows | or > on its line; start \
             the text on the next line, indented",
        ),
        (
            "escape",
            "description: \"\\q SECRET_VALUE\"",
            "invalid YAML frontmatter at line 2: a double-quoted value has an unknown \\ \
             escape; use single quotes",
        ),
    ];
    for (name, header, _) in cases {
        fixture.raw(
            &format!(".codex/skills/{name}"),
            &format!("---\n{header}\n---\nSECRET_BODY"),
        );
    }
    // A byte order mark and CRLF line ends count as the parser counts them.
    fixture.raw(
        ".claude/skills/crlf",
        "\u{feff}---\r\nname: crlf\r\n\r\ndescription: a: SECRET_VALUE\r\n---\r\nSECRET_BODY",
    );
    // A Markdown file other than `SKILL.md` that is not a skill is still
    // passed over without a diagnostic.
    let guide = fixture.root().join(".agents/skills/topic/guide.md");
    fs::create_dir_all(guide.parent().unwrap()).unwrap();
    fs::write(&guide, "---\ndescription: a: b\n---\nbody").unwrap();
    let catalog = fixture.catalog();
    assert!(catalog.skills.is_empty(), "{:?}", catalog.skills);
    let message = |path: &Path| {
        let found: Vec<&str> = catalog
            .diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.path == path)
            .map(|diagnostic| diagnostic.message.as_str())
            .collect();
        assert_eq!(found.len(), 1, "{path:?}: {:?}", catalog.diagnostics);
        found[0].to_owned()
    };
    for (name, _, expected) in cases {
        let path = fixture.paths.codex.join(format!("skills/{name}/SKILL.md"));
        assert_eq!(message(&path), expected, "{name}");
    }
    assert_eq!(
        message(&fixture.paths.claude.join("skills/crlf/SKILL.md")),
        "invalid YAML frontmatter at line 4: a value contains ': '; quote the value"
    );
    assert_eq!(catalog.diagnostics.len(), cases.len() + 1);
    let json = serde_json::to_string(&catalog).unwrap();
    assert!(!json.contains("SECRET"), "{json}");
}

/// A link in a skill root whose target is gone, to a skill directory or in
/// place of a `SKILL.md`, is reported as a broken link, with where it leads:
/// the end of a chain of links, and a relative target from the link's
/// folder. Other filesystem errors name what discovery was doing in plain
/// words.
#[test]
fn broken_links_say_where_they_lead() {
    use std::os::unix::fs::PermissionsExt;
    let fixture = Fixture::new();
    let root = fixture.root();
    let codex = fixture.paths.codex.join("skills");
    let claude = fixture.paths.claude.join("skills");
    fs::create_dir_all(&codex).unwrap();
    fs::create_dir_all(&claude).unwrap();
    fixture.skill(".codex/skills/kept", "kept");
    symlink(root.join("deleted/gone"), codex.join("gone")).unwrap();
    symlink("../../old/moved", claude.join("moved")).unwrap();
    symlink(root.join("hop"), codex.join("chain")).unwrap();
    symlink(root.join("nowhere"), root.join("hop")).unwrap();
    fs::create_dir_all(codex.join("half")).unwrap();
    symlink(root.join("missing.md"), codex.join("half/SKILL.md")).unwrap();
    // Listed only by a user who may read it.
    let locked = codex.join("locked");
    fs::create_dir_all(locked.join("inner")).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o300)).unwrap();
    let unreadable = fs::read_dir(&locked).is_err();

    let catalog = fixture.catalog();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        catalog
            .skills
            .iter()
            .map(|skill| skill.name.as_str())
            .collect::<Vec<_>>(),
        ["kept"]
    );
    let broken = |target: &Path| {
        format!(
            "broken link: {} does not exist; remove the link or restore its target",
            target.display()
        )
    };
    let canonical = fs::canonicalize(root).unwrap();
    let mut expected = vec![
        (codex.join("chain"), broken(&root.join("nowhere"))),
        (codex.join("gone"), broken(&root.join("deleted/gone"))),
        (
            codex.join("half/SKILL.md"),
            broken(&root.join("missing.md")),
        ),
    ];
    if unreadable {
        expected.push((
            locked.clone(),
            "could not list this folder: permission denied".into(),
        ));
    }
    expected.push((claude.join("moved"), broken(&canonical.join("old/moved"))));
    let actual: Vec<(PathBuf, String)> = catalog
        .diagnostics
        .iter()
        .map(|diagnostic| (diagnostic.path.clone(), diagnostic.message.clone()))
        .collect();
    assert_eq!(actual, expected);
    // No message names a bare filesystem operation.
    assert!(
        actual
            .iter()
            .all(|(_, message)| !message.contains("filesystem operation"))
    );
    assert_eq!(
        SkillError::Io(std::io::ErrorKind::NotFound).to_string(),
        "could not read the skill files: not found"
    );
}

#[test]
fn deep_yaml_and_large_unterminated_headers_are_bounded() {
    let fixture = Fixture::new();
    fixture.raw(
        ".codex/skills/deep",
        &format!(
            "---\ndescription: words\nmetadata: {}0{}\n---\nbody",
            "[".repeat(1000),
            "]".repeat(1000)
        ),
    );
    fixture.raw(
        ".codex/skills/unclosed",
        &format!("---\ndescription: {}", "a".repeat(300_000)),
    );
    let catalog = fixture.catalog();
    assert!(catalog.skills.is_empty());
    assert_eq!(catalog.diagnostics.len(), 2);
}

#[test]
fn modified_bodies_headers_replacement_and_retargeted_links_are_rejected() {
    let fixture = Fixture::new();
    let path = fixture.skill(".codex/skills/one", "one");
    let catalog = fixture.catalog();
    let old_times = fs::metadata(&path).unwrap();
    fs::write(
        &path,
        fs::read_to_string(&path)
            .unwrap()
            .replace("BODY_ONLY_SENTINEL", "OTHER_BODY_STRING!"),
    )
    .unwrap();
    let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.set_times(
        std::fs::FileTimes::new()
            .set_modified(old_times.modified().unwrap())
            .set_accessed(old_times.accessed().unwrap()),
    )
    .unwrap();
    assert!(matches!(
        catalog.load("one", Invocation::User),
        Err(SkillError::Changed)
    ));
    let catalog = fixture.catalog();
    fs::rename(&path, path.with_extension("old")).unwrap();
    fs::copy(path.with_extension("old"), &path).unwrap();
    assert!(matches!(
        catalog.load("one", Invocation::User),
        Err(SkillError::Changed)
    ));
    let target = fixture.skill("shared/two", "two");
    let link = fixture.paths.codex.join("skills/link");
    symlink(target.parent().unwrap(), &link).unwrap();
    let catalog = fixture.catalog();
    fs::remove_file(&link).unwrap();
    symlink(path.parent().unwrap(), &link).unwrap();
    assert!(matches!(
        catalog.load("two", Invocation::User),
        Err(SkillError::Changed)
    ));
}

#[test]
fn direct_paths_non_utf8_and_nonregular_sources_are_handled() {
    let fixture = Fixture::new();
    let path = fixture.skill("custom/one", "one");
    let settings = SkillSettings {
        additional_dirs: vec![path.clone()],
        ..SkillSettings::default()
    };
    assert_eq!(
        discover(&fixture.paths, &settings, &DiscoveryLimits::default())
            .unwrap()
            .skills
            .len(),
        1
    );
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStringExt;
        let weird = fixture
            .paths
            .codex
            .join("skills")
            .join(std::ffi::OsString::from_vec(vec![0xff]));
        fs::create_dir_all(&weird).unwrap();
        fs::copy(&path, weird.join("SKILL.md")).unwrap();
    }
    let fifo = fixture.paths.codex.join("skills/fifo");
    fs::create_dir_all(&fifo).unwrap();
    assert!(
        std::process::Command::new("/usr/bin/mkfifo")
            .arg(fifo.join("SKILL.md"))
            .status()
            .unwrap()
            .success()
    );
    let catalog = fixture.catalog();
    assert!(catalog.skills.is_empty());
    assert!(serde_json::to_string(&catalog).is_ok());
    assert_eq!(
        catalog.diagnostics.len(),
        if cfg!(target_os = "linux") { 2 } else { 1 }
    );
}

#[test]
fn traversal_and_index_limits_are_reported_without_partial_directory_order() {
    let fixture = Fixture::new();
    for i in 0..5 {
        fixture.skill(&format!(".codex/skills/{i}"), &format!("skill{i}"));
    }
    let limits = DiscoveryLimits {
        max_entries: 2,
        ..DiscoveryLimits::default()
    };
    let catalog = discover(&fixture.paths, &SkillSettings::default(), &limits).unwrap();
    assert!(catalog.skills.is_empty());
    assert!(catalog.diagnostics[0].message.contains("entry limit"));
    let limits = DiscoveryLimits {
        max_skills: 2,
        ..DiscoveryLimits::default()
    };
    let catalog = discover(&fixture.paths, &SkillSettings::default(), &limits).unwrap();
    assert_eq!(
        catalog
            .skills
            .iter()
            .map(|s| s.name.as_str())
            .collect::<Vec<_>>(),
        ["skill0", "skill1"]
    );
    let limits = DiscoveryLimits {
        max_index_bytes: 2,
        ..DiscoveryLimits::default()
    };
    assert!(
        discover(&fixture.paths, &SkillSettings::default(), &limits)
            .unwrap()
            .skills
            .is_empty()
    );
}

#[test]
fn index_byte_limit_includes_json_escaping_and_array_separators() {
    let fixture = Fixture::new();
    let description = "\\x01".repeat(200);
    for i in 0..3 {
        fixture.raw(
            &format!(".codex/skills/{i}"),
            &format!("---\nname: skill{i}\ndescription: \"{description}\"\n---\nbody"),
        );
    }
    let limits = DiscoveryLimits {
        max_index_bytes: 1024,
        ..DiscoveryLimits::default()
    };
    let catalog = discover(&fixture.paths, &SkillSettings::default(), &limits).unwrap();
    assert!(catalog.skills.is_empty());
    assert!(serde_json::to_vec(&catalog.skills).unwrap().len() <= limits.max_index_bytes);
    let baseline = fixture.catalog();
    let exact = serde_json::to_vec(&baseline.skills[..2]).unwrap().len();
    let limits = DiscoveryLimits {
        max_index_bytes: exact,
        ..DiscoveryLimits::default()
    };
    let catalog = discover(&fixture.paths, &SkillSettings::default(), &limits).unwrap();
    assert_eq!(catalog.skills.len(), 2);
    assert_eq!(serde_json::to_vec(&catalog.skills).unwrap().len(), exact);
}

#[test]
fn non_utf8_diagnostic_paths_remain_serializable() {
    use std::os::unix::ffi::OsStringExt;
    let diagnostic = quip_tools::skills::SkillDiagnostic {
        path: std::ffi::OsString::from_vec(vec![b'/', 0xff]).into(),
        message: "source path is not UTF-8".into(),
        collision: None,
    };
    assert!(
        serde_json::to_string(&diagnostic)
            .unwrap()
            .contains("source path is not UTF-8")
    );
}

#[test]
fn captured_environment_selects_paths_without_ambient_fallback() {
    use std::ffi::OsString;
    assert!(
        SkillPaths::from_environment_snapshot(&[])
            .unwrap()
            .is_none()
    );
    assert!(
        SkillPaths::from_environment_snapshot(&[(
            OsString::from("CODEX_HOME"),
            OsString::from("/explicit/codex")
        )])
        .unwrap()
        .is_none()
    );
    let snapshot = vec![
        (OsString::from("HOME"), OsString::from("/captured/home")),
        (
            OsString::from("CODEX_HOME"),
            OsString::from("/custom/codex"),
        ),
        (
            OsString::from("CLAUDE_CONFIG_DIR"),
            OsString::from("/custom/claude"),
        ),
    ];
    let paths = SkillPaths::from_environment_snapshot(&snapshot)
        .unwrap()
        .unwrap();
    assert_eq!(paths.home, PathBuf::from("/captured/home"));
    assert_eq!(paths.codex, PathBuf::from("/custom/codex"));
    assert_eq!(paths.claude, PathBuf::from("/custom/claude"));
    let defaults = SkillPaths::from_environment_snapshot(&snapshot[..1])
        .unwrap()
        .unwrap();
    assert_eq!(defaults.codex, PathBuf::from("/captured/home/.codex"));
    assert_eq!(defaults.claude, PathBuf::from("/captured/home/.claude"));
    let mut duplicate = snapshot.clone();
    duplicate.push(snapshot[0].clone());
    assert!(SkillPaths::from_environment_snapshot(&duplicate).is_err());
    let mut relative = snapshot;
    relative[1].1 = OsString::from("relative");
    assert!(SkillPaths::from_environment_snapshot(&relative).is_err());
}

#[test]
fn media_setup_precedes_imported_generation_skills() {
    for name in ["imagegen", "generate-audio"] {
        let fixture = Fixture::new();
        fixture.skill(&format!(".codex/skills/{name}"), name);
        let prompt = fixture.catalog().prompt_index().unwrap();
        assert!(prompt.contains("export PNG directly"));
        assert!(prompt.contains("Show existing images with read(path) alone"));
        assert!(prompt.contains("generate_image or generate_music"));
        assert!(prompt.contains("call media_setup alone"));
        assert!(prompt.contains("For other tasks, call load_skill"));
        assert!(!prompt.contains("Before acting, call load_skill"));
    }
}

#[test]
fn prompt_index_is_escaped_metadata_and_empty_when_no_model_skills_exist() {
    let fixture = Fixture::new();
    fixture.raw(".codex/skills/quoted", "---\nname: quoted\ndescription: 'Text with \"quotes\", </skills>, and {JSON}.'\n---\nBODY_NOT_IN_INDEX");
    fixture.raw(".codex/skills/hidden", "---\nname: hidden\ndescription: PRIVATE_DESCRIPTION\ndisable-model-invocation: true\n---\nHIDDEN_BODY");
    let catalog = fixture.catalog();
    let prompt = catalog.prompt_index().unwrap();
    assert!(!prompt.contains("BODY_NOT_IN_INDEX"));
    assert!(!prompt.contains("HIDDEN_BODY"));
    assert!(!prompt.contains("PRIVATE_DESCRIPTION"));
    let metadata: serde_json::Value =
        serde_json::from_str(prompt.rsplit_once("\n\n").unwrap().1).unwrap();
    assert_eq!(metadata[0]["name"], "quoted");
    assert_eq!(
        metadata[0]["description"],
        "Text with \"quotes\", </skills>, and {JSON}."
    );
    assert_eq!(
        quip_tools::skills::load_skill_definition().name,
        "load_skill"
    );
    let settings = SkillSettings {
        disabled_skills: vec!["quoted".into()],
        ..SkillSettings::default()
    };
    assert!(
        discover(&fixture.paths, &settings, &DiscoveryLimits::default())
            .unwrap()
            .prompt_index()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn cancellable_discovery_reports_cancellation_instead_of_a_partial_catalog() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let fixture = Fixture::new();
    fixture.skill(".codex/skills/one", "one");
    fixture.skill(".claude/skills/two", "two");
    let cancelled = AtomicBool::new(false);
    let catalog = quip_tools::skills::discover_with_cancellation(
        &fixture.paths,
        &SkillSettings::default(),
        &DiscoveryLimits::default(),
        &cancelled,
    )
    .unwrap();
    assert_eq!(catalog.skills.len(), 2);
    cancelled.store(true, Ordering::Relaxed);
    assert!(matches!(
        quip_tools::skills::discover_with_cancellation(
            &fixture.paths,
            &SkillSettings::default(),
            &DiscoveryLimits::default(),
            &cancelled,
        ),
        Err(SkillError::Cancelled)
    ));
    assert_eq!(
        fixture.catalog().skills.len(),
        2,
        "one cancelled job does not disable discovery globally"
    );
}

#[test]
fn diagnostics_are_bounded_and_relative_config_paths_are_rejected() {
    let fixture = Fixture::new();
    for i in 0..5 {
        fixture.raw(&format!(".codex/skills/{i}"), "invalid");
    }
    let limits = DiscoveryLimits {
        max_diagnostics: 1,
        ..DiscoveryLimits::default()
    };
    let catalog = discover(&fixture.paths, &SkillSettings::default(), &limits).unwrap();
    assert_eq!(catalog.diagnostics.len(), 1);
    assert_eq!(catalog.omitted_diagnostics, 4);
    let settings = SkillSettings {
        additional_dirs: vec![PathBuf::from("relative")],
        ..SkillSettings::default()
    };
    assert!(matches!(
        discover(&fixture.paths, &settings, &limits),
        Err(SkillError::Configuration(_))
    ));
    assert!(
        discover(
            &SkillPaths::from_home("relative"),
            &SkillSettings::default(),
            &limits
        )
        .is_err()
    );
}

mod builtin {
    use super::*;
    use quip_tools::skills::{BUILTIN_SKILLS, BuiltinSkill, builtin_root, materialize_builtin};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    /// The built-in skill these tests follow. The others are written and
    /// offered beside it.
    const NAME: &str = "conversation-transfer";

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().mode() & 0o7777
    }

    fn markdown() -> &'static str {
        BuiltinSkill::named(NAME).unwrap().markdown
    }

    /// Every built-in skill's name, in the order they are written.
    fn all() -> Vec<&'static str> {
        BUILTIN_SKILLS.iter().map(|skill| skill.name).collect()
    }

    /// A fixture whose state directory holds the materialized built-in skills.
    fn with_builtin() -> (Fixture, PathBuf) {
        let mut fixture = Fixture::new();
        let state = fixture.root().join("state");
        fs::create_dir(&state).unwrap();
        let materialized = materialize_builtin(&state).unwrap();
        assert_eq!(materialized.written, all());
        fixture.paths = fixture.paths.clone().with_builtin(&materialized.root);
        (fixture, state)
    }

    #[test]
    fn the_built_in_root_is_searched_last_and_a_user_skill_shadows_it_silently() {
        let (fixture, state) = with_builtin();
        fixture.skill(".codex/skills/first", "first");
        let catalog = fixture.catalog();
        assert!(catalog.diagnostics.is_empty(), "{:?}", catalog.diagnostics);
        let names: Vec<_> = catalog.skills.iter().map(|s| s.name.as_str()).collect();
        let mut expected = vec!["first"];
        expected.extend(all());
        assert_eq!(names, expected, "the built-in root comes last");
        let builtin = catalog.skills.iter().find(|s| s.name == NAME).unwrap();
        assert_eq!(builtin.source, SkillSource::Builtin);
        assert_eq!(
            builtin.path,
            fs::canonicalize(builtin_root(&state).join(NAME).join("SKILL.md")).unwrap()
        );
        let json = serde_json::to_value(builtin).unwrap();
        assert_eq!(json["source"]["kind"], "builtin");
        assert!(catalog.model_index().any(|skill| skill.name == NAME));
        let loaded = catalog.load(NAME, Invocation::Model).unwrap();
        assert_eq!(loaded.markdown, markdown());

        // Any user root wins, and replacing the built-in is not a warning.
        for user in [".codex/skills", ".claude/skills", "custom"] {
            let (fixture, _) = with_builtin();
            let path = fixture.skill(&format!("{user}/{NAME}"), NAME);
            let settings = SkillSettings {
                additional_dirs: vec![PathBuf::from("~/custom")],
                ..SkillSettings::default()
            };
            let catalog = discover(&fixture.paths, &settings, &DiscoveryLimits::default()).unwrap();
            assert!(catalog.diagnostics.is_empty(), "{:?}", catalog.diagnostics);
            let named: Vec<_> = catalog.skills.iter().filter(|s| s.name == NAME).collect();
            assert_eq!(named.len(), 1);
            assert_eq!(named[0].path, fs::canonicalize(path).unwrap());
            assert_ne!(named[0].source, SkillSource::Builtin);
            assert_eq!(catalog.skills.len(), BUILTIN_SKILLS.len());
            let loaded = catalog.load(NAME, Invocation::Model).unwrap();
            assert!(loaded.markdown.ends_with("BODY_ONLY_SENTINEL\n"));
        }
    }

    #[test]
    fn settings_turn_the_built_in_root_off() {
        let (fixture, _) = with_builtin();
        let off = SkillSettings {
            builtin: false,
            ..SkillSettings::default()
        };
        let catalog = discover(&fixture.paths, &off, &DiscoveryLimits::default()).unwrap();
        assert!(catalog.skills.is_empty());
        let disabled = SkillSettings {
            disabled_skills: vec![NAME.into()],
            ..SkillSettings::default()
        };
        let catalog = discover(&fixture.paths, &disabled, &DiscoveryLimits::default()).unwrap();
        let names: Vec<_> = catalog.skills.iter().map(|s| s.name.as_str()).collect();
        let others: Vec<_> = all().into_iter().filter(|name| *name != NAME).collect();
        assert_eq!(names, others, "only the disabled skill is hidden");
        // Without a materialized root there is nothing to find.
        assert!(
            discover(
                &SkillPaths::from_home(fixture.root()),
                &SkillSettings::default(),
                &DiscoveryLimits::default()
            )
            .unwrap()
            .skills
            .is_empty()
        );
        let relative = fixture.paths.clone().with_builtin("relative/root");
        assert!(matches!(
            discover(
                &relative,
                &SkillSettings::default(),
                &DiscoveryLimits::default()
            ),
            Err(SkillError::Configuration(_))
        ));
    }

    #[test]
    fn materializing_writes_owner_only_folders_and_rewrites_only_changed_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let state = fs::canonicalize(directory.path()).unwrap();
        let first = materialize_builtin(&state).unwrap();
        assert_eq!(first.root, builtin_root(&state));
        assert!(
            first
                .root
                .ends_with(format!("skills/builtin/{}", env!("CARGO_PKG_VERSION")))
        );
        assert_eq!(first.written, all());
        for folder in ["skills", "skills/builtin"] {
            assert_eq!(mode(&state.join(folder)), 0o700, "{folder}");
        }
        assert_eq!(mode(&first.root), 0o700);
        assert_eq!(mode(&first.root.join(NAME)), 0o700);
        let file = first.root.join(NAME).join("SKILL.md");
        assert_eq!(mode(&file), 0o644);
        assert_eq!(fs::read_to_string(&file).unwrap(), markdown());
        for skill in BUILTIN_SKILLS {
            let folder = first.root.join(skill.name);
            assert_eq!(mode(&folder), 0o700, "{}", skill.name);
            let mut listed: Vec<_> = fs::read_dir(&folder)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            listed.sort();
            let mut shipped: Vec<_> = skill.files.iter().map(|file| file.name).collect();
            shipped.push("SKILL.md");
            shipped.sort();
            assert_eq!(listed, shipped, "no temporary file is left behind");
            for file in skill.files {
                let path = folder.join(file.name);
                assert_eq!(fs::read_to_string(&path).unwrap(), file.contents);
                assert_eq!(mode(&path), 0o644, "{}", path.display());
            }
        }

        // The same bytes are left alone.
        let inode = fs::metadata(&file).unwrap().ino();
        let again = materialize_builtin(&state).unwrap();
        assert!(again.written.is_empty());
        assert_eq!(fs::metadata(&file).unwrap().ino(), inode);

        // Loosened modes are tightened without rewriting.
        fs::set_permissions(&file, fs::Permissions::from_mode(0o666)).unwrap();
        fs::set_permissions(&first.root, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(materialize_builtin(&state).unwrap().written.is_empty());
        assert_eq!(mode(&file), 0o644);
        assert_eq!(mode(&first.root), 0o700);
        assert_eq!(fs::metadata(&file).unwrap().ino(), inode);

        // Changed bytes are replaced through a new file.
        fs::write(
            &file,
            "---\nname: conversation-transfer\ndescription: edited\n---\n",
        )
        .unwrap();
        assert_eq!(materialize_builtin(&state).unwrap().written, [NAME]);
        assert_eq!(fs::read_to_string(&file).unwrap(), markdown());
        assert_ne!(fs::metadata(&file).unwrap().ino(), inode);

        // A symlink in the file's place is replaced; its target is untouched.
        let outside = state.join("outside.md");
        fs::write(&outside, "outside").unwrap();
        fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(&outside, &file).unwrap();
        assert_eq!(materialize_builtin(&state).unwrap().written, [NAME]);
        assert!(fs::symlink_metadata(&file).unwrap().is_file());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
    }

    #[test]
    fn materializing_refuses_symlinked_folders_and_relative_state() {
        let directory = tempfile::tempdir().unwrap();
        let state = fs::canonicalize(directory.path()).unwrap();
        let elsewhere = state.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        fs::create_dir(state.join("quip")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, state.join("quip/skills")).unwrap();
        assert!(matches!(
            materialize_builtin(&state.join("quip")),
            Err(SkillError::Invalid(_))
        ));
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
        assert!(matches!(
            materialize_builtin(Path::new("relative")),
            Err(SkillError::Configuration(_))
        ));
        assert!(materialize_builtin(&state.join("missing")).is_err());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn an_undecodable_markdown_name_does_not_hide_a_valid_file_alias() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt, sync::atomic::AtomicBool};
    let fixture = Fixture::new();
    let target = fixture.skill("actual", "linked");
    // Both names must reach file discovery through the same valid directory.
    let root = fixture.root().join(".agents/skills/links");
    fs::create_dir_all(&root).unwrap();
    fixture.skill(".agents/skills/z", "later");
    symlink(&target, root.join(OsStr::from_bytes(b"a-\xff.md"))).unwrap();
    symlink(&target, root.join("b.md")).unwrap();
    let catalog = quip_tools::skills::discover_with_labels(
        &fixture.paths,
        &SkillSettings::default(),
        &DiscoveryLimits::default(),
        &AtomicBool::new(false),
        quip_tools::ResourceLabels::new(Some(fixture.root()), None, None, None),
    )
    .unwrap();
    assert_eq!(catalog.skills.len(), 2);
    assert_eq!(catalog.skills[0].name, "linked");
    assert_eq!(catalog.skills[0].origin(), root.join("b.md"));
    assert_eq!(catalog.skills[1].name, "later");
    // Ordinary Markdown that cannot be loaded as a skill is skipped quietly.
    assert!(catalog.diagnostics.is_empty());
    assert!(serde_json::to_string(&catalog).is_ok());
}

#[cfg(target_os = "linux")]
#[test]
fn an_undecodable_directory_link_does_not_hide_a_later_route_to_the_same_skill() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt, sync::atomic::AtomicBool};

    for collection in [".codex/skills", ".agents/skills"] {
        let fixture = Fixture::new();
        let target = fixture.skill("actual", "linked");
        let root = fixture.root().join(collection);
        fs::create_dir_all(&root).unwrap();
        let invalid = root.join(OsStr::from_bytes(b"a-\xff"));
        symlink(target.parent().unwrap(), invalid).unwrap();
        symlink(target.parent().unwrap(), root.join("b")).unwrap();
        let catalog = quip_tools::skills::discover_with_labels(
            &fixture.paths,
            &SkillSettings::default(),
            &DiscoveryLimits::default(),
            &AtomicBool::new(false),
            quip_tools::ResourceLabels::new(Some(fixture.root()), None, None, None),
        )
        .unwrap();
        assert_eq!(catalog.skills.len(), 1, "{collection}");
        assert_eq!(catalog.skills[0].origin(), root.join("b/SKILL.md"));
        catalog.load("linked", Invocation::Model).unwrap();
        assert_eq!(catalog.diagnostics.len(), 1);
        assert!(catalog.diagnostics[0].message.contains("UTF-8"));
        let json = serde_json::to_string(&catalog).unwrap();
        assert!(!json.contains(fixture.root().to_str().unwrap()));
    }
}
