# strapon-tools

Native tools and shared tool result types for [strapon](https://github.com/sam0x17/strapon).
Publication is disabled while the workspace is under development.

The default `native` feature implements `read`, `write`, `edit`, `bash`, `grep`,
`find`, and `ls`. File discovery and search run in Rust and do not require fd or
ripgrep executables. The `sdk` feature, with default features disabled, exposes
argument/result types without process, filesystem-search, MCP, or store
implementations. The external extension protocol is still pending.

`NativeTools::execute` takes an explicit `ToolContext` and cancellation token.
The context supplies the working directory, shell, execution helper, environment
snapshot, resource limits, artifact storage, and a process observer. It deliberately
has no `Debug` implementation because environment values may contain credentials.
The library never inherits the daemon's environment as a fallback.

The caller owns permissions and the journal. It must durably prepare/start a tool
before calling `execute`, bind process metadata through `ProcessObserver`, and
record the returned result before continuing inference. Replaying a saved command
receipt must never call the tool again. `ToolError::Uncertain` and the result's
`outcome_unknown` flag require reconciliation, not an automatic retry.
Other errors or cancellation after a mutating invocation starts also remain
uncertain unless the caller has positive evidence that no effect occurred;
parent directories, for example, may have been created before a write fails.

## Files and output

File mutations use a temporary file in the destination directory, file sync,
atomic rename, and directory sync. New ancestor directories are synchronized
before creating their descendants. Existing Unix rwx bits are preserved,
including executability; special mode bits are cleared. A reused `NativeTools` instance
serializes its own file replacements. Edits check that the original bytes and
file metadata still match before replacement. Uncoordinated external writers do
not participate in that lock.

Edits match unique, non-overlapping regions of the original UTF-8 file. Every
match is checked before writing. BOMs and untouched line endings are preserved;
replacement newlines use the affected line's existing style. Ambiguous, missing,
overlapping, empty, or ineffective replacements leave the original unchanged.
Edit results retain a bounded unified patch in structured metadata for the UI;
larger patches use the same full-output blob mechanism. Patch preparation and
storage finish before replacing the source file.
Existing symlinks resolve to their regular-file target; dangling links are
rejected. Atomic replacement does not preserve inode identity, hard links, ACLs,
or extended attributes.

`read` accepts either a filesystem `path` or a `blob` reference. `offset` is a
1-based line number and `limit` is a line count. For giant lines or binary data,
use `byte_offset` and `byte_limit` instead; the range modes cannot be combined.
Recognized PNG, JPEG, GIF, and WebP files return image blocks backed by stored raw
bytes. Regular files are opened without blocking on FIFOs, then checked by file
metadata. Filesystem work runs in bounded synchronous loops with cancellation
checks, so an aborted async wrapper cannot leave a detached file mutation.

Output capture keeps only a bounded display window in memory and spools raw bytes
to a private temporary file. Truncated or non-UTF-8 output is stored through the
caller-supplied `ArtifactSink`. Its reference appears both in `full_output` and a
`Resource` content block, allowing later `read` calls. File/search displays retain
the beginning; shell displays retain the end. A capture ceiling stops production
and reports `output_limit`, rather than claiming the captured prefix is complete.

Default limits are 50 KiB/2,000 lines inline, 64 MiB per artifact/file, 100,000
search entries, 512 MiB aggregate searched bytes, 16 MiB of search paths, 1 MiB per
searched line, and 120 seconds per operation. Limits are configurable through
`ToolContext`; requested shell timeouts cannot exceed its configured maximum.
Search results distinguish exhausted resource limits from a complete search with
no matches.

## Shell ownership

The installed Rust executable starts in its own process group through an internal
`__exec-gate` entry point. After the observer records PID, process-start identity,
boot identity, and process group, the caller sends a bounded framed request on
stdin. The Rust gate validates the frame, requires EOF, and replaces itself with
the configured shell. Commands never appear in the helper's arguments. The
command receives the explicit environment, actual cwd/PWD, and EOF on stdin.
Shell arguments request a non-login invocation.

Cancellation, timeout, capture failure, observer failure, and dropping the execute
future stop and reap the owned process. The group leader stays unreaped until
cleanup confirms that the group has stopped, preventing PID reuse during cleanup.
The runtime must be the sole reaper for these children. Background work
remaining after the leader exits is stopped and reported as uncertain. A command
that deliberately creates another session can escape process-group ownership;
this library is not an OS sandbox. A child in an uninterruptible kernel wait can
delay synchronous cleanup even after SIGKILL.

The structured result retains exit code, cancellation/timeout, output completeness,
process-binding/cleanup failures, and uncertainty. Nonzero exit codes are error
results with their captured output intact.

## Checks

```sh
cargo test -p strapon-tools --all-features
cargo +1.89.0 test -p strapon-tools --all-features
cargo clippy -p strapon-tools --all-targets --all-features -- -D warnings
cargo check -p strapon-tools --no-default-features --features sdk --all-targets
```

Tests use synthetic temporary projects and processes. They do not run inference,
install engines, or modify live user files. The behavior contract comes from the
pinned Pi baseline recorded in the repository's implementation plan; the native
implementation does not invoke Pi.
