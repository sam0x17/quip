#![cfg(feature = "native")]

use quip_tools::{
    ToolError,
    native::{ArtifactSink, Cancellation},
    skills::{
        ActiveSkill, DiscoveryLimits, Invocation, SkillCatalog, SkillPaths, SkillSettings, discover,
    },
};
use quip_types::{BlobRef, ContentBlock, MAX_SKILL_BODY_BYTES};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::Read,
    path::Path,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

#[derive(Default)]
struct Artifacts {
    blobs: Mutex<HashMap<String, Vec<u8>>>,
    writes: AtomicUsize,
    inconsistent: bool,
}

impl ArtifactSink for Artifacts {
    fn store(
        &self,
        media_type: &str,
        reader: &mut dyn Read,
        max_bytes: u64,
    ) -> Result<BlobRef, ToolError> {
        let mut bytes = Vec::new();
        reader.take(max_bytes + 1).read_to_end(&mut bytes)?;
        assert!(bytes.len() as u64 <= max_bytes);
        self.writes.fetch_add(1, Ordering::Relaxed);
        let sha256: String = Sha256::digest(&bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let source = BlobRef {
            sha256: sha256.clone(),
            byte_length: bytes.len() as u64 + u64::from(self.inconsistent),
            media_type: media_type.into(),
        };
        self.blobs.lock().unwrap().insert(sha256, bytes);
        Ok(source)
    }
    fn open(&self, reference: &BlobRef) -> Result<Box<dyn Read + Send>, ToolError> {
        let bytes = self
            .blobs
            .lock()
            .unwrap()
            .get(&reference.sha256)
            .cloned()
            .expect("stored blob");
        Ok(Box::new(std::io::Cursor::new(bytes)))
    }
}

fn skill(home: &Path, suffix: &str, body: &str) -> std::path::PathBuf {
    let path = home.join(suffix).join("SKILL.md");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        format!("---\nname: editing\ndescription: Edit prose.\n---\n{body}"),
    )
    .unwrap();
    path
}

fn catalog(home: &Path) -> SkillCatalog {
    discover(
        &SkillPaths::from_home(home),
        &SkillSettings::default(),
        &DiscoveryLimits::default(),
    )
    .unwrap()
}

#[test]
fn a_link_under_a_captured_root_keeps_its_label_while_loading_the_verified_file() {
    let home = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let file = skill(outside.path(), "actual", "Keep this body.");
    let parent = home.path().join(".codex/skills");
    std::fs::create_dir_all(&parent).unwrap();
    std::os::unix::fs::symlink(file.parent().unwrap(), parent.join("editing")).unwrap();
    let catalog = quip_tools::skills::discover_with_labels(
        &SkillPaths::from_home(home.path()),
        &SkillSettings::default(),
        &DiscoveryLimits::default(),
        &std::sync::atomic::AtomicBool::new(false),
        quip_tools::ResourceLabels::new(Some(home.path()), None, None, None),
    )
    .unwrap();
    let label = "~/.codex/skills/editing/SKILL.md";
    assert_eq!(
        catalog.skills[0].path,
        std::fs::canonicalize(&file).unwrap()
    );
    assert!(catalog.prompt_index().unwrap().contains(label));
    let result = catalog
        .load_tool(
            serde_json::json!({"name":"editing"}),
            Invocation::Model,
            &[],
            &Artifacts::default(),
            &Cancellation::new(),
        )
        .unwrap();
    assert!(
        matches!(&result.content[..], [ContentBlock::Skill { source_path, .. }] if source_path == label)
    );
    assert_eq!(result.structured_content["skill"]["source_path"], label);
    std::fs::remove_file(parent.join("editing")).unwrap();
    assert!(catalog.load("editing", Invocation::Model).is_err());
}

#[test]
fn loads_complete_large_body_as_verified_typed_blob() {
    let home = tempfile::tempdir().unwrap();
    let text = "Complete instruction paragraph.\n".repeat(3000);
    let path = skill(home.path(), ".codex/skills/editing", &text);
    let expected = std::fs::read(&path).unwrap();
    let artifacts = Artifacts::default();
    let result = catalog(home.path())
        .load_tool(
            serde_json::json!({"name":"editing"}),
            Invocation::Model,
            &[],
            &artifacts,
            &Cancellation::new(),
        )
        .unwrap();
    assert!(!result.is_error);
    assert!(result.full_output.is_none());
    let [
        ContentBlock::Skill {
            name,
            source_path,
            source,
        },
    ] = result.content.as_slice()
    else {
        panic!("typed skill body");
    };
    assert_eq!(name, "editing");
    assert_eq!(
        source_path,
        std::fs::canonicalize(path).unwrap().to_str().unwrap()
    );
    assert_eq!(source.media_type, "text/markdown");
    assert_eq!(source.byte_length, expected.len() as u64);
    assert_eq!(artifacts.blobs.lock().unwrap()[&source.sha256], expected);
    assert_eq!(result.structured_content["skill"]["sha256"], source.sha256);
    assert_eq!(result.structured_content["already_loaded"], false);
}

#[test]
fn duplicates_only_skip_if_same_source_remains_in_active_context() {
    let home = tempfile::tempdir().unwrap();
    skill(home.path(), ".codex/skills/editing", "instructions");
    let catalog = catalog(home.path());
    let artifacts = Artifacts::default();
    let args = serde_json::json!({"name":"editing"});
    let first = catalog
        .load_tool(
            args.clone(),
            Invocation::Model,
            &[],
            &artifacts,
            &Cancellation::new(),
        )
        .unwrap();
    let active = [ActiveSkill::from_content(&first.content[0]).unwrap()];
    let duplicate = catalog
        .load_tool(
            args.clone(),
            Invocation::Model,
            &active,
            &artifacts,
            &Cancellation::new(),
        )
        .unwrap();
    assert_eq!(duplicate.structured_content["already_loaded"], true);
    assert!(
        duplicate
            .content
            .iter()
            .all(|block| !matches!(block, ContentBlock::Skill { .. }))
    );
    assert_eq!(artifacts.writes.load(Ordering::Relaxed), 1);
    let reloaded = catalog
        .load_tool(
            args.clone(),
            Invocation::Model,
            &[],
            &artifacts,
            &Cancellation::new(),
        )
        .unwrap();
    assert!(matches!(reloaded.content[0], ContentBlock::Skill { .. }));
    let mut other_path = active;
    other_path[0].source_path.push_str("-old");
    let reloaded = catalog
        .load_tool(
            args,
            Invocation::Model,
            &other_path,
            &artifacts,
            &Cancellation::new(),
        )
        .unwrap();
    assert!(matches!(reloaded.content[0], ContentBlock::Skill { .. }));
    assert_eq!(artifacts.writes.load(Ordering::Relaxed), 3);
}

#[test]
fn source_changes_errors_and_cancellation_never_return_partial_instructions() {
    let home = tempfile::tempdir().unwrap();
    let path = skill(home.path(), ".codex/skills/editing", "instructions");
    let catalog = catalog(home.path());
    let artifacts = Artifacts::default();
    for args in [
        serde_json::json!({"name":42}),
        serde_json::json!({"name":"editing", "path":"elsewhere"}),
        serde_json::json!({"name":"missing"}),
    ] {
        assert!(
            catalog
                .load_tool(
                    args,
                    Invocation::Model,
                    &[],
                    &artifacts,
                    &Cancellation::new()
                )
                .is_err()
        );
    }
    std::fs::remove_file(path).unwrap();
    let cancelled = Cancellation::new();
    cancelled.cancel();
    assert!(matches!(
        catalog.load_tool(
            serde_json::json!({"name":"editing"}),
            Invocation::Model,
            &[],
            &artifacts,
            &cancelled
        ),
        Err(ToolError::Cancelled)
    ));
    assert!(
        catalog
            .load_tool(
                serde_json::json!({"name":"editing"}),
                Invocation::Model,
                &[],
                &artifacts,
                &Cancellation::new()
            )
            .is_err()
    );
    assert_eq!(artifacts.writes.load(Ordering::Relaxed), 0);
}

#[test]
fn inconsistent_artifact_provenance_is_rejected() {
    let home = tempfile::tempdir().unwrap();
    skill(home.path(), ".codex/skills/editing", "instructions");
    let artifacts = Artifacts {
        inconsistent: true,
        ..Artifacts::default()
    };
    assert!(matches!(
        catalog(home.path()).load_tool(
            serde_json::json!({"name":"editing"}),
            Invocation::Model,
            &[],
            &artifacts,
            &Cancellation::new()
        ),
        Err(ToolError::Artifact(_))
    ));
}

#[test]
fn execution_limit_rejects_oversized_body_even_when_discovery_allows_it() {
    let home = tempfile::tempdir().unwrap();
    skill(
        home.path(),
        ".codex/skills/editing",
        &"x".repeat(MAX_SKILL_BODY_BYTES),
    );
    let limits = DiscoveryLimits {
        max_skill_bytes: MAX_SKILL_BODY_BYTES * 2,
        ..DiscoveryLimits::default()
    };
    let catalog = discover(
        &SkillPaths::from_home(home.path()),
        &SkillSettings::default(),
        &limits,
    )
    .unwrap();
    let artifacts = Artifacts::default();
    let error = catalog
        .load_tool(
            serde_json::json!({"name":"editing"}),
            Invocation::Model,
            &[],
            &artifacts,
            &Cancellation::new(),
        )
        .unwrap_err();
    assert!(error.to_string().contains("execution limit"));
    assert_eq!(artifacts.writes.load(Ordering::Relaxed), 0);
}

#[test]
fn skill_link_diagnostics_hide_the_canonical_parent_even_when_its_path_exhausts_the_budget() {
    use quip_tools::{ResourceLabels, skills::discover_with_labels};
    use std::{fs, os::unix::fs::symlink, sync::atomic::AtomicBool};
    let home = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let file = skill(outside.path(), "private-directory", "Body");
    let parent = home.path().join(".codex/skills");
    fs::create_dir_all(&parent).unwrap();
    let link = parent.join("alias");
    symlink(file.parent().unwrap(), &link).unwrap();
    let discover = |limits: &DiscoveryLimits| {
        discover_with_labels(
            &SkillPaths::from_home(home.path()),
            &SkillSettings::default(),
            limits,
            &AtomicBool::new(false),
            ResourceLabels::new(Some(home.path()), None, None, None),
        )
        .unwrap()
    };
    // Count the root and the link once on listing and once on entry.
    // The canonical skill file is the next name charged.
    let limits = DiscoveryLimits {
        max_path_bytes: parent.as_os_str().len()
            + 2 * link.as_os_str().len()
            + fs::canonicalize(&file).unwrap().as_os_str().len()
            - 1,
        ..DiscoveryLimits::default()
    };
    let limited = discover(&limits);
    assert!(limited.skills.is_empty());
    assert!(limited.diagnostics[0].message.contains("path-byte"));
    assert_eq!(
        limited.diagnostics[0].path,
        Path::new("~/.codex/skills/alias/SKILL.md")
    );
    fs::remove_file(&file).unwrap();
    symlink("missing", &file).unwrap();
    let broken = discover(&DiscoveryLimits::default());
    assert!(broken.diagnostics[0].message.contains("broken link"));
    for catalog in [limited, broken] {
        let json = serde_json::to_string(&catalog).unwrap();
        assert!(!json.contains("private-directory"), "{json}");
        assert!(!json.contains(home.path().to_str().unwrap()), "{json}");
    }
}

mod common;

#[tokio::test]
async fn override_locations_read_skill_siblings_and_never_redirect_home_paths() {
    use quip_tools::{ResourceLabels, skills::discover_with_labels};
    use quip_types::compat;
    use serde_json::json;
    use std::{fs, os::unix::fs::symlink, sync::atomic::AtomicBool};

    for (variable, default, label) in [
        ("CODEX_HOME", ".codex", "quip-resource://codex"),
        ("CLAUDE_CONFIG_DIR", ".claude", "quip-resource://claude"),
        (compat::AGENT_DIR_VAR, "agent", "quip-resource://agent"),
    ] {
        let mut fixture = common::Fixture::new();
        let home = fixture.root.path();
        let root = home.join("private-root");
        fs::create_dir_all(root.join("skills")).unwrap();
        let source = skill(home, "private-source", "Read notes.txt");
        fs::write(source.with_file_name("notes.txt"), "from skill").unwrap();
        symlink(source.parent().unwrap(), root.join("skills/linked")).unwrap();
        let decoy = home.join(default).join("skills/linked/notes.txt");
        fs::create_dir_all(decoy.parent().unwrap()).unwrap();
        fs::write(&decoy, "from home").unwrap();
        let value = if variable == compat::AGENT_DIR_VAR {
            "~/private-root".into()
        } else {
            root.into_os_string()
        };
        fixture.context.environment.push((variable.into(), value));
        let context = &fixture.context;
        let labels = ResourceLabels::from_snapshot(&context.environment, &context.cwd);
        let paths = SkillPaths::from_environment_snapshot(&context.environment)
            .unwrap()
            .unwrap()
            .with_session(
                &context.cwd,
                home.join("config"),
                labels.agent().map(Path::to_owned),
            );
        let catalog = discover_with_labels(
            &paths,
            &SkillSettings::default(),
            &DiscoveryLimits::default(),
            &AtomicBool::new(false),
            labels,
        )
        .unwrap();
        let index = catalog.prompt_index().unwrap();
        assert!(!index.contains("private-"), "{index}");
        let location = format!("{label}/skills/linked/SKILL.md");
        assert!(index.contains(&location), "{index}");
        let loaded = catalog
            .load_tool(
                json!({"name": "editing"}),
                Invocation::Model,
                &[],
                &Artifacts::default(),
                &Cancellation::new(),
            )
            .unwrap();
        let actual = loaded.structured_content["skill"]["source_path"]
            .as_str()
            .unwrap();
        assert_eq!(actual, location);
        let dir = Path::new(actual).parent().unwrap();
        let notes = dir.join("notes.txt");
        for (name, args, expected) in [
            ("read", json!({"path":notes}), "from skill"),
            ("ls", json!({"path":dir}), "notes.txt"),
            ("find", json!({"path":dir,"pattern":"*.txt"}), "notes.txt"),
            (
                "grep",
                json!({"path":dir,"pattern":"from skill"}),
                "notes.txt:1: from skill",
            ),
            (
                "read",
                json!({"path":format!("~/{default}/skills/linked/notes.txt")}),
                "from home",
            ),
        ] {
            let output = fixture.call(name, args).await.unwrap();
            let text = common::text(&output);
            assert!(text.contains(expected), "{name} returned {text}");
            assert!(!text.contains("private-"), "{text}");
        }
        assert!(
            fixture
                .call("write", json!({"path": notes, "content":"changed"}))
                .await
                .is_err()
        );
        assert!(
            fixture
                .call("read", json!({"path": format!("{label}//bad")}))
                .await
                .is_err()
        );
        fixture
            .context
            .environment
            .retain(|(key, _)| key != variable);
        assert!(fixture.call("read", json!({"path":notes})).await.is_err());
        assert_eq!(fs::read_to_string(decoy).unwrap(), "from home");
        assert_eq!(
            fs::read_to_string(source.with_file_name("notes.txt")).unwrap(),
            "from skill"
        );
    }
}

#[tokio::test]
async fn canonical_skill_locations_refuse_a_retargeted_directory_alias() {
    use quip_tools::{ResourceLabels, skills::discover_with_labels};
    use quip_types::compat;
    use serde_json::json;
    use std::{fs, os::unix::fs::symlink, sync::atomic::AtomicBool};

    for variable in [
        "CODEX_HOME",
        "CLAUDE_CONFIG_DIR",
        compat::AGENT_DIR_VAR,
        "HOME",
    ] {
        let mut fixture = common::Fixture::new();
        let home = &fixture.context.cwd;
        let file = skill(home, "real/private-location/demo", "Read notes.txt");
        fs::write(file.with_file_name("notes.txt"), "original notes").unwrap();
        let decoy = skill(home, "other/private-location/demo", "Different skill");
        fs::write(decoy.with_file_name("notes.txt"), "other notes").unwrap();
        let alias = home.join("alias");
        symlink("real", &alias).unwrap();

        let environment = &mut fixture.context.environment;
        environment.retain(|(key, _)| key != "HOME");
        if variable != "HOME" {
            environment.push(("HOME".into(), home.as_os_str().into()));
        }
        environment.push((
            variable.into(),
            alias.join("private-location").into_os_string(),
        ));
        let paths = SkillPaths::from_environment_snapshot(environment)
            .unwrap()
            .unwrap();
        // The configured directory uses the real path. Only its public label
        // depends on the captured alias.
        let mut settings = SkillSettings::default();
        settings
            .additional_dirs
            .push(file.parent().unwrap().to_owned());
        let catalog = discover_with_labels(
            &paths,
            &settings,
            &DiscoveryLimits::default(),
            &AtomicBool::new(false),
            ResourceLabels::from_snapshot(environment, home),
        )
        .unwrap();
        let loaded = catalog
            .load_tool(
                json!({"name":"editing"}),
                Invocation::Model,
                &[],
                &Artifacts::default(),
                &Cancellation::new(),
            )
            .unwrap();
        let source = loaded.structured_content["skill"]["source_path"]
            .as_str()
            .unwrap();
        assert_eq!(catalog.origin_label(&catalog.skills[0]), Path::new(source));
        let index = catalog.prompt_index().unwrap();
        assert!(index.contains(source));
        for text in [
            index,
            serde_json::to_string(&catalog).unwrap(),
            serde_json::to_string(&loaded).unwrap(),
        ] {
            assert!(!text.contains("private-location"), "{text}");
        }
        let notes = Path::new(source).with_file_name("notes.txt");
        let read = fixture.call("read", json!({"path":notes})).await.unwrap();
        assert!(common::text(&read).contains("original notes"));

        fs::remove_file(&alias).unwrap();
        symlink("other", &alias).unwrap();
        catalog.load("editing", Invocation::Model).unwrap();
        assert!(fixture.call("read", json!({"path":source})).await.is_err());
        assert!(fixture.call("read", json!({"path":notes})).await.is_err());
    }
}

#[tokio::test]
async fn a_link_to_just_the_skill_file_keeps_the_targets_siblings() {
    use quip_tools::{ResourceLabels, skills::discover_with_labels};
    use std::{fs, os::unix::fs::symlink, sync::atomic::AtomicBool};

    for folder in ["external", "shared", "real/private-location/shared"] {
        let mut fixture = common::Fixture::new();
        let external = tempfile::tempdir().unwrap();
        // Use a canonical HOME even on systems where the temporary directory
        // runs through a symlink. Only the override has a linked ancestor.
        let home = &fixture.context.cwd;
        fixture.context.environment.retain(|(key, _)| key != "HOME");
        fixture
            .context
            .environment
            .push(("HOME".into(), home.as_os_str().into()));
        fs::create_dir(home.join("real")).unwrap();
        symlink("real", home.join("alias")).unwrap();
        let root = home.join("alias/private-location");
        let origin = root.join("skills/percent%2Fname/SKILL.md");
        fs::create_dir_all(origin.parent().unwrap()).unwrap();
        let target = skill(
            if folder == "external" {
                external.path()
            } else {
                home
            },
            folder,
            "Read notes.txt",
        );
        let renamed = target.with_file_name("instructions.md");
        fs::rename(target, &renamed).unwrap();
        let target = renamed;
        fs::write(target.with_file_name("notes.txt"), "from canonical skill").unwrap();
        fs::write(origin.with_file_name("notes.txt"), "decoy").unwrap();
        symlink(&target, &origin).unwrap();
        fixture
            .context
            .environment
            .push(("CODEX_HOME".into(), root.into_os_string()));
        let ctx = &fixture.context;
        let labels = ResourceLabels::from_snapshot(&ctx.environment, &ctx.cwd);
        let paths = SkillPaths::from_environment_snapshot(&ctx.environment)
            .unwrap()
            .unwrap();
        let catalog = discover_with_labels(
            &paths,
            &SkillSettings::default(),
            &DiscoveryLimits::default(),
            &AtomicBool::new(false),
            labels,
        )
        .unwrap();
        let descriptor = &catalog.skills[0];
        assert_eq!(
            catalog.origin_label(descriptor),
            Path::new("quip-resource://codex/skills/percent%2Fname/SKILL.md")
        );
        let loaded = catalog
            .load_tool(
                serde_json::json!({"name":"editing"}),
                Invocation::Model,
                &[],
                &Artifacts::default(),
                &Cancellation::new(),
            )
            .unwrap();
        let location = loaded.structured_content["skill"]["source_path"]
            .as_str()
            .unwrap();
        assert!(location.starts_with("quip-resource://linked-skill/"));
        let index = catalog.prompt_index().unwrap();
        assert!(index.contains(location), "{index}");
        assert!(!index.contains("private-location"), "{index}");
        assert!(
            !serde_json::to_string(&loaded)
                .unwrap()
                .contains("private-location")
        );
        assert!(!location.contains(external.path().to_str().unwrap()));
        let source = fixture
            .call("read", serde_json::json!({"path":location}))
            .await
            .unwrap();
        assert!(common::text(&source).contains("Read notes.txt"));
        let notes = Path::new(location).with_file_name("notes.txt");
        let output = fixture
            .call("read", serde_json::json!({"path":notes}))
            .await
            .unwrap();
        assert!(common::text(&output).contains("from canonical skill"));
        fs::remove_file(&origin).unwrap();
        symlink(
            skill(external.path(), "replacement", "Read different notes"),
            &origin,
        )
        .unwrap();
        fs::write(external.path().join("replacement/notes.txt"), "other").unwrap();
        assert!(
            fixture
                .call("read", serde_json::json!({"path":notes}))
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn links_into_a_private_override_hide_its_canonical_spelling() {
    use quip_tools::{ResourceLabels, skills::discover_with_labels};
    use serde_json::json;
    use std::{fs, os::unix::fs::symlink, sync::atomic::AtomicBool};

    for outside_home in [false, true] {
        let mut fixture = common::Fixture::new();
        let home = &fixture.context.cwd;
        let outside = tempfile::tempdir().unwrap();
        let base = if outside_home {
            outside.path().to_owned()
        } else {
            home.join(".agents/skills")
        };
        fs::create_dir(home.join("real")).unwrap();
        symlink("real", home.join("alias")).unwrap();
        let root = home.join("alias/private-override");
        let target = skill(&root, "shared", "Read notes.txt");
        let renamed = target.with_file_name("instructions.md");
        fs::rename(&target, &renamed).unwrap();
        fs::write(renamed.with_file_name("notes.txt"), "from the target").unwrap();
        let origin = base.join("demo/SKILL.md");
        fs::create_dir_all(origin.parent().unwrap()).unwrap();
        symlink(&renamed, &origin).unwrap();
        fs::write(origin.with_file_name("notes.txt"), "decoy").unwrap();
        // A broken link can spell the override exactly as the filesystem does.
        let broken = base.join("broken");
        fs::create_dir(&broken).unwrap();
        symlink(
            renamed.canonicalize().unwrap().with_file_name("absent.md"),
            broken.join("SKILL.md"),
        )
        .unwrap();

        let mut settings = SkillSettings::default();
        settings.additional_dirs.push(broken);
        if outside_home {
            settings.additional_dirs.push(base.join("demo"));
        }
        let environment = &mut fixture.context.environment;
        environment.retain(|(key, _)| key != "HOME");
        environment.push(("HOME".into(), home.as_os_str().into()));
        environment.push(("CODEX_HOME".into(), root.into_os_string()));
        let paths = SkillPaths::from_environment_snapshot(environment)
            .unwrap()
            .unwrap();
        let catalog = discover_with_labels(
            &paths,
            &settings,
            &DiscoveryLimits::default(),
            &AtomicBool::new(false),
            ResourceLabels::from_snapshot(environment, home),
        )
        .unwrap();
        assert_eq!(catalog.diagnostics.len(), 1);
        assert!(catalog.diagnostics[0].message.contains("broken link"));
        let loaded = catalog
            .load_tool(
                json!({"name":"editing"}),
                Invocation::Model,
                &[],
                &Artifacts::default(),
                &Cancellation::new(),
            )
            .unwrap();
        let source = loaded.structured_content["skill"]["source_path"]
            .as_str()
            .unwrap();
        let index = catalog.prompt_index().unwrap();
        assert!(index.contains(source));
        for text in [
            index,
            serde_json::to_string(&catalog).unwrap(),
            serde_json::to_string(&loaded).unwrap(),
        ] {
            assert!(!text.contains("private-override"), "{text}");
        }
        let notes = Path::new(source).with_file_name("notes.txt");
        let read = fixture.call("read", json!({"path":notes})).await.unwrap();
        assert!(common::text(&read).contains("from the target"));

        fs::remove_file(&origin).unwrap();
        symlink(skill(outside.path(), "new", "Different skill"), &origin).unwrap();
        assert!(catalog.load("editing", Invocation::Model).is_err());
        if outside_home {
            // An unlabelled origin advertises the original target directly.
            let read = fixture.call("read", json!({"path":notes})).await.unwrap();
            assert!(common::text(&read).contains("from the target"));
            // That location still depends on the override's directory alias.
            let other = home.join("other/private-override/shared");
            fs::create_dir_all(&other).unwrap();
            fs::write(other.join("notes.txt"), "other notes").unwrap();
            fs::remove_file(home.join("alias")).unwrap();
            symlink("other", home.join("alias")).unwrap();
            assert!(fixture.call("read", json!({"path":notes})).await.is_err());
        } else {
            assert!(fixture.call("read", json!({"path":notes})).await.is_err());
        }
    }
}
