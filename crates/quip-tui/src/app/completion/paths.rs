//! The upstream path-prefix, quoting and ranking rules, with a native ignore-aware walker.

use futures_util::future::BoxFuture;
use ignore::WalkBuilder;
use std::{
    cmp::Reverse,
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::LazyLock,
    time::Duration,
};
use tokio_util::sync::CancellationToken;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Suggestion {
    pub label: String,
    pub description: String,
    pub value: String,
    pub directory: bool,
}

pub(super) struct Search {
    pub prefix: String,
    pub forced: bool,
    pub insert_single: bool,
    pub items: Vec<Suggestion>,
    pub pending: Option<BoxFuture<'static, Vec<Suggestion>>>,
}

impl Search {
    pub fn new(prefix: &str, cwd: &Path, forced: bool, explicit_tab: bool) -> Self {
        let token = CancellationToken::new();
        let cancel = token.clone().drop_guard();
        let cwd = cwd.to_owned();
        let query = prefix.to_owned();
        let pending = Box::pin(async move {
            // Superseded keystrokes drop this future and stop the filesystem walk.
            let _cancel = cancel;
            if query.starts_with('@') && !explicit_tab {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            tokio::task::spawn_blocking(move || suggestions(&cwd, &query, &token))
                .await
                .unwrap_or_default()
        });
        Self {
            prefix: prefix.to_owned(),
            forced,
            insert_single: explicit_tab,
            items: Vec::new(),
            pending: Some(pending),
        }
    }
}

fn separator(ch: char) -> bool {
    static CJK: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"[\p{Punctuation}&&[\p{scx:Han}\p{scx:Hiragana}\p{scx:Katakana}\p{scx:Hangul}\p{scx:Bopomofo}]]|[，．：；！？（）［］｛｝“”‘’…—]")
            .expect("static punctuation expression")
    });
    ch.is_whitespace() || (!ch.is_ascii() && CJK.is_match(ch.encode_utf8(&mut [0; 4])))
}

fn delimiter(ch: char) -> bool {
    matches!(ch, '"' | '\'' | '=') || separator(ch)
}

fn wrapper(ch: char) -> Option<char> {
    match ch {
        '(' => Some(')'),
        '[' => Some(']'),
        '{' => Some('}'),
        '<' => Some('>'),
        '`' => Some('`'),
        _ => None,
    }
}

pub(super) fn prefix(line: &str, forced: bool) -> Option<&str> {
    if !forced && !line.contains('@') {
        return None;
    }
    // An open double quote can span delimiters, e.g. @"design notes/lo.
    let mut quotes = line.match_indices('"');
    let mut unclosed = None;
    while let Some((start, _)) = quotes.next() {
        if quotes.next().is_none() {
            unclosed = Some(start);
        }
    }
    if let Some(start) = unclosed {
        let before = line[..start].strip_suffix('@').unwrap_or(&line[..start]);
        let boundary = before.trim_end_matches(|ch| wrapper(ch).is_some());
        if boundary.chars().next_back().is_none_or(delimiter) {
            let token = &line[before.len()..];
            return (forced || token.starts_with('@')).then_some(token);
        }
    }
    let mut token = line.rsplit(delimiter).next().unwrap_or("");
    while let Some(closer) = token.chars().next().and_then(wrapper) {
        if token[1..].contains(closer) {
            break;
        }
        token = &token[1..];
    }
    (forced || token.starts_with('@')).then_some(token)
}

fn split_path(raw: &str) -> (&str, &str) {
    if raw == "~" {
        return ("~/", "");
    }
    raw.rfind('/').map_or(("", raw), |i| raw.split_at(i + 1))
}

fn resolve(cwd: &Path, base: &str) -> Option<PathBuf> {
    if let Some(relative) = base.strip_prefix("~/") {
        return Some(std::env::home_dir()?.join(relative));
    }
    Some(cwd.join(base))
}

fn suggestions(cwd: &Path, prefix: &str, cancel: &CancellationToken) -> Vec<Suggestion> {
    let (at, raw) = prefix
        .strip_prefix('@')
        .map_or((false, prefix), |s| (true, s));
    let (quoted, raw) = raw.strip_prefix('"').map_or((false, raw), |s| (true, s));
    let (base, query) = split_path(raw);
    let Some(dir) = resolve(cwd, base) else {
        return Vec::new();
    };
    let make_item = |display: String, name: &str, directory: bool| {
        let slash = if directory { "/" } else { "" };
        let quote = if quoted || display.chars().any(separator) {
            "\""
        } else {
            ""
        };
        let marker = if at { "@" } else { "" };
        Suggestion {
            value: format!("{marker}{quote}{display}{slash}{quote}"),
            label: format!("{name}{slash}"),
            description: if at { display } else { String::new() },
            directory,
        }
    };
    if at {
        let (dir, base, query) = if base.is_empty() || dir.is_dir() {
            (dir.as_path(), base, query)
        } else {
            // A fragment such as @module/file can occur below the project root.
            (cwd, "", raw)
        };
        return fuzzy_paths(dir, query, cancel)
            .into_iter()
            .map(|(path, directory)| {
                let name = path.rsplit('/').next().unwrap_or(&path);
                make_item(format!("{base}{path}"), name, directory)
            })
            .collect();
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let query = query.to_lowercase();
    let mut rows = Vec::new();
    for entry in entries {
        if cancel.is_cancelled() {
            return Vec::new();
        }
        let Ok(entry) = entry else { continue };
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.chars().any(char::is_control) || !name.to_lowercase().starts_with(&query) {
            continue;
        }
        let directory = entry
            .file_type()
            .is_ok_and(|kind| kind.is_dir() || (kind.is_symlink() && entry.path().is_dir()));
        rows.push(make_item(format!("{base}{name}"), &name, directory));
    }
    rows.sort_by_cached_key(|item| {
        (
            !item.directory,
            item.label.to_lowercase(),
            item.label.clone(),
        )
    });
    rows
}

fn fuzzy_paths(dir: &Path, query: &str, cancel: &CancellationToken) -> Vec<(String, bool)> {
    fuzzy_in(dir, query, cancel, std::env::home_dir().as_deref())
}

fn fuzzy_in(
    dir: &Path,
    query: &str,
    cancel: &CancellationToken,
    home: Option<&Path>,
) -> Vec<(String, bool)> {
    // An unqualified mention is not permission to search an entire home
    // directory or volume. Listing only immediate entries also avoids
    // opening ignore files inside protected children on macOS.
    let Some(root) = dir.canonicalize().ok() else {
        return Vec::new();
    };
    let home = home.and_then(|h| h.canonicalize().ok());
    let shallow = root.parent().is_none() || home.as_deref().is_some_and(|h| h.starts_with(&root));
    let query = query.to_lowercase();
    let mut seen = HashSet::new();
    let mut matches = Vec::new();
    // Upstream gives immediate children a separate result allowance before searching descendants.
    for depth in [Some(1), None] {
        if shallow && depth.is_none() {
            break;
        }
        let walk = WalkBuilder::new(dir)
            .follow_links(false)
            .standard_filters(!shallow)
            .hidden(false)
            .add_custom_ignore_filename(".fdignore")
            .max_depth(depth)
            .filter_entry(move |entry| {
                if entry.depth() == 0 {
                    return true;
                }
                let name = entry.file_name();
                // Searching descendants never enters hidden directories.
                // An explicit path, e.g. @.config/app/, starts there instead.
                name != ".git" && (depth.is_some() || !name.as_encoded_bytes().starts_with(b"."))
            })
            .build();
        let mut found = 0;
        for entry in walk {
            if cancel.is_cancelled() {
                return Vec::new();
            }
            let Ok(entry) = entry else { continue };
            if entry.depth() == 0 {
                continue;
            }
            let Some(kind) = entry.file_type() else {
                continue;
            };
            if !kind.is_file() && !kind.is_dir() {
                continue;
            }
            let Some(path) = entry.path().strip_prefix(dir).ok().and_then(Path::to_str) else {
                continue;
            };
            if path.chars().any(char::is_control) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().to_lowercase();
            let directory = kind.is_dir();
            let score = if query.is_empty() {
                1
            } else if name == query {
                100
            } else if name.starts_with(&query) {
                80
            } else if name.contains(&query) {
                50
            } else if query.contains('/') && path.to_lowercase().contains(&query) {
                30
            } else {
                continue;
            };
            if seen.insert(path.to_owned()) {
                let score = score
                    + if directory && !query.is_empty() {
                        10
                    } else {
                        0
                    };
                matches.push((
                    Reverse(score),
                    entry.depth(),
                    path.len(),
                    path.to_owned(),
                    directory,
                ));
            }
            found += 1;
            if found == 100 {
                break;
            }
        }
    }
    matches.sort_unstable();
    matches
        .into_iter()
        .take(20)
        .map(|(_, _, _, path, dir)| (path, dir))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_prefixes_respect_prose_boundaries_and_open_quotes() {
        for (line, forced, expected) in [
            ("compare (./src/ma", true, Some("./src/ma")),
            ("compare (group)/file", true, Some("(group)/file")),
            ("x=~/doc", true, Some("~/doc")),
            ("read。@資料", false, Some("@資料")),
            ("read @\"design notes/re", false, Some("@\"design notes/re")),
            ("read \"design notes/re", true, Some("\"design notes/re")),
            ("read", false, None),
            ("mail me@example", false, None),
            ("", true, Some("")),
        ] {
            assert_eq!(prefix(line, forced), expected);
        }
    }

    #[test]
    fn directory_listing_preserves_typed_bases_and_orders_directories_first() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path();
        fs::create_dir(cwd.join("zebra")).unwrap();
        fs::write(cwd.join("Ze file"), []).unwrap();
        symlink("zebra", cwd.join("Zebra link")).unwrap();
        let values = |input| {
            suggestions(cwd, input, &CancellationToken::new())
                .into_iter()
                .map(|item| item.value)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            values("./ze"),
            ["\"./Zebra link/\"", "./zebra/", "\"./Ze file\""]
        );
        assert_eq!(
            values("zebra/../ze"),
            [
                "\"zebra/../Zebra link/\"",
                "zebra/../zebra/",
                "\"zebra/../Ze file\"",
            ]
        );
        let absolute = format!("{}/ze", cwd.display());
        assert_eq!(
            suggestions(cwd, &absolute, &CancellationToken::new())[1].value,
            format!("{}/zebra/", cwd.display())
        );
        assert!(values("missing/sub/").is_empty());
        assert_eq!(split_path("~"), ("~/", ""));
        assert_eq!(
            resolve(cwd, "~/docs"),
            std::env::home_dir().map(|dir| dir.join("docs"))
        );
    }

    #[test]
    fn mentions_do_not_walk_homes_hidden_directories_or_link_targets() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let project = home.join("project");
        for path in ["Pictures", "project/.private", "project/src"] {
            let path = home.join(path);
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("needle"), []).unwrap();
        }
        symlink(home.join("Pictures"), project.join("alias")).unwrap();
        let search = |path: &Path| fuzzy_in(path, "needle", &CancellationToken::new(), Some(&home));
        assert!(search(&home).is_empty());
        assert!(search(&project.join("..")).is_empty());
        assert!(search(temp.path()).is_empty());
        assert_eq!(search(&project), [("src/needle".to_owned(), false)]);
        assert_eq!(
            search(&project.join(".private")),
            [("needle".to_owned(), false)]
        );
        assert_eq!(
            search(&home.join("Pictures")),
            [("needle".to_owned(), false)]
        );
    }

    #[test]
    fn mentions_rank_recursive_scoped_matches_and_respect_gitignore() {
        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path();
        fs::create_dir_all(cwd.join(".git")).unwrap();
        fs::create_dir_all(cwd.join("nested/notes dir")).unwrap();
        for name in [
            "nested/note",
            "nested/notes.md",
            "ignored-note",
            ".git/note",
            "a-note",
        ] {
            fs::write(cwd.join(name), []).unwrap();
        }
        fs::write(cwd.join(".gitignore"), "ignored-*\n").unwrap();
        let values = |query| {
            suggestions(cwd, query, &CancellationToken::new())
                .into_iter()
                .map(|item| item.value)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            values("@note"),
            [
                "@nested/note",
                "@\"nested/notes dir/\"",
                "@nested/notes.md",
                "@a-note"
            ]
        );
        assert_eq!(
            values("@nested/NOTES"),
            ["@\"nested/notes dir/\"", "@nested/notes.md"]
        );
        assert!(values("@missing/none").is_empty());
        let token = CancellationToken::new();
        token.cancel();
        assert!(suggestions(cwd, "@", &token).is_empty());
    }
}
