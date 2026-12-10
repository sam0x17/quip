//! Which tool-result sidecars a Claude Code session mentions.
//!
//! Claude Code saves oversized tool output at
//! `<transcript dir>/<sessionId>/tool-results/<id>.txt`. A transcript names
//! those files by absolute path, but a crafted transcript could name any file,
//! so only ids are taken from it: each `tool_result`'s `tool_use_id`, and the
//! basename of any `tool-results/<id>.txt` in its text. Both must be plain ids
//! ([`crate::bundle::is_sidecar_id`]); callers build the path from the
//! session's own layout.

use crate::{
    bundle::{MAX_SIDECAR_BYTES, MAX_SIDECARS, is_sidecar_id},
    lines,
};
use rustix::fs::{Mode, OFlags};
use serde_json::Value;
use std::{
    fs::File,
    io::{self, Read},
    os::{fd::OwnedFd, unix::fs::MetadataExt},
    path::Path,
};

/// Sidecars read for an upload.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Collected {
    /// `(id, bytes)`, newest mention first.
    pub sidecars: Vec<(String, Vec<u8>)>,
    /// Files that exist but were not read: links, anything but a regular
    /// file, or past the count and size limits.
    pub skipped: u32,
}

fn open_directory(parent: Option<&OwnedFd>, path: &Path) -> io::Result<OwnedFd> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    Ok(match parent {
        Some(parent) => rustix::fs::openat(parent, path, flags, Mode::empty())?,
        None => rustix::fs::open(path, flags, Mode::empty())?,
    })
}

fn not_found(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::NotFound
}

/// Reads the sidecars `bytes` (the session's transcript) mentions from the
/// session's own layout: `<transcript dir>/<session_id>/tool-results/<id>.txt`.
/// No path from the transcript is used. Each directory below the transcript's
/// is opened from its parent's handle without following links, and each file
/// must be a regular file with one link. At most [`MAX_SIDECARS`] files and
/// [`MAX_SIDECAR_BYTES`] bytes are read, newest mention first.
pub fn collect(transcript: &Path, session_id: &str, bytes: &[u8]) -> io::Result<Collected> {
    let mut collected = Collected::default();
    let wanted = referenced(bytes);
    if wanted.is_empty() || !is_sidecar_id(session_id) {
        return Ok(collected);
    }
    let Some(parent) = transcript.parent() else {
        return Ok(collected);
    };
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    // The transcript's own directory may be reached through a link, as the
    // store itself may be; nothing below it is.
    let base = rustix::fs::open(
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let session = match open_directory(Some(&base), Path::new(session_id)) {
        Ok(directory) => directory,
        Err(error) if not_found(&error) => return Ok(collected),
        Err(_) => {
            collected.skipped = 1;
            return Ok(collected);
        }
    };
    let results = match open_directory(Some(&session), Path::new("tool-results")) {
        Ok(directory) => directory,
        Err(error) if not_found(&error) => return Ok(collected),
        Err(_) => {
            collected.skipped = 1;
            return Ok(collected);
        }
    };
    let mut total = 0_u64;
    for id in wanted {
        let name = format!("{id}.txt");
        let opened = rustix::fs::openat(
            &results,
            name.as_str(),
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        );
        let file = match opened {
            Ok(fd) => File::from(fd),
            Err(error) if error == rustix::io::Errno::NOENT => continue,
            Err(_) => {
                collected.skipped += 1;
                continue;
            }
        };
        let metadata = file.metadata()?;
        let size = metadata.len();
        if !metadata.is_file()
            || metadata.nlink() != 1
            || collected.sidecars.len() >= MAX_SIDECARS
            || total.saturating_add(size) > MAX_SIDECAR_BYTES
        {
            collected.skipped += 1;
            continue;
        }
        let mut contents = Vec::with_capacity(size as usize);
        file.take(size).read_to_end(&mut contents)?;
        total += contents.len() as u64;
        collected.sidecars.push((id, contents));
    }
    Ok(collected)
}

/// The sidecar ids `bytes` mentions, newest mention first, each once.
pub fn referenced(bytes: &[u8]) -> Vec<String> {
    let mut seen: Vec<(String, usize)> = Vec::new();
    let mut position = 0_usize;
    for line in lines::split(bytes) {
        if line.bytes.len() > lines::MAX_LINE_BYTES || !contains(line.bytes, b"tool_result") {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(line.bytes) else {
            continue;
        };
        let Some(content) = value
            .get("message")
            .and_then(|message| message.get("content"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for block in content {
            if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let id = block.get("tool_use_id").and_then(Value::as_str);
            for candidate in result_ids(id, &result_text(block)) {
                position += 1;
                match seen.iter_mut().find(|(known, _)| *known == candidate) {
                    Some(entry) => entry.1 = position,
                    None => seen.push((candidate, position)),
                }
            }
        }
    }
    seen.sort_by_key(|(_, position)| std::cmp::Reverse(*position));
    seen.into_iter().map(|(id, _)| id).collect()
}

/// The sidecar ids one result may have: its `tool_use_id`, then the basename
/// of each `tool-results/<id>.txt` in its text. Ids that are not plain are
/// left out.
pub fn result_ids(tool_use_id: Option<&str>, text: &str) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    if let Some(id) = tool_use_id.filter(|id| is_sidecar_id(id)) {
        ids.push(id.to_owned());
    }
    let mut rest = text;
    while let Some(start) = rest.find("tool-results/") {
        rest = &rest[start + "tool-results/".len()..];
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
            .unwrap_or(rest.len());
        let (id, after) = rest.split_at(end);
        if after.starts_with(".txt") && is_sidecar_id(id) && !ids.iter().any(|known| known == id) {
            ids.push(id.to_owned());
        }
    }
    ids
}

/// The text of a `tool_result` block: a string, or its text parts joined.
pub fn result_text(block: &Value) -> String {
    match block.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn result(id: &str, text: &str) -> String {
        json!({"type":"user","message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":id,"content":text}]}})
        .to_string()
    }

    #[test]
    fn ids_come_from_results_never_paths() {
        let lines = [
            result("toolu_old", "short"),
            result(
                "toolu_02",
                "Output saved to /home/u/.claude/projects/p/s/tool-results/toolu_02.txt",
            ),
            result(
                "../../etc/passwd",
                "see /tmp/x/tool-results/../../secret.txt",
            ),
            result(
                "toolu_03",
                "copy at tool-results/b_c-1.txt and tool-results/a/b.txt",
            ),
            result("toolu_old", "again"),
        ]
        .join("\n");
        assert_eq!(
            referenced(lines.as_bytes()),
            ["toolu_old", "b_c-1", "toolu_03", "toolu_02"]
        );
    }

    #[test]
    fn only_regular_files_in_the_sessions_own_layout_are_read() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let session = "5b0e8c1e-0000-4000-8000-000000000000";
        let transcript = root.join(format!("{session}.jsonl"));
        let results = root.join(session).join("tool-results");
        std::fs::create_dir_all(&results).unwrap();
        std::fs::write(results.join("toolu_ok.txt"), "full output").unwrap();
        // Outside the layout, reachable only by a path or a link.
        std::fs::write(root.join("secret.txt"), "secret").unwrap();
        std::os::unix::fs::symlink(root.join("secret.txt"), results.join("toolu_link.txt"))
            .unwrap();
        std::fs::hard_link(root.join("secret.txt"), results.join("toolu_hard.txt")).unwrap();
        std::fs::create_dir(results.join("toolu_dir.txt")).unwrap();
        let lines = [
            result("toolu_ok", "Saved to tool-results/toolu_ok.txt"),
            result("toolu_link", "x"),
            result("toolu_hard", "x"),
            result("toolu_dir", "x"),
            result("toolu_none", "no file"),
            result(
                "../secret",
                "see /etc/passwd and tool-results/../secret.txt",
            ),
            result("a/b", &format!("{}/secret.txt", root.display())),
        ]
        .join("\n");
        std::fs::write(&transcript, &lines).unwrap();
        let collected = collect(&transcript, session, lines.as_bytes()).unwrap();
        assert_eq!(
            collected.sidecars,
            [("toolu_ok".to_owned(), b"full output".to_vec())]
        );
        assert_eq!(collected.skipped, 3);

        // A linked session or tool-results directory is never entered.
        let other = tempfile::tempdir().unwrap();
        let linked = other.path().join(session);
        std::os::unix::fs::symlink(root.join(session), &linked).unwrap();
        let moved = other.path().join(format!("{session}.jsonl"));
        let collected = collect(&moved, session, lines.as_bytes()).unwrap();
        assert!(collected.sidecars.is_empty());
        assert_eq!(collected.skipped, 1);

        // No session directory: nothing to read, nothing skipped.
        let empty = tempfile::tempdir().unwrap();
        let alone = empty.path().join(format!("{session}.jsonl"));
        assert_eq!(
            collect(&alone, session, lines.as_bytes()).unwrap(),
            Collected::default()
        );
    }

    #[test]
    fn array_content_is_searched() {
        let block = json!({"type":"tool_result","tool_use_id":"t",
            "content":[{"type":"text","text":"tool-results/x.txt"}]});
        assert_eq!(result_ids(Some("t"), &result_text(&block)), ["t", "x"]);
        assert!(result_ids(Some("a/b"), "").is_empty());
    }
}
