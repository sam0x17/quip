#![cfg(feature = "native")]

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
use strapon_tools::{
    ToolError,
    native::{ArtifactSink, Cancellation},
    skills::{
        ActiveSkill, DiscoveryLimits, Invocation, SkillCatalog, SkillPaths, SkillSettings, discover,
    },
};
use strapon_types::{BlobRef, ContentBlock, MAX_SKILL_BODY_BYTES};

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
