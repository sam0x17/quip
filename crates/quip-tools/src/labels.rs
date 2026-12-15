use quip_types::compat;
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

const SKILL_ROOT: &str = "quip-resource://skill-root/";
const LINKED_SKILL: &str = "quip-resource://linked-skill/";
const CODEX: &str = "quip-resource://codex";
const CLAUDE: &str = "quip-resource://claude";
const AGENT: &str = "quip-resource://agent";

/// The captured roots for a session. Their labels can appear in prompts and
/// tool results. Only discovery and file access use the original paths.
#[derive(Clone, Debug, Default)]
pub struct ResourceLabels {
    roots: Vec<(PathBuf, &'static str)>,
    // Discovery only. Native reads recheck the captured paths.
    skill_aliases: Vec<(PathBuf, &'static str)>,
}

impl ResourceLabels {
    /// Hide overrides even below the home directory. An ordinary `~/...`
    /// always means an actual path under HOME, never an override.
    pub fn new(
        home: Option<&Path>,
        codex: Option<&Path>,
        claude: Option<&Path>,
        agent: Option<&Path>,
    ) -> Self {
        let roots = [
            (home, "~"),
            (codex.filter(|p| !under_home(home, p, ".codex")), CODEX),
            (claude.filter(|p| !under_home(home, p, ".claude")), CLAUDE),
            (agent, AGENT),
        ]
        .into_iter()
        .filter_map(|(root, label)| Some((root?.to_owned(), label)))
        .collect();
        Self {
            roots,
            skill_aliases: Vec::new(),
        }
    }

    /// Discovery and the native file tools must agree even on a relative
    /// compatible directory. Neither consults the process environment.
    pub fn from_snapshot(environment: &[(OsString, OsString)], cwd: &Path) -> Self {
        let get = |name: &str| {
            environment
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| Path::new(value))
                .filter(|value| !value.as_os_str().is_empty())
        };
        let home = get("HOME").map(|path| cwd.join(path));
        let home = home.as_deref();
        let agent = get(compat::AGENT_DIR_VAR)
            .map(|path| cwd.join(expand_home(home, path)))
            .or_else(|| home.map(|home| home.join(compat::HOME_AGENT_DIR)));
        Self::new(
            home,
            get("CODEX_HOME"),
            get("CLAUDE_CONFIG_DIR"),
            agent.as_deref(),
        )
    }

    fn root(&self, label: &str) -> Option<&Path> {
        self.roots
            .iter()
            .find(|(_, name)| *name == label)
            .map(|(root, _)| root.as_path())
    }

    /// Directory for instructions, templates and skills.
    pub fn agent(&self) -> Option<&Path> {
        self.root(AGENT)
    }

    /// Expand `~/` in a configured prompt path.
    pub fn expand(&self, path: &Path) -> PathBuf {
        expand_home(self.root("~"), path)
    }

    /// Capture canonical spellings once per discovery, including a missing
    /// root's name under a linked parent for broken-link diagnostics.
    pub(crate) fn add_skill_aliases(
        &mut self,
        cancellation: &std::sync::atomic::AtomicBool,
    ) -> Result<(), crate::skills::SkillError> {
        for (root, label) in &self.roots {
            if !root.is_absolute() {
                continue;
            }
            crate::skills::check_cancelled(cancellation)?;
            let canonical = match root.canonicalize() {
                Ok(path) => path,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    let (Some(parent), Some(name)) = (root.parent(), root.file_name()) else {
                        continue;
                    };
                    crate::skills::check_cancelled(cancellation)?;
                    let Ok(parent) = parent.canonicalize() else {
                        continue;
                    };
                    parent.join(name)
                }
                Err(_) => continue,
            };
            if &canonical != root {
                self.skill_aliases.push((canonical, *label));
            }
        }
        Ok(())
    }

    // The longest prefix wins. On ties prefer the first captured spelling
    // (in particular HOME) to a canonical alias.
    fn display_root(&self, path: &Path) -> Option<&(PathBuf, &'static str)> {
        self.roots
            .iter()
            .chain(&self.skill_aliases)
            .filter(|(root, _)| path.starts_with(root))
            .min_by_key(|(root, _)| std::cmp::Reverse(root.components().count()))
    }

    /// A link to a single Markdown file can have unrelated files beside
    /// it. Keep the canonical sibling base without exposing an external
    /// target. The encoded component contains only the already public label.
    pub(crate) fn skill_path(
        &self,
        origin: &Path,
        canonical: &Path,
        is_link: bool,
    ) -> Option<PathBuf> {
        let Some(label) = self.shorten_for(origin, true) else {
            return Some(self.skill_label(canonical));
        };
        let spelling = label.to_str()?;
        if !is_link {
            return Some(label);
        }
        if let Some(target) = self.link_target(origin, canonical) {
            return Some(target);
        }
        let escaped = spelling.replace('%', "%25").replace('/', "%2F");
        let digest = skill_target(canonical);
        Some(PathBuf::from(format!(
            "{LINKED_SKILL}{digest}/{escaped}/SKILL.md"
        )))
    }

    #[cfg(feature = "native")]
    pub(crate) fn resolve(&self, path: &str) -> Option<PathBuf> {
        let Some(link) = path.strip_prefix(LINKED_SKILL) else {
            return self.resolve_root(path);
        };
        let (digest, tail) = link.split_once('/')?;
        let (label, relative) = tail.split_once('/').unwrap_or((tail, ""));
        if relative.starts_with('/') || relative.contains('\0') {
            return None;
        }
        let label = label.replace("%2F", "/").replace("%25", "%");
        let file = if Path::new(&label).starts_with("~") {
            self.expand(Path::new(&label))
        } else {
            self.resolve_root(&label)?
        };
        if !file.is_absolute() || !file.is_symlink() {
            return None;
        }
        let target = file.canonicalize().ok()?;
        if skill_target(&target) != digest {
            return None;
        }
        if relative == "SKILL.md" {
            return Some(target);
        }
        Some(target.parent()?.join(relative))
    }

    #[cfg(feature = "native")]
    fn resolve_root(&self, path: &str) -> Option<PathBuf> {
        if let Some(bound) = path.strip_prefix(SKILL_ROOT) {
            let (digest, rest) = bound.split_once('/')?;
            let (name, tail) = rest.split_once('/').unwrap_or((rest, ""));
            if tail.starts_with('/') || tail.contains('\0') {
                return None;
            }
            let (root, _) = self
                .roots
                .iter()
                .find(|(root, label)| root.is_absolute() && root_name(label) == name)?;
            let canonical = root.canonicalize().ok()?;
            // Use the checked directory directly, even if the link changes again.
            return (skill_target(&canonical) == digest).then(|| canonical.join(tail));
        }
        self.roots.iter().find_map(|(root, label)| {
            if *label == "~" || !root.is_absolute() {
                return None;
            }
            let rest = path.strip_prefix(label)?;
            if rest.is_empty() {
                return Some(root.clone());
            }
            let tail = rest.strip_prefix('/')?;
            // Joining an absolute suffix would discard the selected root.
            if tail.starts_with('/') || tail.contains('\0') {
                return None;
            }
            Some(root.join(tail))
        })
    }

    /// Keep a captured directory's own basename out of skill metadata.
    /// Children still take their names from the directory where they were found.
    pub(crate) fn skill_directory_name<'a>(&self, directory: &'a Path) -> Option<&'a str> {
        if let Some((root, label)) = self.display_root(directory)
            && root == directory
        {
            return Some(match *label {
                CODEX => "codex-skill",
                CLAUDE => "claude-skill",
                AGENT => "agent-skill",
                _ => "home-skill",
            });
        }
        directory.file_name()?.to_str()
    }

    /// Suppress a link target outside its captured root. A canonical parent
    /// may spell the same private directory differently, even under HOME.
    pub(crate) fn link_target(&self, link: &Path, target: &Path) -> Option<PathBuf> {
        if let Some(root) = self.display_root(link)
            && self.display_root(target) != Some(root)
        {
            return None;
        }
        Some(self.skill_label(target))
    }

    pub(crate) fn shorten(&self, path: &Path) -> Option<PathBuf> {
        self.shorten_for(path, false)
    }

    pub(crate) fn skill_label(&self, path: &Path) -> PathBuf {
        self.shorten_for(path, true)
            .unwrap_or_else(|| path.to_owned())
    }

    fn shorten_for(&self, path: &Path, skill: bool) -> Option<PathBuf> {
        let (root, label) = self.display_root(path)?;
        let tail = path.strip_prefix(root).ok()?;
        // When discovery used the physical directory, a captured alias can
        // move without changing the skill's origin. Bind sibling reads to
        // the original directory while keeping its private spelling hidden.
        let mut short = if skill && self.root(label) != Some(root.as_path()) {
            let digest = skill_target(root);
            PathBuf::from(format!("{SKILL_ROOT}{digest}/{}", root_name(label)))
        } else {
            PathBuf::from(label)
        };
        if !tail.as_os_str().is_empty() {
            short.push(tail);
        }
        Some(short)
    }

    /// Abbreviate a resource path component by component.
    pub fn path(&self, path: &Path) -> PathBuf {
        self.shorten(path).unwrap_or_else(|| path.to_owned())
    }

    #[cfg(any(feature = "native", test))]
    pub(crate) fn text(&self, path: &Path) -> String {
        self.path(path).to_string_lossy().into_owned()
    }
}

fn root_name(label: &str) -> &str {
    label.strip_prefix("quip-resource://").unwrap_or(label)
}

fn skill_target(target: &Path) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(target.as_os_str().as_encoded_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn under_home(home: Option<&Path>, path: &Path, name: &str) -> bool {
    home.is_some_and(|home| path == home.join(name))
}

fn expand_home(home: Option<&Path>, path: &Path) -> PathBuf {
    match (home, path.strip_prefix("~")) {
        (Some(home), Ok(tail)) => home.join(tail),
        _ => path.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_link_within_one_override_keeps_the_targets_label() {
        let labels = ResourceLabels::new(
            Some(Path::new("/home/test")),
            Some(Path::new("/home/test/private")),
            None,
            None,
        );
        let source = labels
            .skill_path(
                Path::new("/home/test/private/skills/demo/SKILL.md"),
                Path::new("/home/test/private/shared/instructions.md"),
                true,
            )
            .unwrap();
        assert_eq!(
            source,
            Path::new("quip-resource://codex/shared/instructions.md")
        );
    }

    #[test]
    fn a_missing_override_under_a_linked_parent_stays_private() {
        let directory = tempfile::tempdir().unwrap();
        let home = directory.path().canonicalize().unwrap();
        std::fs::create_dir(home.join("real")).unwrap();
        std::os::unix::fs::symlink("real", home.join("alias")).unwrap();
        let root = home.join("alias/private-missing");
        let mut labels = ResourceLabels::new(Some(&home), Some(&root), None, None);
        labels
            .add_skill_aliases(&std::sync::atomic::AtomicBool::new(false))
            .unwrap();
        let target = home.join("real/private-missing/gone");
        assert_eq!(labels.link_target(&home.join("link"), &target), None);
        assert_eq!(
            labels.path(&target),
            Path::new("quip-resource://codex/gone")
        );
    }

    #[test]
    fn a_link_outside_all_captured_roots_keeps_its_absolute_target() {
        let labels = ResourceLabels::new(Some(Path::new("/home/test")), None, None, None);
        let target = Path::new("/shared/instructions.md");
        assert_eq!(
            labels
                .skill_path(Path::new("/project/demo/SKILL.md"), target, true)
                .as_deref(),
            Some(target)
        );
    }

    #[test]
    fn labels_hide_nested_overrides_and_respect_component_boundaries() {
        let labels = ResourceLabels::new(
            Some(Path::new("/home/test")),
            Some(Path::new("/home/test/private")),
            Some(Path::new("/other")),
            None,
        );
        for (file, expected) in [
            ("/home/test/private/a", "quip-resource://codex/a"),
            ("/home/test/privately/a", "~/privately/a"),
            ("/home/tester/a", "/home/tester/a"),
            ("/other", "quip-resource://claude"),
        ] {
            assert_eq!(labels.text(Path::new(file)), expected);
        }
    }
}
