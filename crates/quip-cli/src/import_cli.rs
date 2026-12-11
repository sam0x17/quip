//! `quip session import`: Quip exports and version 3 sessions, and with `--from`
//! (or a file that is one) Claude Code sessions and Codex rollouts.

use crate::{
    exit::{CliExit, ExitCode},
    external_cli::ExternalSource,
};
use clap::{Args, ValueEnum};
use quip_runtime::{
    Client, RuntimePaths,
    interchange_client::{
        EnvView, ExternalAgent, ForeignImportError, ForeignImportOptions, ForeignSource,
        ForeignUpload, capture_import_environment, close_foreign_import, commit_foreign_import,
        discard_import_environment, import_report, prepare_foreign_import, sniff_transcript,
        stage_foreign_import,
    },
};
use quip_types::*;
use serde_json::Value;
use std::{
    error::Error,
    io::{BufRead, IsTerminal, Write},
    path::PathBuf,
};

/// Shown after the options by `quip session import --help`.
pub const AFTER_HELP: &str = "\
Examples:
  quip session import --from claude --latest --dry-run --json
  quip session import --from claude --session-id ID --yes
  quip session import --from codex --session-id THREAD_ID --use-recorded-cwd --yes
  quip session import ./export.jsonl

A Claude Code session or Codex thread becomes a new chat. Its history is fitted
to that chat's context window: the newest turns stay in full, older ones lose
their tool activity or are only listed in a summary, within half the usable
window unless --fill or --budget-tokens says otherwise. Nothing in it runs, and
the original file is not changed. Importing the same file again returns the
same chat.

Exit codes for --from: 0 done, 1 error, 2 usage, 3 refused (a limit, or the
recorded folder does not match the transcript), 6 confirmation needed without a
terminal (pass --yes, or --dry-run to preview), 7 store, session or file not
found, 8 no daemon is running.";

#[derive(Args, Clone, Debug, PartialEq)]
pub struct ImportArgs {
    /// A Quip JSONL export, a version 3 session, a Claude Code session or a
    /// Codex rollout (`.jsonl` or `.jsonl.zst`).
    pub path: Option<PathBuf>,
    /// Directory the chat runs in. Defaults to the recorded directory when it
    /// exists here (Quip and version 3 sessions) or is this one (Claude Code and Codex),
    /// otherwise the current directory.
    #[arg(long, conflicts_with = "use_recorded_cwd")]
    pub cwd: Option<PathBuf>,
    /// Import a Claude Code session or a Codex thread.
    #[arg(long, value_enum)]
    pub from: Option<ExternalSource>,
    /// The Claude session id or Codex thread id to import.
    #[arg(long, requires = "from", conflicts_with_all = ["path", "latest"])]
    pub session_id: Option<String>,
    /// Import the newest session recorded in this folder.
    #[arg(long, requires = "from", conflicts_with = "path")]
    pub latest: bool,
    /// Run the chat in the folder the transcript records.
    #[arg(long)]
    pub use_recorded_cwd: bool,
    /// Whether to fit the history to the new chat's context.
    #[arg(long, value_enum, default_value_t = FitArg::Auto)]
    pub fit: FitArg,
    /// The most tokens the fitted history may use.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    pub budget_tokens: Option<u64>,
    /// The share of the chat's usable context the fitted history may fill,
    /// from 0.2 to 0.95.
    #[arg(long)]
    pub fill: Option<f64>,
    /// Convert and report without creating a chat.
    #[arg(long)]
    pub dry_run: bool,
    /// Create the chat without asking.
    #[arg(long)]
    pub yes: bool,
    /// Print one JSON object.
    #[arg(long)]
    pub json: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum FitArg {
    /// Add a checkpoint when the history does not fit.
    Auto,
    /// Import as is; compaction handles the first turn.
    None,
}

impl ImportArgs {
    fn foreign_only(&self) -> Option<&'static str> {
        if self.use_recorded_cwd {
            Some("--use-recorded-cwd")
        } else if self.fit != FitArg::Auto {
            Some("--fit")
        } else if self.budget_tokens.is_some() {
            Some("--budget-tokens")
        } else if self.fill.is_some() {
            Some("--fill")
        } else if self.dry_run {
            Some("--dry-run")
        } else {
            None
        }
    }
}

fn usage(message: impl Into<String>) -> Box<dyn Error> {
    Box::new(CliExit::new(ExitCode::Usage, message))
}

fn foreign_error(error: ForeignImportError) -> Box<dyn Error> {
    let code = if error.is_not_found() {
        ExitCode::NotFound
    } else if error.is_refused() {
        ExitCode::Blocked
    } else {
        ExitCode::Error
    };
    Box::new(CliExit::new(code, error.to_string()))
}

/// Which agent wrote the file a plain `quip session import FILE` names, if
/// either did.
fn sniffed(args: &ImportArgs) -> Option<ExternalAgent> {
    let path = args.path.as_ref()?;
    let canonical = std::fs::canonicalize(path).ok()?;
    sniff_transcript(&canonical).ok().flatten()
}

pub async fn run(paths: &RuntimePaths, args: ImportArgs) -> Result<(), Box<dyn Error>> {
    let agent = match args.from {
        Some(from) => ExternalAgent::from(from),
        None => match sniffed(&args) {
            Some(agent) => agent,
            None => {
                if let Some(flag) = args.foreign_only() {
                    return Err(usage(format!(
                        "{flag} applies to Claude Code and Codex imports; add --from claude or --from codex"
                    )));
                }
                let Some(path) = &args.path else {
                    return Err(usage("name a file to import, or pass --from"));
                };
                let mut client = crate::exit::connect(paths).await?;
                let receipt =
                    quip_runtime::import_session(&mut client, paths, path, args.cwd.as_deref())
                        .await?;
                // The receipt names the format as clients show it, not by its
                // wire name.
                let mut shown = serde_json::to_value(&receipt)?;
                shown["format"] = receipt.format.name().into();
                println!("{}", serde_json::to_string_pretty(&shown)?);
                return Ok(());
            }
        },
    };
    let source = match (&args.path, &args.session_id, args.latest) {
        (Some(path), None, false) => ForeignSource::Path(path.clone()),
        (None, Some(id), false) => ForeignSource::SessionId(id.clone()),
        (None, None, true) => ForeignSource::Latest,
        _ => {
            return Err(usage(
                "name one session: a FILE, --session-id ID or --latest",
            ));
        }
    };
    let policy = FitPolicy::with_fill(args.fill.unwrap_or(0.5), args.budget_tokens)
        .ok_or_else(|| usage("--fill must be from 0.2 to 0.95"))?;
    let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    if !args.dry_run && !args.yes && !interactive {
        return Err(Box::new(CliExit::new(
            ExitCode::ChoiceNeeded,
            "importing creates a chat and needs confirmation; pass --yes to import, or --dry-run to preview",
        )));
    }
    let options = ForeignImportOptions {
        agent,
        source,
        cwd: args.cwd.clone(),
        use_recorded_cwd: args.use_recorded_cwd,
        fit: match args.fit {
            FitArg::Auto => FitMode::Auto,
            FitArg::None => FitMode::None,
        },
        policy,
    };
    let here = std::env::current_dir()?;
    let env = EnvView::from_vars(std::env::vars_os());
    let upload = tokio::task::spawn_blocking(move || prepare_foreign_import(&env, &options, &here))
        .await?
        .map_err(foreign_error)?;
    let mut client = crate::exit::connect(paths).await?;
    if args.dry_run {
        let preview = stage_foreign_import(&mut client, &upload, None)
            .await
            .map_err(foreign_error)?;
        let _ = close_foreign_import(&mut client).await;
        report(&args, &upload, &preview, None)?;
        return Ok(());
    }
    // The new chat's snapshot is captured first so its credential values are
    // redacted from the converted history.
    let environment = capture_import_environment(paths)?;
    let result = import(&mut client, &args, &upload, environment, interactive).await;
    let keep = matches!(&result, Ok(Some(receipt)) if receipt.applied);
    if !keep {
        let _ = discard_import_environment(paths, environment);
    }
    match result {
        Ok(Some(_)) => Ok(()),
        Ok(None) => {
            eprintln!("Not imported.");
            Ok(())
        }
        Err(error) => Err(error),
    }
}

async fn import(
    client: &mut Client,
    args: &ImportArgs,
    upload: &ForeignUpload,
    environment: EnvironmentId,
    interactive: bool,
) -> Result<Option<ForeignImportReceipt>, Box<dyn Error>> {
    let preview = stage_foreign_import(client, upload, Some(environment))
        .await
        .map_err(foreign_error)?;
    if !args.yes {
        describe(upload, &preview);
        if !interactive || !confirm(&preview)? {
            let _ = close_foreign_import(client).await;
            return Ok(None);
        }
    }
    let receipt = commit_foreign_import(client, &preview, Some(environment))
        .await
        .map_err(foreign_error)?;
    report(args, upload, &preview, Some(&receipt))?;
    Ok(Some(receipt))
}

fn confirm(preview: &ForeignImportPreview) -> Result<bool, Box<dyn Error>> {
    let question = match preview.status {
        ReimportStatus::Unchanged { .. } => "Open the existing chat? [y/N] ",
        _ => "Import as a new chat? [y/N] ",
    };
    eprint!("{question}");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes" | "Yes"))
}

/// Text from a transcript can hold terminal escapes; show it inert.
fn safe(text: &str) -> String {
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

fn describe(upload: &ForeignUpload, preview: &ForeignImportPreview) {
    let title = preview
        .title
        .as_deref()
        .map(|title| format!(": {}", safe(title)))
        .unwrap_or_default();
    eprintln!(
        "{} session {} ({}){title}",
        preview.agent.display_name(),
        safe(&preview.external_session_id),
        safe(&preview.source_file)
    );
    eprintln!(
        "  {} turns; {} entries from turn {}; {} redactions",
        preview.turns, preview.entries, preview.materialized_from_turn, preview.redactions
    );
    eprintln!(
        "  findings: {} info, {} lossy, {} structural{}",
        preview.findings.info,
        preview.findings.lossy,
        preview.findings.structural,
        if preview.read_only {
            " (read-only)"
        } else {
            ""
        }
    );
    if let Some(fit) = &preview.fit {
        eprintln!(
            "  fit: about {} of {} tokens",
            fit.estimated_tokens, fit.budget_tokens
        );
    }
    eprintln!("  folder: {}", safe(&preview.cwd));
    for notice in upload
        .notices
        .iter()
        .map(|notice| notice.text.as_str())
        .chain(preview.notices.iter().map(String::as_str))
    {
        eprintln!("notice: {}", safe(notice));
    }
}

fn report(
    args: &ImportArgs,
    upload: &ForeignUpload,
    preview: &ForeignImportPreview,
    receipt: Option<&ForeignImportReceipt>,
) -> Result<(), Box<dyn Error>> {
    let report = import_report(upload, preview, receipt);
    if args.json {
        println!("{}", serde_json::to_string(&report)?);
        return Ok(());
    }
    if args.yes || receipt.is_none() {
        describe(upload, preview);
    }
    match (receipt, &report["chat_id"]) {
        (Some(receipt), _) if receipt.applied => {
            println!(
                "Imported as chat {}. Resume with: quip --session {}",
                receipt.session.id, receipt.session.id
            );
        }
        (Some(receipt), _) => println!(
            "Already imported as chat {}. Resume with: quip --session {}",
            receipt.session.id, receipt.session.id
        ),
        (None, Value::String(chat)) => {
            println!("Dry run: these bytes are already chat {chat}; nothing was created.")
        }
        (None, _) => println!("Dry run: nothing was created."),
    }
    Ok(())
}
