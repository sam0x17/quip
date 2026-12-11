//! Skills shipped inside Quip.
//!
//! Each built-in skill is embedded in the binary and written to
//! `<state>/skills/builtin/<version>/<name>/SKILL.md` when the daemon starts
//! or, if the settings turn the skills on later, before the next turn, so
//! discovery and `load_skill` treat it like any skill on disk. The file is
//! rewritten only when its bytes differ from the embedded ones. Discovery
//! searches this root last (see [`super::SkillSource::Builtin`]), so a user
//! skill with the same name shadows the built-in one.

use super::{SkillError, files::digest};
use std::{
    fs::{self, DirBuilder, File, OpenOptions, Permissions},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

/// A skill embedded in the Quip binary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuiltinSkill {
    /// The skill's name, which is also its directory name.
    pub name: &'static str,
    /// The complete `SKILL.md`, frontmatter included.
    pub markdown: &'static str,
}

/// Every built-in skill, in the order they are written.
pub const BUILTIN_SKILLS: &[BuiltinSkill] = &[BuiltinSkill {
    name: "conversation-transfer",
    markdown: include_str!("builtin/conversation-transfer/SKILL.md"),
}];

/// The Quip version whose built-in skills a root holds.
pub const BUILTIN_SKILLS_VERSION: &str = env!("CARGO_PKG_VERSION");

const DIRECTORY_MODE: u32 = 0o700;
const FILE_MODE: u32 = 0o644;

/// The root that discovery searches for this version's built-in skills:
/// `<state>/skills/builtin/<version>`.
pub fn builtin_root(state: &Path) -> PathBuf {
    state
        .join("skills")
        .join("builtin")
        .join(BUILTIN_SKILLS_VERSION)
}

/// What [`materialize_builtin`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MaterializedSkills {
    /// The root to give discovery as [`super::SkillPaths::builtin`].
    pub root: PathBuf,
    /// The skills whose files were (re)written. Empty when every file
    /// already held the embedded bytes.
    pub written: Vec<&'static str>,
}

/// Writes every built-in skill under `state` (an existing, absolute
/// directory). Directories are created owner-only (0700) and files are
/// world-readable (0644), written to a temporary file and renamed into place.
/// A file that already holds the embedded bytes is left alone, apart from
/// restoring its mode. Directories that are symlinks, not directories, or
/// owned by another user are refused.
pub fn materialize_builtin(state: &Path) -> Result<MaterializedSkills, SkillError> {
    if !state.is_absolute() {
        return Err(SkillError::Configuration(
            "the built-in skill state directory must be absolute",
        ));
    }
    let owner = fs::metadata(state)?;
    if !owner.is_dir() {
        return Err(SkillError::Configuration(
            "the built-in skill state directory is not a directory",
        ));
    }
    let root = builtin_root(state);
    let mut directory = state.to_owned();
    for part in ["skills", "builtin", BUILTIN_SKILLS_VERSION] {
        directory.push(part);
        private_directory(&directory, owner.uid())?;
    }
    let mut written = Vec::new();
    for skill in BUILTIN_SKILLS {
        let directory = root.join(skill.name);
        private_directory(&directory, owner.uid())?;
        if write_skill(&directory, skill.markdown.as_bytes())? {
            written.push(skill.name);
        }
    }
    Ok(MaterializedSkills { root, written })
}

/// Creates `path` as an owner-only directory, or checks and tightens an
/// existing one.
fn private_directory(path: &Path, uid: u32) -> Result<(), SkillError> {
    match DirBuilder::new().mode(DIRECTORY_MODE).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || meta.uid() != uid {
        return Err(SkillError::Invalid(
            "a built-in skill directory is not a directory this user owns",
        ));
    }
    if meta.mode() & 0o7777 != DIRECTORY_MODE {
        fs::set_permissions(path, Permissions::from_mode(DIRECTORY_MODE))?;
    }
    Ok(())
}

/// Makes `<directory>/SKILL.md` hold `bytes`. Returns whether it wrote.
fn write_skill(directory: &Path, bytes: &[u8]) -> Result<bool, SkillError> {
    let path = directory.join("SKILL.md");
    if let Ok(meta) = fs::symlink_metadata(&path)
        && meta.is_file()
        && meta.len() == bytes.len() as u64
        && fs::read(&path).is_ok_and(|current| digest(&current) == digest(bytes))
    {
        if meta.mode() & 0o7777 != FILE_MODE {
            fs::set_permissions(&path, Permissions::from_mode(FILE_MODE))?;
        }
        return Ok(false);
    }
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.subsec_nanos());
    let temporary = directory.join(format!(
        ".SKILL.md.{}.{}.{nanos}.tmp",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(FILE_MODE)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(&temporary)?;
        // The creation mode is subject to the umask; set it exactly.
        file.set_permissions(Permissions::from_mode(FILE_MODE))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        // A rename replaces a symlink at the destination, never its target.
        fs::rename(&temporary, &path)?;
        File::open(directory)?.sync_all()
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&temporary);
        return Err(error.into());
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use yaml_rust2::{Yaml, YamlLoader};

    /// The frontmatter as one YAML mapping, and the text after it.
    fn frontmatter(markdown: &str) -> (yaml_rust2::yaml::Hash, &str) {
        let rest = markdown
            .strip_prefix("---\n")
            .expect("frontmatter opens the file");
        let end = rest.find("\n---\n").expect("frontmatter is closed");
        let documents = YamlLoader::load_from_str(&rest[..end]).unwrap();
        assert_eq!(documents.len(), 1, "one frontmatter document");
        let Yaml::Hash(mapping) = &documents[0] else {
            panic!("frontmatter must be a mapping");
        };
        (mapping.clone(), &rest[end + 5..])
    }

    fn string<'a>(mapping: &'a yaml_rust2::yaml::Hash, key: &str) -> Option<&'a str> {
        mapping.get(&Yaml::String(key.into())).map(|value| {
            value
                .as_str()
                .unwrap_or_else(|| panic!("`{key}` must be a string"))
        })
    }

    /// The Agent Skills constraints upstream applies: a lowercase-and-hyphen name
    /// of at most 64 characters matching the directory, a description of at
    /// most 1,024 characters, optional `license`, `compatibility` (at most
    /// 500) and string-to-string `metadata`, and no `allowed-tools`.
    #[test]
    fn built_in_frontmatter_keeps_to_the_agent_skills_fields_upstream_accepts() {
        for skill in BUILTIN_SKILLS {
            let (mapping, body) = frontmatter(skill.markdown);
            for key in mapping.keys() {
                let key = key.as_str().expect("frontmatter keys are strings");
                assert!(
                    matches!(
                        key,
                        "name" | "description" | "license" | "compatibility" | "metadata"
                    ),
                    "{}: unexpected frontmatter key `{key}`",
                    skill.name
                );
            }
            assert!(!mapping.contains_key(&Yaml::String("allowed-tools".into())));

            let name = string(&mapping, "name").expect("name is required");
            assert_eq!(name, skill.name, "the name matches the directory");
            assert!((1..=64).contains(&name.chars().count()));
            assert!(
                name.chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            );
            assert!(!name.starts_with('-') && !name.ends_with('-') && !name.contains("--"));

            let description = string(&mapping, "description").expect("description is required");
            assert!(!description.trim().is_empty());
            assert!(description.chars().count() <= 1024);
            assert!(!description.chars().any(char::is_control));

            string(&mapping, "license");
            if let Some(compatibility) = string(&mapping, "compatibility") {
                assert!((1..=500).contains(&compatibility.chars().count()));
            }
            if let Some(metadata) = mapping.get(&Yaml::String("metadata".into())) {
                let Yaml::Hash(metadata) = metadata else {
                    panic!("metadata must be a mapping");
                };
                for (key, value) in metadata {
                    assert!(key.as_str().is_some(), "metadata keys are strings");
                    assert!(
                        value.as_str().is_some(),
                        "metadata value for {key:?} must be a string"
                    );
                }
            }
            assert!(body.trim_start().starts_with("# "), "a body follows");
        }
    }

    #[test]
    fn built_in_skills_pass_quips_own_frontmatter_parser() {
        for skill in BUILTIN_SKILLS {
            let header =
                super::super::metadata::header(&mut skill.markdown.as_bytes(), 128 * 1024).unwrap();
            let metadata = super::super::metadata::parse(header.yaml(), Some("fallback")).unwrap();
            assert_eq!(metadata.name, skill.name);
            assert!(!metadata.disable_model_invocation);
        }
    }
}
