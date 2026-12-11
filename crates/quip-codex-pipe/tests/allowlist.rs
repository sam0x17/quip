//! The closed method set, checked on the crate's source (CP §15.2): no code
//! can address the daemon's other endpoints or name a method outside the
//! allowlist, so none can read credentials, log in or out, resume or fork the
//! user's threads, or write their config.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use quip_codex_pipe::{METHODS, OPTED_OUT_NOTIFICATIONS, UPGRADE_PATH};

/// CP §15.2's allowlist: the requests, then the notification.
const ALLOWLIST: [&str; 9] = [
    "initialize",
    "account/read",
    "modelProvider/list",
    "thread/start",
    "thread/inject_items",
    "turn/start",
    "turn/interrupt",
    "thread/unsubscribe",
    "initialized",
];

/// What the daemon sends that the client reads: its notifications, and its
/// one request the client serves.
const INBOUND: &[&str] = &[
    "account/updated",
    "account/rateLimits/updated",
    "turn/started",
    "turn/completed",
    "item/agentMessage/delta",
    "item/reasoning/summaryTextDelta",
    "item/reasoning/textDelta",
    "rawResponseItem/completed",
    "rawResponse/completed",
    "thread/tokenUsage/updated",
    "mcpServer/startupStatus/updated",
    "model/rerouted",
    "thread/closed",
    "item/tool/call",
];

/// Quoted text that looks like a method name and isn't one.
const NOT_METHODS: &[&str] = &["i/o"];

/// Names no source may contain, in any form: the daemon's other endpoints,
/// credential reads, login state, thread history, config writes, and
/// execution.
const FORBIDDEN: &[&str] = &[
    "/daemon",
    "shutdown\"",
    "getAuthStatus",
    "includeToken",
    "config/read",
    "config/value",
    "config/batchWrite",
    "account/login",
    "account/logout",
    "chatgptAuthTokens",
    "thread/resume",
    "thread/fork",
    "thread/compact",
    "thread/rollback",
    "thread/revert",
    // Prefixes of opted-out notifications, so matched with their quote.
    "thread/read\"",
    "thread/list\"",
    "thread/archive\"",
    "thread/unarchive\"",
    "thread/metadata",
    "externalAgentConfig",
    "mcpServerStatus",
    "mcpServer/oauth",
    "command/exec",
    "process/spawn",
    "\"fs/read",
    "\"fs/write",
    "\"fs/create",
    "\"fs/remove",
    "\"fs/copy",
    "\"fs/watch",
    "\"fs/getMetadata",
    "auth.json",
    "modelProvider/config",
    "modelProvider/default",
    "skills/config",
    "plugin/install",
    "experimentalFeature/enablement",
    "feedback/upload",
];

fn sources() -> Vec<(PathBuf, String)> {
    fn walk(dir: &Path, out: &mut Vec<(PathBuf, String)>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(&path, out);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                let text = std::fs::read_to_string(&path).unwrap();
                out.push((path, text));
            }
        }
    }
    let mut out = Vec::new();
    walk(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut out);
    assert!(out.len() >= 8, "found {} sources", out.len());
    out
}

/// Every quoted run that looks like a method name: `segment/segment...`.
fn method_like(text: &str) -> BTreeSet<&str> {
    let quotes: Vec<usize> = text.match_indices('"').map(|(index, _)| index).collect();
    quotes
        .windows(2)
        .map(|pair| &text[pair[0] + 1..pair[1]])
        .filter(|candidate| {
            let mut segments = candidate.split('/');
            let first = segments.next().unwrap_or_default();
            candidate.contains('/')
                && first.starts_with(|c: char| c.is_ascii_lowercase())
                && candidate.split('/').all(|segment| {
                    !segment.is_empty()
                        && segment
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                })
        })
        .collect()
}

#[test]
fn the_method_set_is_the_designs_allowlist() {
    assert_eq!(METHODS, ALLOWLIST);
    assert_eq!(UPGRADE_PATH, "/");
}

#[test]
fn no_source_names_a_forbidden_method_or_endpoint() {
    for (path, text) in sources() {
        for forbidden in FORBIDDEN {
            assert!(
                !text.contains(forbidden),
                "{} names {forbidden}",
                path.display()
            );
        }
        for line in text.lines().filter(|line| line.contains("refreshToken")) {
            assert!(!line.contains("true"), "{}: {line}", path.display());
        }
    }
}

#[test]
fn every_method_name_in_the_source_is_allowed() {
    let allowed: BTreeSet<&str> = ALLOWLIST
        .iter()
        .chain(INBOUND)
        .chain(OPTED_OUT_NOTIFICATIONS)
        .copied()
        .chain(["serverRequest/resolved"])
        .chain(NOT_METHODS.iter().copied())
        .collect();
    let mut found = BTreeSet::new();
    for (path, text) in sources() {
        for name in method_like(&text) {
            assert!(
                allowed.contains(name),
                "{} names {name}, which isn't in the allowlist",
                path.display()
            );
            found.insert(name.to_owned());
        }
    }
    // The scan sees the method set itself.
    for method in ALLOWLIST.iter().filter(|method| method.contains('/')) {
        assert!(found.contains(*method), "{method} not found");
    }
}

#[test]
fn opted_out_notifications_are_not_ones_the_client_reads() {
    for method in OPTED_OUT_NOTIFICATIONS {
        assert!(!INBOUND.contains(method), "{method}");
        assert!(!ALLOWLIST.contains(method), "{method}");
    }
    let unique: BTreeSet<_> = OPTED_OUT_NOTIFICATIONS.iter().collect();
    assert_eq!(unique.len(), OPTED_OUT_NOTIFICATIONS.len());
}

#[test]
fn requests_are_framed_only_by_the_method_enum() {
    for (path, text) in sources() {
        let name = path.file_name().unwrap().to_str().unwrap();
        if text.contains("request_frame(") {
            assert!(
                matches!(name, "rpc.rs" | "methods.rs"),
                "{} builds request frames",
                path.display()
            );
        }
    }
    let rpc =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src/rpc.rs")).unwrap();
    assert!(rpc.contains("pub(crate) fn request_frame("));
    assert!(rpc.contains("method: &'static str"));
}
