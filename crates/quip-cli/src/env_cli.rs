//! `quip env`: the environment snapshots in the state directory as a whole.
//!
//! A chat's environment lives in a private snapshot file that the chat names
//! by ID. A refresh leaves the chat's previous snapshot behind, and a refresh,
//! fork or import whose outcome stayed unknown keeps the one captured for it;
//! `quip env purge` deletes those no chat names once they are older than a
//! grace period. No snapshot is opened, and the report names deleted
//! snapshots by ID only.

use crate::exit::{CliExit, ExitCode};
use clap::{Args, Subcommand};
use quip_runtime::{Client, RuntimeError, RuntimePaths};
use quip_types::*;
use std::error::Error;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub const PURGE_HELP: &str = "\
Deletes the environment snapshots that no chat names, deleted and agent chats \
included, once they were last modified longer ago than --older-than, and the \
temporary files of interrupted captures after the same time. A refresh leaves \
the chat's previous snapshot behind, and a refresh, fork or import whose \
outcome stayed unknown keeps the one captured for it. Newer files are kept, \
since a client may be about to name the snapshot it just wrote; so are files \
dated in the future and any file that is not a private snapshot of this user.

The running daemon purges, and a running turn keeps the environment it \
started with. --offline purges while no daemon runs instead, holding the \
state directory so none starts meanwhile. It is refused while one runs, and \
while the journal is missing or empty, since it cannot then tell which \
snapshots chats name. --dry-run deletes nothing.

Prints a JSON report: the IDs of the deleted snapshots, and how many \
temporary files were removed and how many files were kept because a chat \
names them, because they are recent, or because they are not private snapshot \
files. No snapshot's contents and no other file's name are shown. A file that \
cannot be deleted is kept and counted as failed while the others go; the \
command then exits 1 after the report.";

/// What a command that needs the daemon reports when none runs.
const NO_DAEMON: &str = "quip daemon is unavailable; start it, or run `quip env purge --offline`";

#[derive(Subcommand)]
pub enum EnvAction {
    /// Delete environment snapshots that no chat names, once they are old enough.
    #[command(after_long_help = PURGE_HELP)]
    Purge(PurgeArgs),
}

#[derive(Args, Debug)]
pub struct PurgeArgs {
    /// Keep files modified more recently than this, such as 90m, 1h or 2d; at least 5m.
    #[arg(long, value_name = "AGE", default_value = "1h", value_parser = parse_age)]
    pub older_than: u64,
    /// Report what would be deleted, and delete nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Purge while no daemon runs, without starting one.
    #[arg(long)]
    pub offline: bool,
}

pub async fn run(paths: &RuntimePaths, action: EnvAction) -> Result<()> {
    match action {
        EnvAction::Purge(args) => purge(paths, args).await,
    }
}

async fn purge(paths: &RuntimePaths, args: PurgeArgs) -> Result<()> {
    let (grace_ms, dry_run) = (args.older_than, args.dry_run);
    let report = if args.offline {
        let paths = paths.clone();
        tokio::task::spawn_blocking(move || quip_runtime::purge_offline(&paths, grace_ms, dry_run))
            .await??
    } else {
        let mut client = connect(paths).await?;
        let action = ClientAction::Environments(EnvironmentAction::Purge { grace_ms, dry_run });
        match client.request(action).await {
            Ok(ServerResult::EnvironmentPurge(report)) => report,
            Ok(_) => return Err("daemon returned the wrong result type".into()),
            Err(RuntimeError::Remote(error)) => return Err(refusal(error)),
            Err(error) => return Err(error.into()),
        }
    };
    println!("{}", serde_json::to_string_pretty(&report)?);
    match report.failed {
        0 => Ok(()),
        failed => Err(CliExit::new(ExitCode::Error, not_deleted(paths, failed)).into()),
    }
}

/// Why a purge that deleted what it could exits 1.
fn not_deleted(paths: &RuntimePaths, failed: u32) -> String {
    let (files, verb) = if failed == 1 {
        ("file", "was")
    } else {
        ("files", "were")
    };
    format!(
        "{failed} {files} in {} could not be deleted and {verb} kept; check their permissions \
         and flags, then purge again",
        paths.state.join("environments").display()
    )
}

/// Connect to the running daemon. With none running, the error also names
/// the offline purge.
async fn connect(paths: &RuntimePaths) -> Result<Client> {
    Client::connect(paths).await.map_err(|error| {
        let no_daemon = crate::exit::is_no_daemon(&error);
        let error = crate::exit::connect_error(paths, error);
        if no_daemon && error.to_string() == crate::exit::NO_DAEMON {
            CliExit::new(ExitCode::Unreachable, NO_DAEMON).into()
        } else {
            error
        }
    })
}

/// A daemon's refusal: 3 when the request cannot be used, as by a daemon
/// that cannot read it, 1 when the daemon is busy or failed.
fn refusal(error: ProtocolError) -> Box<dyn Error> {
    let code = match error.code {
        ErrorCode::NotFound => ExitCode::NotFound,
        ErrorCode::InvalidRequest | ErrorCode::Conflict | ErrorCode::VersionMismatch => {
            ExitCode::Blocked
        }
        ErrorCode::Busy | ErrorCode::Internal => ExitCode::Error,
    };
    CliExit::new(code, error.message).into()
}

/// An age such as `90s`, `5m`, `1h30m` or `2d`, in milliseconds, of at
/// least five minutes.
fn parse_age(text: &str) -> std::result::Result<u64, String> {
    const USAGE: &str = "give a number and a unit (s, m, h or d), such as 90m, 1h or 2d";
    let mut total: u64 = 0;
    let mut rest = text;
    if rest.is_empty() {
        return Err(USAGE.into());
    }
    while !rest.is_empty() {
        let digits = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        if digits == 0 || digits == rest.len() {
            return Err(USAGE.into());
        }
        let number: u64 = rest[..digits].parse().map_err(|_| USAGE.to_owned())?;
        let unit = rest[digits..].chars().next().expect("a unit follows");
        let scale: u64 = match unit {
            's' => 1_000,
            'm' => 60_000,
            'h' => 3_600_000,
            'd' => 86_400_000,
            _ => return Err(USAGE.into()),
        };
        total = number
            .checked_mul(scale)
            .and_then(|part| total.checked_add(part))
            .ok_or_else(|| "the age is too large".to_owned())?;
        rest = &rest[digits + unit.len_utf8()..];
    }
    if total < MIN_PURGE_GRACE_MS {
        return Err(
            "must be at least 5m, since a client may be about to name a newer snapshot".into(),
        );
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_take_units_and_have_a_floor_of_five_minutes() {
        assert_eq!(parse_age("1h"), Ok(DEFAULT_PURGE_GRACE_MS));
        assert_eq!(parse_age("5m"), Ok(MIN_PURGE_GRACE_MS));
        assert_eq!(parse_age("300s"), Ok(300_000));
        assert_eq!(parse_age("1h30m"), Ok(5_400_000));
        assert_eq!(parse_age("2d"), Ok(172_800_000));
        for short in ["299s", "4m", "0h"] {
            assert!(
                parse_age(short)
                    .unwrap_err()
                    .starts_with("must be at least 5m")
            );
        }
        for malformed in ["", "1", "h", "1x", "1 h", "-1h", "1h30", "1.5h", "1H"] {
            assert!(
                parse_age(malformed)
                    .unwrap_err()
                    .starts_with("give a number"),
                "{malformed}"
            );
        }
        assert_eq!(
            parse_age("99999999999999999d"),
            Err("the age is too large".into())
        );
    }

    #[test]
    fn the_default_age_is_an_hour() {
        use clap::Parser;
        #[derive(Parser)]
        struct Command {
            #[command(subcommand)]
            action: EnvAction,
        }
        let Command {
            action: EnvAction::Purge(args),
        } = Command::try_parse_from(["env", "purge"]).unwrap();
        assert_eq!(args.older_than, DEFAULT_PURGE_GRACE_MS);
        assert!(!args.dry_run && !args.offline);
        let error = Command::try_parse_from(["env", "purge", "--older-than", "1m"])
            .err()
            .unwrap();
        assert_eq!(error.kind(), clap::error::ErrorKind::ValueValidation);
    }
}
