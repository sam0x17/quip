//! Skills shipped inside Quip.
//!
//! Each built-in skill is embedded in the binary and written to
//! `<state>/skills/builtin/<version>/<name>/SKILL.md` when the daemon starts
//! or, if the settings turn the skills on later, before the next turn, so
//! discovery and `load_skill` treat it like any skill on disk. A skill may
//! also ship files that its text names by a path relative to its folder; they
//! are written beside `SKILL.md`, before it, by the same rules. A file is
//! rewritten only when its bytes differ from the embedded ones. Discovery
//! searches this root last (see [`super::SkillSource::Builtin`]), so a user
//! skill with the same name shadows the built-in one.
//!
//! The root is per version, so a file that an earlier version shipped and a
//! later one dropped stays only in the earlier version's root, where nothing
//! the later version offers names it.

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
    /// Files written beside `SKILL.md`, which its text names by file name.
    pub files: &'static [BuiltinFile],
}

/// A file a built-in skill ships beside its `SKILL.md`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuiltinFile {
    /// The file's name in the skill's directory: one path component, not
    /// `SKILL.md` and not starting with a dot.
    pub name: &'static str,
    /// The file's complete text.
    pub contents: &'static str,
}

/// Every built-in skill, in the order they are written.
pub const BUILTIN_SKILLS: &[BuiltinSkill] = &[
    BuiltinSkill {
        name: "conversation-transfer",
        markdown: include_str!("builtin/conversation-transfer/SKILL.md"),
        files: &[],
    },
    // Gent client skill from DuroSoft's gent-link (84f7699cd611).
    // Keep the full guide available without loading it for registration.
    BuiltinSkill {
        name: "gent",
        markdown: include_str!("builtin/gent/SKILL.md"),
        files: &[
            BuiltinFile {
                name: "guide.md",
                contents: include_str!("builtin/gent/guide.md"),
            },
            BuiltinFile {
                name: "LICENSE",
                contents: include_str!("builtin/gent/LICENSE"),
            },
        ],
    },
    // Its two themes are the terminal's built-in ones and its schema is the
    // one quip-tui generates; quip-cli's tests hold them to both.
    BuiltinSkill {
        name: "theme-authoring",
        markdown: include_str!("builtin/theme-authoring/SKILL.md"),
        files: &[
            BuiltinFile {
                name: "dark.json",
                contents: include_str!("builtin/theme-authoring/dark.json"),
            },
            BuiltinFile {
                name: "light.json",
                contents: include_str!("builtin/theme-authoring/light.json"),
            },
            BuiltinFile {
                name: "theme.schema.json",
                contents: include_str!("builtin/theme-authoring/theme.schema.json"),
            },
        ],
    },
];

impl BuiltinSkill {
    /// The built-in skill named `name`.
    pub fn named(name: &str) -> Option<&'static Self> {
        BUILTIN_SKILLS.iter().find(|skill| skill.name == name)
    }

    /// The text of the file named `name` beside `SKILL.md`.
    pub fn file(&self, name: &str) -> Option<&'static str> {
        self.files
            .iter()
            .find(|file| file.name == name)
            .map(|file| file.contents)
    }
}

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
    /// The skills of which at least one file was (re)written. Empty when
    /// every file already held the embedded bytes.
    pub written: Vec<&'static str>,
}

/// Writes every built-in skill under `state` (an existing, absolute
/// directory): each skill's [`BuiltinSkill::files`], then its `SKILL.md`.
/// Directories are created owner-only (0700) and files are world-readable
/// (0644), written to a temporary file and renamed into place. A file that
/// already holds the embedded bytes is left alone, apart from restoring its
/// mode. Directories that are symlinks, not directories, or owned by another
/// user are refused.
pub fn materialize_builtin(state: &Path) -> Result<MaterializedSkills, SkillError> {
    materialize(state, BUILTIN_SKILLS)
}

/// [`materialize_builtin`] for the given skills.
fn materialize(
    state: &Path,
    skills: &'static [BuiltinSkill],
) -> Result<MaterializedSkills, SkillError> {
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
    for skill in skills {
        let directory = root.join(skill.name);
        private_directory(&directory, owner.uid())?;
        // The supporting files come first, so a `SKILL.md` never names one
        // that is not there yet.
        let mut changed = false;
        for file in skill.files {
            changed |= write_file(&directory, file.name, file.contents.as_bytes())?;
        }
        changed |= write_file(&directory, "SKILL.md", skill.markdown.as_bytes())?;
        if changed {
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

/// Makes `<directory>/<name>` hold `bytes`. Returns whether it wrote.
fn write_file(directory: &Path, name: &str, bytes: &[u8]) -> Result<bool, SkillError> {
    let path = directory.join(name);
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
        ".{name}.{}.{}.{nanos}.tmp",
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

    /// Each supporting file is one plain name in its skill's folder that
    /// neither replaces `SKILL.md` nor hides, and none repeats.
    #[test]
    fn supporting_file_names_are_plain_names_beside_skill_md() {
        let mut names = std::collections::HashSet::new();
        for skill in BUILTIN_SKILLS {
            assert!(names.insert(skill.name), "{} repeats", skill.name);
            assert_eq!(BuiltinSkill::named(skill.name), Some(skill));
            let mut files = std::collections::HashSet::new();
            for file in skill.files {
                let path = Path::new(file.name);
                assert!(
                    matches!(
                        path.components().collect::<Vec<_>>()[..],
                        [std::path::Component::Normal(_)]
                    ),
                    "{}: {}",
                    skill.name,
                    file.name
                );
                assert_ne!(file.name, "SKILL.md");
                assert!(!file.name.starts_with('.'), "{}", file.name);
                assert!(!file.name.chars().any(char::is_control), "{}", file.name);
                assert!(
                    files.insert(file.name),
                    "{}: {} repeats",
                    skill.name,
                    file.name
                );
                assert_eq!(skill.file(file.name), Some(file.contents));
            }
        }
        assert_eq!(BuiltinSkill::named("no-such-skill"), None);
    }

    /// The theme skill's index entry stays one short sentence, since only
    /// its name, description and path enter every chat's system prompt, and
    /// its text names each file it ships.
    #[test]
    fn the_theme_skill_has_a_one_sentence_description_and_names_its_files() {
        let skill = BuiltinSkill::named("theme-authoring").unwrap();
        let (mapping, body) = frontmatter(skill.markdown);
        let description = string(&mapping, "description").unwrap();
        assert!(description.chars().count() <= 160, "{description}");
        assert!(description.ends_with('.'), "{description}");
        assert!(
            !description
                .trim_end_matches('.')
                .contains(['.', ';', ':', '\n']),
            "one plain sentence: {description}"
        );
        let names: Vec<_> = skill.files.iter().map(|file| file.name).collect();
        assert_eq!(names, ["dark.json", "light.json", "theme.schema.json"]);
        for name in names {
            assert!(body.contains(&format!("`{name}`")), "{name}");
        }
        assert!(!skill.markdown.contains("://"), "no URLs");
    }

    const WITH_FILES: &[BuiltinSkill] = &[BuiltinSkill {
        name: "with-files",
        markdown: "---\nname: with-files\ndescription: Test.\n---\n# Body\n",
        files: &[
            BuiltinFile {
                name: "notes.json",
                contents: "{}\n",
            },
            BuiltinFile {
                name: "base.txt",
                contents: "base\n",
            },
        ],
    }];

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().mode() & 0o7777
    }

    /// Supporting files follow `SKILL.md`'s rules: 0644, written through a
    /// temporary file, rewritten only when their bytes differ, and a changed
    /// one alone marks the skill written. A file the skill no longer ships is
    /// left alone.
    #[test]
    fn supporting_files_are_written_beside_skill_md_by_the_same_rules() {
        let directory = tempfile::tempdir().unwrap();
        let state = fs::canonicalize(directory.path()).unwrap();
        let first = materialize(&state, WITH_FILES).unwrap();
        assert_eq!(first.written, ["with-files"]);
        let folder = first.root.join("with-files");
        assert_eq!(mode(&folder), 0o700);
        for (name, contents) in [
            ("SKILL.md", WITH_FILES[0].markdown),
            ("notes.json", "{}\n"),
            ("base.txt", "base\n"),
        ] {
            let path = folder.join(name);
            assert_eq!(fs::read_to_string(&path).unwrap(), contents, "{name}");
            assert_eq!(mode(&path), 0o644, "{name}");
        }
        let mut listed: Vec<_> = fs::read_dir(&folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        listed.sort();
        assert_eq!(listed, ["SKILL.md", "base.txt", "notes.json"]);

        let skill = folder.join("SKILL.md");
        let notes = folder.join("notes.json");
        let (skill_inode, notes_inode) = (
            fs::metadata(&skill).unwrap().ino(),
            fs::metadata(&notes).unwrap().ino(),
        );
        assert!(materialize(&state, WITH_FILES).unwrap().written.is_empty());

        // A loosened mode is tightened without a rewrite.
        fs::set_permissions(&notes, Permissions::from_mode(0o666)).unwrap();
        assert!(materialize(&state, WITH_FILES).unwrap().written.is_empty());
        assert_eq!(mode(&notes), 0o644);
        assert_eq!(fs::metadata(&notes).unwrap().ino(), notes_inode);

        // An edited supporting file is replaced, and `SKILL.md` is not.
        fs::write(&notes, "{\"edited\": true}\n").unwrap();
        assert_eq!(
            materialize(&state, WITH_FILES).unwrap().written,
            ["with-files"]
        );
        assert_eq!(fs::read_to_string(&notes).unwrap(), "{}\n");
        assert_ne!(fs::metadata(&notes).unwrap().ino(), notes_inode);
        assert_eq!(fs::metadata(&skill).unwrap().ino(), skill_inode);

        // A file from an earlier build of the same version stays, unread.
        fs::write(folder.join("stale.json"), "old").unwrap();
        assert!(materialize(&state, WITH_FILES).unwrap().written.is_empty());
        assert_eq!(
            fs::read_to_string(folder.join("stale.json")).unwrap(),
            "old"
        );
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
