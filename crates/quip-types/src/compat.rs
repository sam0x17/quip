//! Names of the files and settings that another coding agent writes, which
//! Quip also reads: prompt templates, system files, skills and keybindings
//! from its configuration directory, and prompts, system files, skills and
//! MCP servers from a project's folder for it. They are read as they are and
//! never shown: text a user sees names a file in one of these directories by
//! the directory's label and the path inside it, as [`labeled`] writes it,
//! such as `compatible agent directory/settings.json`.

use std::path::Path;

/// The environment variable naming the agent's configuration directory.
pub const AGENT_DIR_VAR: &str = "PI_CODING_AGENT_DIR";

/// The agent's configuration directory under the home directory, when
/// [`AGENT_DIR_VAR`] is unset or empty.
pub const HOME_AGENT_DIR: &str = ".pi/agent";

/// A project's folder for the agent, beside `.quip`.
pub const PROJECT_DIR: &str = ".pi";

/// How text a user sees names the agent's configuration directory.
pub const AGENT_DIR_LABEL: &str = "compatible agent directory";

/// How text a user sees names a project's [`PROJECT_DIR`].
pub const PROJECT_DIR_LABEL: &str = "legacy project directory";

/// `path` as text a user sees shows it: when it is one of `roots` or inside
/// one, that root's label, then a slash and the rest of the path, such as
/// `legacy project directory/prompts/review.md`; otherwise `None`. Each root
/// is a directory and its label, and the first that holds `path` names it, so
/// a root inside another comes first. Paths are compared component by
/// component as they are written, without resolving links.
pub fn labeled(path: &Path, roots: &[(&Path, &str)]) -> Option<String> {
    roots.iter().find_map(|(root, label)| {
        let rest = path.strip_prefix(root).ok()?;
        Some(if rest.as_os_str().is_empty() {
            (*label).to_owned()
        } else {
            format!("{label}/{}", rest.display())
        })
    })
}

/// A file in a project's [`PROJECT_DIR`], given by its path inside that
/// folder, as text a user sees names it: `legacy project directory/<inside>`.
pub fn project_file(inside: &str) -> String {
    format!("{PROJECT_DIR_LABEL}/{inside}")
}

/// `text` with each path inside one of `roots`, or equal to one, shown as
/// [`labeled`] shows it. A root counts only where it is the whole path or is
/// followed by a slash, so a sibling whose name merely starts with the root's
/// name keeps its own path. Use it for messages that already hold paths.
pub fn label_text(text: &str, roots: &[(&Path, &str)]) -> String {
    let mut text = text.to_owned();
    for (root, label) in roots {
        let Some(root) = root.to_str().filter(|root| !root.is_empty()) else {
            continue;
        };
        let root = root.trim_end_matches('/');
        if root.is_empty() {
            continue;
        }
        let mut out = String::with_capacity(text.len());
        let mut rest = text.as_str();
        while let Some(start) = rest.find(root) {
            let after = &rest[start + root.len()..];
            // The root ends at a separator, a quote, whitespace or a colon,
            // as it does in `path: message` and in quoted paths.
            let whole =
                after.is_empty() || after.starts_with(['/', '"', '\'', ':', ' ', '\n', ')', ',']);
            out.push_str(&rest[..start]);
            if whole {
                out.push_str(label);
            } else {
                out.push_str(root);
            }
            rest = after;
        }
        out.push_str(rest);
        text = out;
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_in_a_root_shows_as_its_label_and_the_rest() {
        let agent = Path::new("/home/u").join(HOME_AGENT_DIR);
        let project = Path::new("/work/app").join(PROJECT_DIR);
        let roots = [
            (agent.as_path(), AGENT_DIR_LABEL),
            (project.as_path(), PROJECT_DIR_LABEL),
        ];
        assert_eq!(
            labeled(&agent.join("settings.json"), &roots).as_deref(),
            Some("compatible agent directory/settings.json")
        );
        assert_eq!(
            labeled(&project.join("prompts/review.md"), &roots).as_deref(),
            Some("legacy project directory/prompts/review.md")
        );
        assert_eq!(
            labeled(&project, &roots).as_deref(),
            Some("legacy project directory")
        );
        assert_eq!(labeled(Path::new("/work/app/AGENTS.md"), &roots), None);
        assert_eq!(
            project_file("mcp.json"),
            "legacy project directory/mcp.json"
        );
    }

    #[test]
    fn text_shows_each_path_in_a_root_by_its_label() {
        let project = Path::new("/work/app").join(PROJECT_DIR);
        let roots = [(project.as_path(), PROJECT_DIR_LABEL)];
        let shown = project.join("SYSTEM.md").display().to_string();
        let sibling = format!("{}x/a.md", project.display());
        assert_eq!(
            label_text(&format!("{shown}: a project SYSTEM.md is not used"), &roots),
            "legacy project directory/SYSTEM.md: a project SYSTEM.md is not used"
        );
        assert_eq!(
            label_text(&format!("read \"{shown}\" and {sibling}"), &roots),
            format!("read \"legacy project directory/SYSTEM.md\" and {sibling}")
        );
        assert_eq!(label_text("no paths here", &roots), "no paths here");
    }
}
