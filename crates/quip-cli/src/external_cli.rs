//! `quip session external …`: Claude Code sessions and Codex threads on this
//! machine. These commands read the stores directly and need no daemon.

use crate::exit::{CliExit, ExitCode};
use clap::{Subcommand, ValueEnum};
use quip_runtime::interchange_client::{
    EnvView, ExternalAgent, ExternalListOptions, ExternalListScope, ExternalSessionListing,
    list_external_sessions,
};
use std::{
    error::Error,
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

/// Shown after the options by `quip session external list --help`.
const LIST_AFTER_HELP: &str = "\
Examples:
  quip session external list --from claude
  quip session external list --from codex --cwd ~/project --json
  quip session external list --from codex --all --include-archived

Reads $CLAUDE_CONFIG_DIR or ~/.claude, and $CODEX_HOME or ~/.codex, without
the daemon and without opening their settings. Import a listed session with
quip session import --from claude|codex --session-id ID.

Exit codes: 0 listed, 1 error (for example a --cwd that does not exist), 2
usage, 7 the store is missing.";

#[derive(Subcommand)]
pub enum ExternalAction {
    /// List Claude Code sessions or Codex threads, newest first.
    #[command(after_long_help = LIST_AFTER_HELP)]
    List {
        /// Whose sessions to list.
        #[arg(long, value_enum)]
        from: ExternalSource,
        /// List sessions recorded in this folder. Defaults to the current folder.
        #[arg(long, conflicts_with = "all")]
        cwd: Option<PathBuf>,
        /// List every session in the store.
        #[arg(long)]
        all: bool,
        /// Codex only: include archived threads.
        #[arg(long)]
        include_archived: bool,
        /// The most sessions to show.
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..=10_000))]
        limit: u32,
        /// Print one JSON object.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum ExternalSource {
    #[value(alias = "claude-code")]
    Claude,
    Codex,
}

impl From<ExternalSource> for ExternalAgent {
    fn from(source: ExternalSource) -> Self {
        match source {
            ExternalSource::Claude => Self::ClaudeCode,
            ExternalSource::Codex => Self::Codex,
        }
    }
}

pub async fn run(command: &ExternalAction) -> Result<(), Box<dyn Error>> {
    match command {
        ExternalAction::List {
            from,
            cwd,
            all,
            include_archived,
            limit,
            json,
        } => {
            let agent = ExternalAgent::from(*from);
            if *include_archived && agent == ExternalAgent::ClaudeCode {
                return Err(CliExit::new(
                    ExitCode::Usage,
                    "--include-archived applies to --from codex only; Claude Code has no archive",
                )
                .into());
            }
            let scope = if *all {
                ExternalListScope::All
            } else {
                ExternalListScope::Cwd(match cwd {
                    Some(cwd) => cwd.clone(),
                    None => std::env::current_dir()?,
                })
            };
            let options = ExternalListOptions {
                agent,
                scope,
                include_archived: *include_archived,
                limit: *limit as usize,
            };
            let env = EnvView::from_vars(std::env::vars_os());
            let listing =
                tokio::task::spawn_blocking(move || list_external_sessions(&env, &options))
                    .await?
                    .map_err(|error| -> Box<dyn Error> {
                        if error.is_not_found() {
                            Box::new(CliExit::new(ExitCode::NotFound, error.to_string()))
                        } else {
                            Box::new(error)
                        }
                    })?;
            if *json {
                println!("{}", serde_json::to_string(&listing)?);
            } else {
                print_listing(&listing, now_ms());
            }
            Ok(())
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

fn print_listing(listing: &ExternalSessionListing, now_ms: u64) {
    for notice in &listing.notices {
        eprintln!("notice: {}", one_line_safe(&notice.text));
    }
    print!("{}", render_listing(listing, now_ms));
}

/// The human listing: one header line, then one row per session.
pub fn render_listing(listing: &ExternalSessionListing, now_ms: u64) -> String {
    let noun = match listing.from {
        ExternalAgent::ClaudeCode => "Claude Code sessions",
        ExternalAgent::Codex => "Codex threads",
    };
    let place = match &listing.cwd {
        Some(cwd) => format!("recorded in {}", one_line_safe(&cwd.to_string_lossy())),
        None => format!("in {}", one_line_safe(listing.store.as_str())),
    };
    let bounded = "Quip stopped at its bound on how much of the store one listing reads; older sessions may not be shown.\n";
    if listing.sessions.is_empty() {
        let mut out = format!("No {noun} {place}.\n");
        if listing.bounded {
            out.push_str(bounded);
        }
        return out;
    }
    let mut out = format!("{noun} {place}, newest first:\n");
    for row in &listing.sessions {
        let mut line = format!(
            "  {:<9} {}  {}",
            relative_age(now_ms, row.modified_ms),
            row.session_id,
            row.title
                .as_deref()
                .map_or_else(|| "(untitled)".to_owned(), one_line_safe),
        );
        if listing.cwd.is_none()
            && let Some(cwd) = &row.cwd
        {
            line.push_str(&format!("  ({})", one_line_safe(cwd)));
        }
        if row.archived {
            line.push_str("  [archived]");
        }
        if row.compressed {
            line.push_str("  [compressed]");
        }
        out.push_str(&line);
        out.push('\n');
    }
    if listing.truncated {
        out.push_str("More sessions are not shown; raise --limit to see them.\n");
    }
    if listing.bounded {
        out.push_str(bounded);
    }
    out
}

/// How long ago, in the largest whole unit.
pub fn relative_age(now_ms: u64, then_ms: u64) -> String {
    let seconds = now_ms.saturating_sub(then_ms) / 1000;
    match seconds {
        0..60 => "just now".to_owned(),
        60..3_600 => format!("{}m ago", seconds / 60),
        3_600..86_400 => format!("{}h ago", seconds / 3_600),
        _ => format!("{}d ago", seconds / 86_400),
    }
}

/// Escapes every control character, including line breaks, so a row stays one
/// line and text from transcripts cannot drive the terminal.
fn one_line_safe(text: &str) -> String {
    text.chars()
        .map(|character| {
            if character.is_control() {
                character.escape_default().collect()
            } else {
                character.to_string()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_use_the_largest_whole_unit() {
        let now = 10 * 86_400_000;
        assert_eq!(relative_age(now, now), "just now");
        assert_eq!(relative_age(now, now + 5_000), "just now");
        assert_eq!(relative_age(now, now - 59_000), "just now");
        assert_eq!(relative_age(now, now - 61_000), "1m ago");
        assert_eq!(relative_age(now, now - 2 * 3_600_000), "2h ago");
        assert_eq!(relative_age(now, now - 3 * 86_400_000), "3d ago");
    }

    #[test]
    fn the_footer_says_whether_the_limit_or_the_scan_bound_hid_sessions() {
        use quip_runtime::interchange_client::{DirSource, PathLabel};
        let mut listing = ExternalSessionListing {
            kind: "external_session_list",
            from: ExternalAgent::Codex,
            store: PathLabel::new(std::path::Path::new("/s"), None),
            store_source: DirSource::Variable,
            cwd: None,
            include_archived: false,
            sessions: Vec::new(),
            truncated: false,
            bounded: true,
            redactions: 0,
            notices: Vec::new(),
        };
        assert_eq!(
            render_listing(&listing, 0),
            "No Codex threads in /s.\nQuip stopped at its bound on how much of the store one listing reads; older sessions may not be shown.\n"
        );
        listing.bounded = false;
        assert_eq!(render_listing(&listing, 0), "No Codex threads in /s.\n");
    }

    #[test]
    fn rows_escape_control_characters() {
        assert_eq!(one_line_safe("a\nb\u{1b}[31m"), "a\\nb\\u{1b}[31m");
    }
}
