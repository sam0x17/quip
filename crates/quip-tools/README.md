# quip-tools

> Part of [Quip](https://github.com/sam0x17/quip), a local coding agent. To install Quip, run
> `cargo install --locked quip-cli`. Native extensions build against the
> `sdk` feature; the rest of this crate serves Quip's own crates. Its API may
> change in any 0.x release.

Native tools and shared tool result types for [Quip](https://github.com/sam0x17/quip).

The default `native` feature implements `read`, `write`, `edit`, `bash`, `grep`,
`find`, and `ls`. File discovery and search run in Rust and do not require fd or
ripgrep executables. The `sdk` feature, with default features disabled, exposes
argument/result types and the native extension protocol and SDK without
process, filesystem-search, MCP, or store implementations.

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
searched line, and 120 seconds for file operations, search and shell startup.
Limits are configurable through `ToolContext`. Shell execution waits indefinitely
unless the caller supplies a positive timeout in seconds.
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
The runtime must be the sole reaper for these children. Remaining members of
the shell process group are stopped on exit. With complete capture and verified
cleanup, a model call reports interrupted background work as a failed result
and can continue. To run a command in the background, supply `background: true`
and leave the command in the foreground inside its shell. A host can opt in to
immediate job adoption. If it declines, the same command keeps running in the
foreground. The original timeout follows the job. A command
that deliberately creates another session can escape process-group ownership;
this library is not an OS sandbox. A child in an uninterruptible kernel wait can
delay synchronous cleanup even after SIGKILL.

The structured result retains exit code, cancellation/timeout, output completeness,
process-binding/cleanup failures, and uncertainty. Nonzero exit codes are error
results with their captured output intact.

## Coding child worktrees

`NativeTools::git_definitions` exposes `git_worktree` and `git_integrate`
for runtimes that authorize child workspace assignments. The caller supplies
the assigned path, branch, and full base commit ID. Each mutation runs a Git
executable from the chat's PATH through the same process gate as `bash`.

Creation checks that the parent is clean at the recorded base commit. The
destination must be a new directory outside the checkout, on a `quip/<child-id>`
branch. Integration checks the assigned worktree and both recorded tips. It
fast-forwards the parent branch without overwriting ignored files. Diverged
histories return `diverged` before Git changes the parent. Resolve the histories
in the child workspace, then retry with the new commit ID.

Cleanup requires that the parent already contains the child commit. It refuses
to remove worktrees containing changes, untracked or ignored files, or index
flags that can hide local changes. Cleanup retains the child branch. The runtime
must serialize mutations with other work in the affected checkouts.

## Lightpanda

`browser::LightpandaSession` accepts an absolute path to a verified Lightpanda
binary. It negotiates MCP stdio and exposes all 13 browser tools with the
`mcp__lightpanda__` prefix. The first request launches the browser in a private
temporary home with a cleared environment and no saved cookies. Public search
uses Lightpanda's keyless provider. Telemetry and core dumps are disabled.

Each chat owns its browser handle. The caller keeps that handle across turns
and detaches and disposes of it with `close_if_idle` or `close`. Requests have a
60-second deadline and a 32 MiB response limit. In-flight cancellation or
transport failure closes the browser. A later request starts with fresh state.
Quip's daemon checks the global setting immediately before dispatch and records
an uncertain tool outcome if an admitted request loses its result.

## Configured MCP servers

The optional `mcp` feature exposes `native::mcp::McpSession` for servers the
caller has enabled. A session connects on demand to a stdio executable or a
Streamable HTTP endpoint. Stdio uses the supplied working directory, arguments,
and environment. HTTP supports current discovery and legacy initialization,
including paginated tool discovery and SSE replies.

Keep one session per chat and configured server. Use `definitions` to expose
tool names under the server's `mcp__SERVER__` prefix. `call_if` checks the caller's
policy before connecting and before dispatch. It sends one tool request and
reports lost or incomplete responses through `McpError::effect_uncertain`.
Record those outcomes for reconciliation before issuing a replacement call.
Stdio processes are reaped when the session closes. A stdio endpoint's `verify`
list holds [launch check](#launch-checks) files: the executable, by the same
path as `executable`, and then files its arguments name, each as the argument
joined to `cwd`. `McpSession::new` refuses any other list. Every spawn, including a reconnect, checks them first
on a blocking thread and fails with `McpError::LaunchCheck`, starting nothing,
when one differs; an empty list skips the check. The caller owns server
configuration, trust, credentials, and the tool journal.

## Native extensions

A native extension is a separate executable that adds model tools, slash
commands, and declarative panels. It talks to Quip over standard input and
output with newline-delimited JSON. The `extension` module needs the `sdk`
feature, which `native` includes. Build an extension with only the SDK feature:

```toml
quip-tools = { version = "0.1.0", default-features = false, features = ["sdk"] }
```

Implement `extension::Extension` and pass it to `extension::serve`:

```rust,no_run
use quip_tools::extension::{
    CommandCall, CommandOutput, CommandSpec, Extension, ExtensionError, Identity, Manifest,
    serve,
};

struct Clock;

impl Extension for Clock {
    fn identity(&self) -> Identity {
        Identity { name: "clock".into(), version: "1.0.0".into() }
    }

    fn manifest(&self) -> Manifest {
        Manifest {
            commands: vec![CommandSpec {
                name: "uptime".into(),
                description: "Show how long this process has run".into(),
                argument_hint: None,
            }],
            ..Manifest::default()
        }
    }

    fn run_command(&mut self, _call: CommandCall<'_>) -> Result<CommandOutput, ExtensionError> {
        Ok(CommandOutput::text("running"))
    }
}

fn main() {
    if let Err(error) = serve(Clock) {
        eprintln!("clock: {error}");
    }
}
```

[`examples/hello-extension`](https://github.com/sam0x17/quip/tree/main/examples/hello-extension) is a complete
extension with one tool, one command, and one panel.

The host starts the process in the chat's working directory with the chat's
captured environment, then sends `hello` with its protocol range and offered
capabilities (`tools`, `commands`, `panels`, `cancellation`). The extension
replies with protocol version 1, its identity, and the capabilities it uses.
After `describe` returns the manifest, the host sends `invoke_tool` and
`run_command` requests one at a time, each with a request ID. `cancel` names the
ID of a running request and sets `CancellationFlag` for its handler.
`shutdown`, or the end of standard input, stops `serve`. Unknown fields and
capabilities are ignored, so later hosts can add optional features.

Every frame is at most 1 MiB. Tool names use ASCII letters, digits, `_`, and
`-`; command and panel names use lowercase letters, digits, `_`, and `-`. The
name an extension is configured under uses lowercase letters, digits, and `-`,
so the model-visible tool name `ext__<extension>__<tool>` has one parse. It must
fit in 64 bytes. Manifests list at most 64 of each item. Tool and command output is limited to 256 KiB. A panel has at most
200 single-line rows of 1 KiB each and may appear only in a command result,
under a name the manifest declared, after the host granted `panels`. `serve`
removes capabilities the host did not grant from the manifest and turns
oversized output into an error response. JSON escapes each control character
as six bytes, so a result within the output limit can still exceed a frame;
`serve` answers that request with an error and keeps running.

With `native`, `native::extension::ExtensionSession` hosts one process.
`start` spawns it in its own process group with a cleared environment plus the
supplied variables and negotiates the session. `call_tool` and `run_command`
take a `dispatch` check, which they run before starting a process and again
just before writing the request, and refuse with
`ExtensionHostError::Disabled` when it returns false, so a process started
again for a request never receives it once the caller's access is withdrawn.
Calls have the configured deadline. A call that times out, loses its process,
or receives a malformed, mismatched, or undeclared reply stops and reaps the
process group and returns an error for which `effect_uncertain` is true. A
call cancelled while its request is still being written is not dispatched, but
the process is stopped too, because part of the frame may already be in the
pipe. The next request starts a new process. Startup has a 10-second deadline,
a cancelled call gets 2 seconds to answer, and shutdown waits 1 second before
stopping the group. Dropping a running session blocks while it reaps; async
owners call `shutdown` or move `detach_process` to a blocking thread.
Extension standard error is discarded. An `ExtensionLaunch` can list
[launch check](#launch-checks) files in `verify`: the executable by the same
path as `executable`, then arguments joined to `cwd`. `ExtensionSession::new`
refuses any other list. Each start, including the replacement for a process
that exited, checks them first on a blocking thread and fails with
`ExtensionHostError::LaunchCheck`, starting nothing, when one differs; an
empty list skips the check.

The extension process is not a sandbox. It runs with the user's permissions,
so only configure executables you trust.

## Launch checks

With `native`, `native::launch_check` lets a caller refuse to start a process
whose files changed after the user approved them. `digest_file` resolves a path
to its canonical file, which must be a regular file within the given size, and
records its SHA-256, size, device, inode, and modification and status-change
times as a `FileIdentity`. A `LaunchFile` pairs an identity with the absolute
path the launch names: the executable, or an argument joined to the working
directory. That path may pass through symlinks, such as a virtual
environment's `bin/python`. `verify` checks a list of launch files, the
executable first and then files its arguments name. Each path must still
resolve to its identity's canonical path, so a symlink pointed at another file
after the approval fails even when that file holds the same bytes. A file whose
status is unchanged then passes after one `open` and `fstat`; any other file is
read again and passes only with the same content. The canonical path's final
component is never followed, so a symlink put in place of the file fails too.
These failures read `executable changed since it was trusted` or `referenced
file <path> changed since it was trusted`. A path that cannot be resolved,
opened or read for another reason, such as a denied permission, too many open
files or an I/O error, fails as `cannot read <path>: <reason>` instead.
Filesystems with coarse timestamps can leave a file's status unchanged across a
rewrite, so a file whose status changed less than two seconds before it was
hashed is read again at every check. The check cannot stop a file from being
replaced between the check and the spawn, and it does not cover code the
process loads later, such as modules or packages.

## Skills

The `skills` feature is included by `native` and can also be enabled on its
own. It discovers global Codex and Claude skills, registered user Claude
plugin skills, explicit additional directories, and the user and project
roots. The caller supplies home and config paths; discovery never reads the
daemon's environment to choose them. `SkillPaths::from_environment_snapshot`
selects these paths from captured `HOME`, `CODEX_HOME`, and
`CLAUDE_CONFIG_DIR`. Values must be absolute. Without captured `HOME`, it
returns no implicit global paths; a caller can still supply explicit
`SkillPaths`. It never substitutes the daemon's home directory.
`SkillPaths::with_session` adds a chat's working directory, Quip's config
directory and the compatible agent directory, for the user roots in the latter two
and the chat's project roots. `discover_with_cancellation` checks a supplied
atomic cancellation flag between filesystem operations and returns no partial
catalog on cancellation. An OS filesystem call can still block; async callers
should use a bounded owned worker so a slow or unavailable filesystem does not
block their control plane.

```rust,no_run
use quip_tools::skills::{discover, DiscoveryLimits, Invocation, SkillPaths, SkillSettings};

# fn example(home: std::path::PathBuf) -> Result<(), Box<dyn std::error::Error>> {
let catalog = discover(&SkillPaths::from_home(home), &SkillSettings::default(), &DiscoveryLimits::default())?;
// Advertise only this metadata index to the model. It consumes some context;
// complete instruction bodies are absent until a skill is selected.
let index: Vec<_> = catalog.model_index().collect();
let selected = catalog.load("fix-slop", Invocation::Model)?;
// Journal selected.markdown (or a blob) and selected.sha256 before use.
# let _ = (index, selected);
# Ok(())
# }
```

Additional directories have precedence in their configured order, followed by
the user roots (`<config>/skills`, the compatible agent directory's `skills`,
`~/.agents/skills`), Codex, Claude, Claude plugins, the project roots
(`<cwd>/.quip/skills`, the legacy project directory's `skills`, and
`.agents/skills` in the working directory and each ancestor up to the Git
root), and last the skills shipped with Quip (`SkillSource::Builtin`). With
`SkillPaths::project_first`, for a folder a trust decision trusts, the project
roots come first and the rest keep their order. `SkillSettings::user` and
`project` turn those roots off. User and project roots collect more than
`SKILL.md` files: Markdown files directly in a `skills` root, or below an
`.agents/skills` root, are skills when they have a description; only hidden
entries and `node_modules` are skipped; `.gitignore`, `.ignore` and
`.fdignore` apply, parent directories first; and directories and ignore files
that cannot be read and symlinks that cannot be followed are passed over
without a diagnostic. Project roots stop at a quarter of each traversal limit,
and the skill limits count only skills that load. A skill without a `name`
takes the name of the directory discovery found it in, before symlinks are
resolved. When that directory is itself a captured root, Quip uses
`home-skill`, `codex-skill`, `claude-skill` or `agent-skill` to keep the
private directory name out of the index and inventory.
Duplicate names keep the earlier source, and a skill
that shadows a built-in one is not reported; canonical inode identity
deduplicates symlinks and hard links. A later copy of the loaded skill is not
reported either: the same bytes, from the same plugin or none, and for a
`SKILL.md` a directory whose entries match the loaded one's by path, kind and
file size, with hidden entries such as `.git` and `.DS_Store` left out.
Without `project_first`, a project skill that a skill from outside the project
roots keeps out is reported even when it is a copy, since trusting the folder
would let it replace that skill. Only copies of the same length are read,
within eight times `max_skill_bytes` (16 MiB by default) and `max_entries`
listed entries per discovery; a copy past them, or one that cannot be read, is
reported. Directory entries are sorted, hidden directories are skipped except
`.system`, and traversal has depth, entry, directory, path-byte, skill-count,
and index-byte limits. A skill directory stops traversal below that directory.
Limits and malformed metadata produce bounded diagnostics rather than an
unbounded scan. In the additional, Codex, Claude and plugin roots, a symlink
whose target is gone, to a skill directory or in place of a `SKILL.md`, is
reported as `broken link: <target> does not exist; remove the link or restore
its target`, with the end of a chain of links and a relative target resolved
from the link's folder. Other filesystem errors say what discovery could not
do, such as `could not list this folder: permission denied`.

Plugin discovery uses `plugins/installed_plugins.json` under the supplied Claude
directory, with `settings.json` enable flags. Only `user` records qualify. An
explicit `false` disables a plugin; an absent flag leaves an installed plugin
enabled. Cache and marketplace directories are never scanned for
plugins. Malformed settings exclude plugin skills and report a diagnostic while
other sources remain available. Loading rechecks the plugin registration.

Discovery parses only bounded YAML frontmatter, including quoted and folded
strings, BOM/CRLF, and nested informational metadata. The parser uses iterative
events with depth/count limits. YAML aliases, anchors, custom tags, collection
tags, and duplicate top-level keys are rejected explicitly. Frontmatter the
parser refuses is reported with the line of `SKILL.md` where the problem is
and the reason in plain words, with the usual fix when there is one, such as
`invalid YAML frontmatter at line 3: a value contains ': '; quote the value`.
The reason never quotes the frontmatter. `allowed-tools` and
other informational fields never grant tool permissions. A true
`disable-model-invocation` hides the skill from `model_index` and rejects a model
load; an explicit user invocation can still load it. `disabled_skills` removes
selected names entirely. The `enabled`, `codex`, `claude`, `claude_plugins`, and
`builtin` settings control sources, with `claude = false` also disabling its
plugins.

Built-in skills (`BUILTIN_SKILLS`, currently `conversation-transfer`) are
embedded in the crate. `materialize_builtin(state)` writes each one to
`<state>/skills/builtin/<version>/<name>/SKILL.md`, creating owner-only (0700)
directories and a 0644 file through a temporary file and a rename. It rewrites a
file only when its bytes differ from the embedded ones, restores loosened modes,
and refuses directories that are symlinks or belong to another user. Pass the
returned root as `SkillPaths::builtin` (or `with_builtin`); discovery searches it
last, so any other skill with the same name replaces the built-in one without a
diagnostic.

The frontmatter starts and ends where the reference agent's does. After at
most one byte order mark the first line is `---`, and the next line that
starts with `---` closes it, whatever follows those dashes; a YAML `...` line
does not. A lone CR ends a line. So `body` strips exactly the frontmatter that
discovery read.

Loading checks the original path and canonical file identity, size, mtime, ctime,
and frontmatter SHA256 against discovery. Changed sources require rediscovery.
The body is read only at load time, bounded to 2 MiB by default, and returned as
an immutable UTF-8 copy with a full-source digest. This detects ordinary edits
and replacements, including edits that restore mtime; it is not an integrity
boundary against an actor who controls the filesystem and its metadata. Relative
references resolve against the canonical `SKILL.md` directory. The runtime owns
instruction precedence and must record the exact loaded source before adding it
to context. This module executes no scripts or resource hooks.

For a user's `/skill:name` command, `body` strips a loaded skill's frontmatter
and trims the rest as JavaScript trims, and `invocation_text` builds the
`<skill name="…" location="…">` block around it, with the command's arguments
after a blank line. The block names the path discovery found,
`SkillDescriptor::origin`, and its parent rather than the canonical path, so a
skill reached through a symlinked directory gives the reference agent's bytes.
`quip_types::skill_block` parses the block back for display.

`prompt_index` renders the model-visible metadata as escaped JSON with selection
instructions. With `native` enabled, `load_skill_definition` and `load_tool`
provide the agent-facing tool. Successful loads store exact UTF-8 Markdown as a
verified blob and return a typed `ContentBlock::Skill` with a source location
and checksum. Captured home paths use `~/`, and overrides have read-only
`quip-resource://` locations. A directory link keeps its discovered label.
When only the skill file is linked, model reads resolve siblings beside the
canonical file. For a target outside the captured roots, the location contains
the escaped discovery label and a digest of the target path. Retargeting
that link invalidates the location. A path that cannot be advertised as UTF-8
produces a diagnostic without excluding later skills. The execution limit is 2 MiB, including
frontmatter; oversized sources fail explicitly. Skill instructions are never
truncated into an ordinary output excerpt.

The caller supplies `ActiveSkill` references from the current context. Loading
the same name, path, and digest returns an acknowledgment without another body
copy. A compacted-away skill can be loaded again. The executor journals these
results before inference and refreshes only already-loaded bodies at the next
turn boundary, recording context edits when sources change or become disabled.
Unused skill bodies remain unread. Original tool outcomes and blobs remain
available for historical replay.

## Checks

```sh
cargo test -p quip-tools --all-features
cargo +1.89.0 test -p quip-tools --all-features
cargo clippy -p quip-tools --all-targets --all-features -- -D warnings
cargo check -p quip-tools --no-default-features --features sdk --all-targets
cargo check -p quip-tools --no-default-features --all-targets
cargo build -p quip-hello-extension
```

Tests use synthetic temporary projects and processes. They do not run inference,
install engines, or modify live user files. The behavior contract comes from the
pinned reference baseline recorded in the repository's implementation plan; the
native implementation runs no upstream code.

To exercise the installed Lightpanda binary and local web fixtures, set
`QUIP_TEST_LIGHTPANDA` to the absolute binary path and run
`cargo test -p quip-tools --test lightpanda_smoke -- --ignored`. Set
`QUIP_TEST_LIGHTPANDA_WEB=1` to include public keyless search.
