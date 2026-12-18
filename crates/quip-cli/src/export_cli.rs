//! `quip session export`: HTML and JSONL files, and with `--to` new Claude
//! Code sessions and Codex threads.

use crate::{
    ExportFormat,
    exit::{CliExit, ExitCode},
    export_destination,
    external_cli::ExternalSource,
};
use clap::Args;
use quip_runtime::{
    RuntimePaths,
    interchange_client::{
        EnvView, ExternalAgent, ExternalExportError, ExternalExportOptions,
        ExternalExportRequestOptions, ProcessSpawner, ResolvedExport, WrittenExport,
        close_external_export, export_report, prepare_external_export, resolve_export_target,
        resume_command, write_external_export,
    },
};
use quip_types::*;
use std::{
    error::Error,
    io::{BufRead, IsTerminal, Write},
    path::PathBuf,
    sync::OnceLock,
};

/// Shown after the options by `quip session export --help`.
pub const AFTER_HELP: &str = "\
Examples:
  quip session export CHAT ./chat.html
  quip session export CHAT --to claude --dry-run
  quip session export CHAT --to antigravity --budget-tokens 32000 --dry-run
  quip session export \"$QUIP_SESSION_ID\" --to codex --yes --json

With --to antigravity, choose how many tokens to reserve for the history with
--budget-tokens. Quip writes a private Markdown file in the current folder.
Select it from Antigravity's @ menu and give the new chat a fresh instruction.
Quip never launches Antigravity or uploads the file.

With --to claude or --to codex, Quip sizes the history for the model Claude Code or Codex would use
in the current folder (--model names another) and writes a new session for that
folder, keeping the newest turns and summarizing the rest within half the
usable window unless --fill or --budget-tokens says otherwise. Nothing existing
is changed. It prints the command that resumes the session; Quip never runs it.

Exit codes for --to: 0 written (or the identical file was already there), 1 an
error, such as another file with the same name, 2 usage, 3 the target cannot be
used or the chat cannot be exported, 6 confirmation needed without a terminal
(pass --yes, or --dry-run to preview), 7 store or chat not found, 8 no daemon
is running.";

#[derive(Args, Clone, Debug, PartialEq)]
pub struct ExportArgs {
    /// The chat's full id. Inside a chat it is in `$QUIP_SESSION_ID`.
    pub id: SessionId,
    /// Destination file. A `.jsonl` extension selects JSONL.
    #[arg(conflicts_with = "to")]
    pub path: Option<PathBuf>,
    /// The file format, when the destination's extension does not say.
    #[arg(long, value_enum, conflicts_with = "to")]
    pub format: Option<ExportFormat>,
    /// Write a new Claude Code session, Codex thread or Antigravity handoff file.
    #[arg(long, value_enum)]
    pub to: Option<ExternalSource>,
    /// The model to size the export for. A Claude Code export also records
    /// it on its messages.
    #[arg(long, requires = "to")]
    pub model: Option<String>,
    /// Export the branch ending at this node instead of the active branch.
    #[arg(long, requires = "to")]
    pub node: Option<NodeId>,
    /// The most tokens the exported history may use.
    #[arg(long, requires = "to", value_parser = clap::value_parser!(u64).range(1..))]
    pub budget_tokens: Option<u64>,
    /// The share of the target's usable context the exported history may
    /// fill, from 0.2 to 0.95.
    #[arg(long, requires = "to")]
    pub fill: Option<f64>,
    /// Codex: stamp this configured provider instead of the one Codex
    /// resolves.
    #[arg(long, requires = "to")]
    pub codex_provider: Option<String>,
    /// Plan and report without writing anything.
    #[arg(long, requires = "to")]
    pub dry_run: bool,
    /// Write the file without asking.
    #[arg(long, requires = "to")]
    pub yes: bool,
    /// Print one JSON object.
    #[arg(long, requires = "to")]
    pub json: bool,
}

/// The local UTC offset, read before any thread starts: the C library's
/// time zone functions are not safe to call once other threads run.
static LOCAL_OFFSET: OnceLock<i32> = OnceLock::new();

/// Reads the local UTC offset for Codex file names. Call it before the
/// async runtime starts; an unknown offset is UTC.
pub fn capture_local_offset() {
    let offset = time::UtcOffset::current_local_offset()
        .map(time::UtcOffset::whole_seconds)
        .unwrap_or(0);
    let _ = LOCAL_OFFSET.set(offset);
}

fn usage(message: impl Into<String>) -> Box<dyn Error> {
    Box::new(CliExit::new(ExitCode::Usage, message))
}

fn export_error(error: ExternalExportError) -> Box<dyn Error> {
    let code = if error.is_not_found() {
        ExitCode::NotFound
    } else if error.is_refused() {
        ExitCode::Blocked
    } else {
        ExitCode::Error
    };
    Box::new(CliExit::new(code, error.to_string()))
}

pub async fn run(paths: &RuntimePaths, args: ExportArgs) -> Result<(), Box<dyn Error>> {
    let Some(to) = args.to else {
        let mut client = crate::exit::connect(paths).await?;
        let (path, format) = export_destination(args.id, args.path, args.format);
        let exported = quip_runtime::export_session(&mut client, args.id, format, &path).await?;
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "session_id": args.id,
                "format": format,
                "path": exported.path,
                "bytes": exported.bytes,
                "sha256": exported.sha256,
            }))?
        );
        return Ok(());
    };
    let agent = ExternalAgent::from(to);
    if agent != ExternalAgent::Codex && args.codex_provider.is_some() {
        return Err(usage("--codex-provider applies to --to codex"));
    }
    let handoff = agent == ExternalAgent::Antigravity;
    if handoff && (args.model.is_some() || args.fill.is_some() || args.budget_tokens.is_none()) {
        return Err(usage(
            "The Antigravity handoff needs --budget-tokens instead of --model or --fill.",
        ));
    }
    let policy = FitPolicy::with_fill(args.fill.unwrap_or(0.5), args.budget_tokens)
        .ok_or_else(|| usage("--fill must be from 0.2 to 0.95"))?;
    let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    if !args.dry_run && !args.yes && !interactive {
        return Err(Box::new(CliExit::new(
            ExitCode::ChoiceNeeded,
            if handoff {
                "Writing the private Markdown file requires confirmation. Pass --yes to write it or --dry-run to preview.".to_owned()
            } else {
                format!(
                    "exporting writes a new {} session and needs confirmation; pass --yes to export, or --dry-run to preview",
                    agent.display_name()
                )
            },
        )));
    }
    let options = ExternalExportOptions {
        agent,
        model: args.model.clone(),
        codex_provider: args.codex_provider.clone(),
        utc_offset_seconds: LOCAL_OFFSET.get().copied().unwrap_or(0),
    };
    let here = std::env::current_dir()?;
    let env = EnvView::from_vars(std::env::vars_os());
    let resolve_paths = paths.clone();
    let budget = args.budget_tokens;
    let resolved = tokio::task::spawn_blocking(move || {
        if handoff {
            return quip_runtime::interchange_client::antigravity_target(
                &here,
                budget.expect("checked the handoff budget"),
            );
        }
        let spawner = ProcessSpawner::new(std::env::temp_dir());
        resolve_export_target(&env, &options, &here, &resolve_paths, &spawner)
    })
    .await?
    .map_err(export_error)?;
    // A process of the chat itself (the skill's `bash` call) names it in
    // QUIP_SESSION_ID: the step it runs in is then this export.
    let from_chat = std::env::var_os(quip_tools::SESSION_ID_VARIABLE)
        .is_some_and(|id| id.to_str() == Some(args.id.to_string().as_str()));
    let request = ExternalExportRequestOptions {
        session_id: args.id,
        node: args.node,
        policy,
        command_id: CommandId::new(),
        created_at: quip_runtime::now_ms(),
        from_chat,
    };
    let mut client = crate::exit::connect(paths).await?;
    let prepared = prepare_external_export(&mut client, &resolved, request, args.dry_run)
        .await
        .map_err(export_error)?;
    if args.dry_run {
        return report(&args, &resolved, &prepared, None);
    }
    if !args.yes {
        describe(&resolved, &prepared);
        if !confirm(agent)? {
            let _ = close_external_export(&mut client).await;
            eprintln!("Not exported.");
            return Ok(());
        }
    }
    let written = write_external_export(&mut client, &resolved, &prepared)
        .await
        .map_err(export_error)?;
    report(&args, &resolved, &prepared, Some(&written))
}

fn confirm(agent: ExternalAgent) -> Result<bool, Box<dyn Error>> {
    if agent == ExternalAgent::Antigravity {
        eprint!("Write this private Markdown file? [y/N] ");
    } else {
        eprint!("Write this {} session? [y/N] ", agent.display_name());
    }
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes" | "Yes"))
}

/// Names and labels from configuration can hold terminal escapes; show
/// them inert.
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

fn describe(resolved: &ResolvedExport, prepared: &ExternalExportPrepared) {
    if prepared.agent == ExternalAgent::Antigravity {
        eprintln!("Antigravity handoff file {}", safe(&prepared.file_name));
    } else {
        eprintln!(
            "{} session {} ({})",
            prepared.agent.display_name(),
            prepared.external_session_id,
            safe(&prepared.file_name)
        );
    }
    eprintln!(
        "  model {} ({}); about {} of {} tokens; {} turns{}",
        safe(&resolved.model),
        safe(&resolved.model_source),
        prepared.fit.estimated_tokens,
        prepared.fit.budget_tokens,
        prepared.turns,
        if prepared.condensed {
            ", condensed"
        } else {
            ""
        }
    );
    if let Some(provider) = &resolved.provider {
        eprintln!("  provider: {}", safe(&provider.choice.id));
    }
    eprintln!(
        "  folder: {}; {} redactions",
        safe(&resolved.cwd),
        prepared.redactions
    );
    for warning in &resolved.warnings {
        eprintln!("warning: {}", safe(warning));
    }
    for notice in resolved
        .notices
        .iter()
        .map(|notice| notice.text.as_str())
        .chain(prepared.notices.iter().map(String::as_str))
    {
        eprintln!("notice: {}", safe(notice));
    }
}

fn report(
    args: &ExportArgs,
    resolved: &ResolvedExport,
    prepared: &ExternalExportPrepared,
    written: Option<&WrittenExport>,
) -> Result<(), Box<dyn Error>> {
    if args.json {
        let report = export_report(args.id, resolved, prepared, written);
        println!("{}", serde_json::to_string(&report)?);
        return Ok(());
    }
    if args.yes || written.is_none() {
        describe(resolved, prepared);
    }
    let Some(written) = written else {
        println!("Dry run: nothing was written.");
        return Ok(());
    };
    if written.written {
        println!("Exported to {}.", safe(&written.path.to_string_lossy()));
    } else {
        println!(
            "Already exported to {}; nothing was written.",
            safe(&written.path.to_string_lossy())
        );
    }
    if prepared.agent == ExternalAgent::Antigravity {
        println!("In Antigravity, select this file from the @ menu and give a new instruction.");
        return Ok(());
    }
    let resume = resume_command(resolved, prepared, Some(written));
    println!(
        "Resume with: cd {} && {}",
        shell_words::quote(&resolved.cwd),
        shell_words::join(&resume)
    );
    Ok(())
}
