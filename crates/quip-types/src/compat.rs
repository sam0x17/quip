//! Names of the files and settings that another coding agent writes, which
//! Quip also reads: prompt templates, system files and keybindings from its
//! configuration directory, and prompts and system files from a project's
//! folder for it. They are read as they are and never shown as names; a
//! diagnostic about a file in one of these directories gives the file's
//! path as it is on disk.

/// The environment variable naming the agent's configuration directory.
pub const AGENT_DIR_VAR: &str = "PI_CODING_AGENT_DIR";

/// The agent's configuration directory under the home directory, when
/// [`AGENT_DIR_VAR`] is unset or empty.
pub const HOME_AGENT_DIR: &str = ".pi/agent";

/// A project's folder for the agent, beside `.quip`.
pub const PROJECT_DIR: &str = ".pi";
