//! The doctor's checks of environment snapshots: chats whose snapshot file is
//! gone, snapshots that no chat names and a purge would delete, and the
//! credentials that enabled MCP servers read from chats' snapshots. They
//! report snapshot and chat IDs, counts, and server and variable names from
//! the settings, never a name or value from a snapshot.

use super::{Report, Status};
use quip_runtime::{Client, EnvironmentStore, RuntimeError, RuntimePaths, Settings, SettingsStore};
use quip_types::*;
use std::{
    collections::BTreeMap,
    ffi::OsString,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const SNAPSHOTS: &str = "environment_snapshots";
const CREDENTIALS: &str = "mcp_credentials";
/// The chats whose snapshot is gone that the report names one by one.
const NAMED_MISSING: usize = 10;

/// Where the doctor reads the snapshots from.
pub(super) enum Source {
    /// The running daemon of these directories.
    Daemon,
    /// The journal and snapshot directory themselves, while no daemon runs.
    Offline,
}

/// Every snapshot, and the chats to refresh for those whose file is gone.
#[derive(Default)]
struct Snapshots {
    items: Vec<EnvironmentSummary>,
    missing: Vec<SnapshotHolder>,
}

pub(super) async fn check(report: &mut Report, paths: &RuntimePaths, source: Source) {
    let snapshots = match tokio::time::timeout(Duration::from_secs(8), read(paths, source)).await {
        Ok(Ok(snapshots)) => snapshots,
        Ok(Err(problem)) => {
            report.record(
                SNAPSHOTS,
                Status::Notice,
                format!("Could not list the environment snapshots: {problem}"),
            );
            return;
        }
        Err(_) => {
            report.record(
                SNAPSHOTS,
                Status::Notice,
                "Listing the environment snapshots timed out.",
            );
            return;
        }
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as TimestampMs);
    report_snapshots(report, &snapshots, now);
    // Settings that do not load were reported by `desired_settings`.
    let Some(settings) = SettingsStore::open(&paths.config)
        .and_then(|store| store.load())
        .ok()
    else {
        return;
    };
    let servers = credential_servers(&settings.settings);
    // Only root chats connect to MCP servers, and a snapshot whose file is
    // gone was reported above.
    let roots: Vec<_> = snapshots
        .items
        .iter()
        .filter(|item| item.root_sessions > 0)
        .collect();
    if servers.is_empty() || roots.is_empty() {
        return;
    }
    let store = match EnvironmentStore::open(&paths.state) {
        Ok(store) => store,
        Err(error) => {
            report.record(
                CREDENTIALS,
                Status::Notice,
                format!("Could not read the environment snapshots: {error}."),
            );
            return;
        }
    };
    // A snapshot that cannot be read is reported when its chat is used.
    let loaded = roots
        .into_iter()
        .filter_map(|item| Some((item.root_sessions, store.load(item.id).ok()?)));
    report_credentials(report, &servers, loaded);
}

async fn read(paths: &RuntimePaths, source: Source) -> Result<Snapshots, String> {
    let mut client = match source {
        Source::Daemon => Some(
            Client::connect(paths)
                .await
                .map_err(|error| format!("{error}."))?,
        ),
        Source::Offline => None,
    };
    let mut snapshots = Snapshots::default();
    let mut after = None;
    loop {
        let page = match &mut client {
            Some(client) => {
                let action = ClientAction::Environments(EnvironmentAction::List {
                    after,
                    limit: MAX_ENVIRONMENT_PAGE,
                });
                match client.request(action).await {
                    Ok(ServerResult::EnvironmentList(page)) => page,
                    Ok(_) => return Err("the daemon returned the wrong result type.".into()),
                    Err(RuntimeError::Remote(error)) => return Err(format!("{}.", error.message)),
                    Err(error) => return Err(format!("{error}.")),
                }
            }
            None => {
                let paths = paths.clone();
                tokio::task::spawn_blocking(move || {
                    quip_runtime::list_offline(&paths, after, MAX_ENVIRONMENT_PAGE)
                })
                .await
                .map_err(|_| "the listing stopped.".to_owned())?
                .map_err(|error| format!("{error}."))?
            }
        };
        snapshots.items.extend(page.items);
        snapshots.missing.extend(page.missing);
        match page.next {
            Some(next) => after = Some(next),
            None => return Ok(snapshots),
        }
    }
}

/// One warning for each chat whose snapshot is gone, up to
/// [`NAMED_MISSING`], and a line with the snapshots that no chat names and
/// that are old enough for `quip env purge` to delete.
fn report_snapshots(report: &mut Report, snapshots: &Snapshots, now: TimestampMs) {
    for missing in snapshots.missing.iter().take(NAMED_MISSING) {
        report.record(
            SNAPSHOTS,
            Status::Notice,
            format!(
                "Chat {chat} names environment snapshot {snapshot}, whose file is missing, so \
                 its tools cannot run. Run quip session refresh-env {chat} from a terminal with \
                 the environment it needs, or /env refresh in that chat.",
                chat = missing.session_id,
                snapshot = missing.environment,
            ),
        );
    }
    match snapshots.missing.len().saturating_sub(NAMED_MISSING) {
        0 => {}
        1 => report.record(
            SNAPSHOTS,
            Status::Notice,
            "1 more chat names a missing environment snapshot; quip env list lists it.",
        ),
        more => report.record(
            SNAPSHOTS,
            Status::Notice,
            format!(
                "{more} more chats name missing environment snapshots; quip env list lists them."
            ),
        ),
    }
    let cutoff = now.saturating_sub(DEFAULT_PURGE_GRACE_MS);
    let unnamed = snapshots
        .items
        .iter()
        .filter(|item| {
            item.sessions == 0 && item.archived_sessions == 0 && item.modified_at <= cutoff
        })
        .count();
    let files = count(
        snapshots.items.len(),
        "environment snapshot file",
        "environment snapshot files",
    );
    let detail = match unnamed {
        _ if snapshots.items.is_empty() => "No environment snapshot files.".into(),
        0 => format!("{files}; none that no chat names is over an hour old."),
        1 => format!(
            "{files}; 1 that no chat names was last modified over an hour ago. quip env purge \
             deletes it."
        ),
        unnamed => format!(
            "{files}; {unnamed} that no chat names were last modified over an hour ago. quip env \
             purge deletes them."
        ),
    };
    report.record(SNAPSHOTS, Status::Ok, detail);
}

/// The enabled MCP servers that read their credential from a chat's
/// environment, by name, with the variable each reads it from.
fn credential_servers(settings: &Settings) -> Vec<(&str, &str)> {
    settings
        .mcp
        .servers
        .iter()
        .filter(|(_, server)| server.enabled())
        .filter_map(|(name, server)| Some((name.as_str(), server.credential_variable()?)))
        .collect()
}

/// For each server in `servers` and the variable it reads its credential
/// from, how many root chats' snapshots in `loaded` lack it, each snapshot
/// with the number of root chats that name it. Only names from the settings
/// and counts are reported.
fn report_credentials(
    report: &mut Report,
    servers: &[(&str, &str)],
    loaded: impl IntoIterator<Item = (u32, Vec<(OsString, OsString)>)>,
) {
    // (unset, not UTF-8) chat counts by server and variable.
    let mut gaps = BTreeMap::<(&str, &str), [u32; 2]>::new();
    let mut checked = 0_u32;
    for (chats, variables) in loaded {
        checked = checked.saturating_add(chats);
        for &(name, variable) in servers {
            // The value is read only to see that it is UTF-8 text, as the
            // server's connection does.
            let slot = match variables.iter().find(|(key, _)| key == variable) {
                None => 0,
                Some((_, value)) if value.to_str().is_none() => 1,
                Some(_) => continue,
            };
            let counts = gaps.entry((name, variable)).or_default();
            counts[slot] = counts[slot].saturating_add(chats);
        }
    }
    if checked == 0 {
        return;
    }
    if gaps.is_empty() {
        report.record(
            CREDENTIALS,
            Status::Ok,
            format!(
                "The environment {} of {} {} the variables that enabled MCP servers read \
                 credentials from.",
                if checked == 1 {
                    "snapshot"
                } else {
                    "snapshots"
                },
                count(checked as usize, "chat", "chats"),
                if checked == 1 { "sets" } else { "set" },
            ),
        );
        return;
    }
    for ((server, variable), [unset, binary]) in gaps {
        if unset > 0 {
            report.record(
                CREDENTIALS,
                Status::Notice,
                format!(
                    "MCP server {server}: {variable} is not set in the environment {} of {}. Run \
                     /env refresh in {} from a terminal that sets it.",
                    if unset == 1 { "snapshot" } else { "snapshots" },
                    count(unset as usize, "chat", "chats"),
                    if unset == 1 {
                        "that chat"
                    } else {
                        "those chats"
                    },
                ),
            );
        }
        if binary > 0 {
            report.record(
                CREDENTIALS,
                Status::Notice,
                format!(
                    "MCP server {server}: {variable} is not UTF-8 text in the environment {} of \
                     {}. Run /env refresh in {} from a terminal that sets it to UTF-8 text.",
                    if binary == 1 { "snapshot" } else { "snapshots" },
                    count(binary as usize, "chat", "chats"),
                    if binary == 1 {
                        "that chat"
                    } else {
                        "those chats"
                    },
                ),
            );
        }
    }
}

/// `number` and the singular or plural noun.
fn count(number: usize, one: &str, many: &str) -> String {
    format!("{number} {}", if number == 1 { one } else { many })
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_runtime::{AuthReference, settings::McpServerSettings};
    use std::os::unix::ffi::OsStringExt;

    const HOUR: TimestampMs = 3_600_000;
    const NOW: TimestampMs = 1_800_000_000_000;

    fn empty() -> Report {
        Report {
            version: "test",
            os: "macos",
            architecture: "aarch64",
            checks: Vec::new(),
        }
    }

    fn lines(report: &Report) -> Vec<(&'static str, &'static str, &str)> {
        report
            .checks
            .iter()
            .map(|check| (check.name, check.status.label(), check.detail.as_str()))
            .collect()
    }

    fn item(sessions: u32, archived_sessions: u32, modified_at: TimestampMs) -> EnvironmentSummary {
        EnvironmentSummary {
            id: EnvironmentId::new(),
            bytes: 100,
            modified_at,
            sessions,
            root_sessions: sessions,
            archived_sessions,
        }
    }

    #[test]
    fn each_chat_whose_snapshot_is_gone_gets_the_refresh_command_and_old_unnamed_ones_are_counted()
    {
        let mut missing: Vec<_> = (0..12)
            .map(|_| SnapshotHolder {
                session_id: SessionId::new(),
                environment: EnvironmentId::new(),
            })
            .collect();
        missing.sort();
        let snapshots = Snapshots {
            items: vec![
                item(0, 0, NOW - 2 * HOUR),
                item(0, 0, NOW - HOUR / 2),
                item(0, 1, NOW - 2 * HOUR),
                item(2, 0, NOW - 2 * HOUR),
                item(0, 0, NOW - HOUR),
            ],
            missing: missing.clone(),
        };
        let mut report = empty();
        report_snapshots(&mut report, &snapshots, NOW);
        let lines = self::lines(&report);
        assert_eq!(lines.len(), 12);
        let first = &missing[0];
        assert_eq!(
            lines[0],
            (
                SNAPSHOTS,
                "notice",
                format!(
                    "Chat {chat} names environment snapshot {snapshot}, whose file is missing, \
                     so its tools cannot run. Run quip session refresh-env {chat} from a \
                     terminal with the environment it needs, or /env refresh in that chat.",
                    chat = first.session_id,
                    snapshot = first.environment,
                )
                .as_str()
            )
        );
        for (line, missing) in lines[..10].iter().zip(&missing) {
            assert!(line.2.starts_with(&format!("Chat {} ", missing.session_id)));
        }
        assert_eq!(
            lines[10],
            (
                SNAPSHOTS,
                "notice",
                "2 more chats name missing environment snapshots; quip env list lists them."
            )
        );
        assert_eq!(
            lines[11],
            (
                SNAPSHOTS,
                "ok",
                "5 environment snapshot files; 2 that no chat names were last modified over an \
                 hour ago. quip env purge deletes them."
            )
        );

        let mut report = empty();
        let mut snapshots = Snapshots {
            items: vec![item(0, 0, NOW - 2 * HOUR), item(1, 0, NOW)],
            missing: missing[..11].to_vec(),
        };
        report_snapshots(&mut report, &snapshots, NOW);
        let lines = self::lines(&report);
        assert_eq!(
            &lines[10..],
            [
                (
                    SNAPSHOTS,
                    "notice",
                    "1 more chat names a missing environment snapshot; quip env list lists it."
                ),
                (
                    SNAPSHOTS,
                    "ok",
                    "2 environment snapshot files; 1 that no chat names was last modified over \
                     an hour ago. quip env purge deletes it."
                ),
            ]
        );
        snapshots.items.clear();
        snapshots.items.push(item(1, 0, 0));
        snapshots.missing.clear();
        let mut report = empty();
        report_snapshots(&mut report, &snapshots, NOW);
        assert_eq!(
            self::lines(&report),
            [(
                SNAPSHOTS,
                "ok",
                "1 environment snapshot file; none that no chat names is over an hour old."
            )]
        );
        let mut report = empty();
        report_snapshots(&mut report, &Snapshots::default(), NOW);
        assert_eq!(
            self::lines(&report),
            [(SNAPSHOTS, "ok", "No environment snapshot files.")]
        );
    }

    fn http(enabled: bool, auth: AuthReference) -> McpServerSettings {
        McpServerSettings::StreamableHttp {
            enabled,
            url: "https://catalog.example/mcp".into(),
            auth: Some(auth),
        }
    }

    fn environment(name: &str) -> AuthReference {
        AuthReference::Environment { name: name.into() }
    }

    fn snapshot(variables: &[(&str, OsString)]) -> Vec<(OsString, OsString)> {
        variables
            .iter()
            .map(|(name, value)| (OsString::from(name), value.clone()))
            .collect()
    }

    #[test]
    fn credentials_missing_from_root_chats_snapshots_are_named_by_server_and_variable() {
        let mut settings = Settings::default();
        let servers = &mut settings.mcp.servers;
        servers.insert("catalog".into(), http(true, environment("CATALOG_TOKEN")));
        servers.insert("off".into(), http(false, environment("OFF_TOKEN")));
        servers.insert(
            "filed".into(),
            http(
                true,
                AuthReference::File {
                    path: "/private/token".into(),
                },
            ),
        );
        servers.insert("search".into(), http(true, environment("SEARCH_TOKEN")));
        let servers = credential_servers(&settings);
        assert_eq!(
            servers,
            [("catalog", "CATALOG_TOKEN"), ("search", "SEARCH_TOKEN")]
        );
        let secret = OsString::from("doctor-private-value");
        let binary = OsString::from_vec(vec![0xff, b'x']);
        let mut report = empty();
        report_credentials(
            &mut report,
            &servers,
            [
                (
                    2,
                    snapshot(&[
                        ("CATALOG_TOKEN", secret.clone()),
                        ("SEARCH_TOKEN", secret.clone()),
                    ]),
                ),
                (1, snapshot(&[("SEARCH_TOKEN", secret.clone())])),
                (3, snapshot(&[("CATALOG_TOKEN", binary)])),
            ],
        );
        assert_eq!(
            lines(&report),
            [
                (
                    CREDENTIALS,
                    "notice",
                    "MCP server catalog: CATALOG_TOKEN is not set in the environment snapshot of \
                     1 chat. Run /env refresh in that chat from a terminal that sets it."
                ),
                (
                    CREDENTIALS,
                    "notice",
                    "MCP server catalog: CATALOG_TOKEN is not UTF-8 text in the environment \
                     snapshots of 3 chats. Run /env refresh in those chats from a terminal that \
                     sets it to UTF-8 text."
                ),
                (
                    CREDENTIALS,
                    "notice",
                    "MCP server search: SEARCH_TOKEN is not set in the environment snapshots of \
                     3 chats. Run /env refresh in those chats from a terminal that sets it."
                ),
            ]
        );
        assert!(
            report
                .checks
                .iter()
                .all(|check| !check.detail.contains("doctor-private-value"))
        );

        let mut report = empty();
        report_credentials(
            &mut report,
            &servers,
            [(
                1,
                snapshot(&[("CATALOG_TOKEN", secret.clone()), ("SEARCH_TOKEN", secret)]),
            )],
        );
        assert_eq!(
            lines(&report),
            [(
                CREDENTIALS,
                "ok",
                "The environment snapshot of 1 chat sets the variables that enabled MCP servers \
                 read credentials from."
            )]
        );
        // Nothing checked, nothing said.
        let mut report = empty();
        report_credentials(&mut report, &servers, []);
        assert!(report.checks.is_empty());
    }
}
