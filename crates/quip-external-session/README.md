# quip-external-session

> Part of [Quip](https://github.com/sam0x17/quip), a local coding agent. To install Quip, run
> `cargo install --locked quip-cli`. This crate serves Quip's own crates, and
> its API may change in any 0.x release.

Claude Code session files and Codex rollouts as data: naming, discovery and
bounded scans.

The crate reads no configuration and holds no secrets. Callers pass the store
directories, which `quip-external-config` resolves (`CLAUDE_CONFIG_DIR` or
`~/.claude`, `CODEX_HOME` or `~/.codex`). It has no Tokio, no HTTP and no clock.

- Claude Code: the project slug (`realpath`, NFC, every character outside
  `[A-Za-z0-9]` replaced per UTF-16 code unit, and the 200-character rule for
  long paths), `projects_dir`, and discovery by id, the latest session for a
  folder, or all sessions. Titles follow Claude Code's order: custom title, AI
  title, last prompt, summary, first prompt. Subagent transcripts are skipped.
- Codex: rollout file names (`rollout-<local time>-<thread id>.jsonl[.zst]`),
  the dated `sessions/` tree and `archived_sessions/`, the `session_index.jsonl`
  thread names, and discovery by thread id, latest for a folder, or all.
  Subagent threads are hidden. Compressed `.jsonl.zst` rollouts are listed from
  the file name and the index only; this crate never decompresses.

Listing reads at most the first and last 64 KiB of a file. For Codex the head
window is 256 KiB, because the first prompt follows the base instructions and
developer context, and a first line longer than the window is read to its end
up to 1 MiB; subagent threads and threads from other folders are ruled out from
the first line alone. A line cut by a window edge and a trailing
partial line from a live writer are counted, never parsed. Files are opened with
`O_NOFOLLOW`, and symlinked files and directories inside a store are skipped.
Lines are deserialized through structs that name only the listing fields, so
account identifiers and other fields are skipped unread.
