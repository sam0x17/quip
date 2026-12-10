//! `search`: finding text in what the client shows and in a repository.
//!
//! The transcript, picker and tree cases drive `quip_tui::bench` on the
//! client's own data structures; `native_grep` runs the `grep` tool of
//! `quip-tools` on a synthetic repository.

use super::{
    Case, Context, Throughput, current_thread, timed,
    tui::{ChatWindow, SIZE},
};
use crate::{
    Error,
    synth::{SplitMix64, corpus},
};
use quip_tools::{
    ToolError,
    native::{
        ArtifactSink, Cancellation, NativeTools, ObserverFuture, ProcessObserver, ToolContext,
        ToolLimits,
    },
};
use quip_tui::{
    TerminalMode,
    bench::{HeadlessChat, PickerEntry, TranscriptSearch},
};
use quip_types::{
    BlobRef, Branch, NodeId, ProcessIdentity, Session, SessionId, SessionTreeEntry,
    SessionTreePage, TreeEntryKind,
};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    hint::black_box,
    io::Read,
    path::Path,
    sync::{Arc, Mutex},
};

/// The widths the transcript is indexed at.
const WIDTHS: [u16; 3] = [80, 120, 200];

/// What the transcript search looks for: a word the synthetic answers use.
const QUERY: &str = "parser";

/// The notice that replaces the rows above the client's cap.
const ROWS_OMITTED: &str = "[Earlier display rows omitted";

/// Files of the synthetic repository per directory.
const FILES_PER_DIRECTORY: usize = 100;

/// One file in this many holds the needle `native_grep` looks for.
const NEEDLE_EVERY: usize = 1_000;

const NEEDLE: &str = "QUIP_PERF_NEEDLE";

pub(super) fn cases(context: &Context) -> Result<Vec<Case>, Error> {
    let window = ChatWindow::load(context, "search")?;
    let mut cases = Vec::new();

    // Ctrl+Shift+F over the rendered transcript of a saturated window: the
    // index built for a new set of rows, and a query matched against an
    // index already built.
    let mut chat = window.saturated()?.chat(TerminalMode::Fullscreen);
    for width in WIDTHS {
        let rows = Arc::new(chat.transcript_rows(width));
        if !rows.text().contains(QUERY) {
            return Err(Error::Fixture(format!(
                "the transcript at {width} columns never says {QUERY:?}"
            )));
        }
        if !rows.text().contains(ROWS_OMITTED) {
            return Err(Error::Fixture(format!(
                "the saturated transcript at {width} columns has {} rows, short of the cap",
                rows.len()
            )));
        }
        let count = rows.len() as u64;
        let build = rows.clone();
        cases.push(Case::new(
            format!("transcript_index/build/{width}"),
            Some(Throughput::Elements(count)),
            move |iterations| {
                timed(iterations, || {
                    let mut search = TranscriptSearch::new(QUERY);
                    black_box(search.refresh(&build));
                })
            },
        ));
        let mut search = TranscriptSearch::new(QUERY);
        search.refresh(&rows);
        let mut narrowed = false;
        cases.push(Case::new(
            format!("transcript_index/search/{width}"),
            Some(Throughput::Elements(count)),
            move |iterations| {
                timed(iterations, || {
                    // "parsers" and back: each query is matched again.
                    if narrowed {
                        search.pop();
                    } else {
                        search.push('s');
                    }
                    narrowed = !narrowed;
                    black_box(search.refresh(&rows));
                })
            },
        ));
    }

    // The picker's query over every chat in scope.
    let chats = context.scale().pick(256, 4096);
    let mut picker = HeadlessChat::new(SIZE.0, SIZE.1);
    picker.show_picker(picker_entries(&window.session, chats));
    picker
        .set_draft("lexer")
        .map_err(|error| Error::Fixture(format!("picker query: {error}")))?;
    if picker.picker_matches() != chats.div_ceil(5) {
        return Err(Error::Fixture(format!(
            "the picker kept {} of {chats} chats for \"lexer\"",
            picker.picker_matches()
        )));
    }
    let queries = ["lexer", "parser docs"];
    let mut query = 0;
    cases.push(Case::new(
        "picker_filter/4096",
        Some(Throughput::Elements(chats as u64)),
        move |iterations| {
            timed(iterations, || {
                query += 1;
                picker
                    .set_draft(queries[query % 2])
                    .expect("a picker query");
                black_box(picker.picker_matches());
            })
        },
    ));

    // `/tree`'s query over a long session's entries: each key rebuilds the
    // visible rows.
    let entries = context.scale().pick(1_000, 20_000);
    let mut tree = window.chat(TerminalMode::Fullscreen);
    tree.open_tree(tree_page(&window.session, &window.branch, entries));
    if !tree.tree_shown() {
        return Err(Error::Fixture("the tree did not open".into()));
    }
    tree.type_text("opa");
    let mut typed = false;
    cases.push(Case::new(
        "tree_filter/20k",
        Some(Throughput::Elements(entries as u64)),
        move |iterations| {
            timed(iterations, || {
                if typed {
                    tree.backspace();
                } else {
                    tree.type_text("l");
                }
                typed = !typed;
            })
        },
    ));

    // The model's `grep` over a repository, every file searched.
    let files = context.scale().pick(500, 20_000);
    let repository = context.scratch("search-repository");
    synthetic_repository(&repository, files)?;
    let tools = NativeTools::new();
    let tool_context = tool_context(&repository)?;
    let runtime = current_thread()?;
    let arguments = serde_json::json!({
        "pattern": NEEDLE,
        "literal": true,
        "limit": 1_000,
    });
    let found = runtime
        .block_on(tools.execute(
            "grep",
            arguments.clone(),
            &tool_context,
            Cancellation::new(),
        ))
        .map_err(|error| Error::Fixture(format!("grep: {error}")))?;
    let expected = files.div_ceil(NEEDLE_EVERY);
    let text = serde_json::to_string(&found.content)?;
    if text.matches(NEEDLE).count() != expected {
        return Err(Error::Fixture(format!(
            "grep found {} needles, not {expected}: {text}",
            text.matches(NEEDLE).count()
        )));
    }
    cases.push(Case::new(
        "native_grep/synthetic_repo_20k_files",
        Some(Throughput::Elements(files as u64)),
        move |iterations| {
            timed(iterations, || {
                black_box(
                    runtime
                        .block_on(tools.execute(
                            "grep",
                            arguments.clone(),
                            &tool_context,
                            Cancellation::new(),
                        ))
                        .expect("grep"),
                );
            })
        },
    ));
    Ok(cases)
}

/// `count` chats in the picker, newest first, one in five about the lexer.
fn picker_entries(template: &Session, count: usize) -> Vec<PickerEntry> {
    (0..count)
        .map(|index| {
            let id = SessionId::new();
            let topic = if index % 5 == 0 { "lexer" } else { "parser" };
            PickerEntry {
                session: Session {
                    id,
                    root_id: id,
                    parent_id: None,
                    cwd: "/work/project".into(),
                    name: format!("chat {index} about the {topic}"),
                    updated_at: template.updated_at.saturating_sub(index as u64),
                    ..template.clone()
                },
                first_prompt: Some(format!("Fix the {topic} in module {index}")),
                message_count: 2 + index as u64 % 40,
            }
        })
        .collect()
}

/// The first page of `/tree` for `entries` alternating prompts and answers
/// on one path, newest first, as the daemon sends it.
fn tree_page(session: &Session, branch: &Branch, entries: usize) -> SessionTreePage {
    let mut rng = SplitMix64::new(0x7e_e5);
    let mut parent = None;
    let mut page: Vec<_> = (0..entries)
        .map(|index| {
            let id = NodeId::new();
            let entry = SessionTreeEntry {
                id,
                parent,
                kind: if index % 2 == 0 {
                    TreeEntryKind::User
                } else {
                    TreeEntryKind::Assistant
                },
                preview: format!(
                    "{} {}",
                    ["opal", "jade", "onyx"][index % 3],
                    corpus::sentence(&mut rng)
                ),
                on_active_path: true,
                label: None,
                label_timestamp: None,
            };
            parent = Some(id);
            entry
        })
        .collect();
    page.reverse();
    SessionTreePage {
        session: session.clone(),
        branch: Branch {
            head: parent,
            ..branch.clone()
        },
        entries: page,
        next: None,
    }
}

/// Writes `files` source files of about 2 KiB in directories of
/// [`FILES_PER_DIRECTORY`], one in [`NEEDLE_EVERY`] holding [`NEEDLE`].
fn synthetic_repository(root: &Path, files: usize) -> Result<(), Error> {
    let mut rng = SplitMix64::new(0x5e_a2_c4);
    for index in 0..files {
        let directory = root.join(format!("module_{:03}", index / FILES_PER_DIRECTORY));
        if index % FILES_PER_DIRECTORY == 0 {
            fs::create_dir_all(&directory)?;
        }
        let mut text = corpus::code(&mut rng, 2 * 1024);
        if index % NEEDLE_EVERY == 0 {
            text.push_str(&format!("// {NEEDLE} {index}\n"));
        }
        fs::write(directory.join(format!("file_{index:05}.rs")), text)?;
    }
    Ok(())
}

fn tool_context(cwd: &Path) -> Result<ToolContext, Error> {
    Ok(ToolContext {
        cwd: cwd.canonicalize()?,
        shell: "/bin/sh".into(),
        // `grep` starts no process.
        exec_helper: "/usr/bin/false".into(),
        environment: Vec::new(),
        limits: ToolLimits::default(),
        artifacts: Arc::new(Artifacts::default()),
        process_observer: Arc::new(NoProcesses),
        jobs: None,
    })
}

/// Tool output kept in memory, should a result be too long to inline.
#[derive(Default)]
struct Artifacts(Mutex<HashMap<String, Vec<u8>>>);

impl ArtifactSink for Artifacts {
    fn store(
        &self,
        media_type: &str,
        reader: &mut dyn Read,
        max_bytes: u64,
    ) -> Result<BlobRef, ToolError> {
        let mut bytes = Vec::new();
        reader.take(max_bytes).read_to_end(&mut bytes)?;
        let sha256: String = Sha256::digest(&bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let reference = BlobRef {
            sha256: sha256.clone(),
            byte_length: bytes.len() as u64,
            media_type: media_type.into(),
        };
        self.0.lock().expect("artifacts").insert(sha256, bytes);
        Ok(reference)
    }

    fn open(&self, reference: &BlobRef) -> Result<Box<dyn Read + Send>, ToolError> {
        let bytes = self
            .0
            .lock()
            .expect("artifacts")
            .get(&reference.sha256)
            .cloned()
            .ok_or_else(|| ToolError::Invalid("no such artifact".into()))?;
        Ok(Box::new(std::io::Cursor::new(bytes)))
    }
}

/// `grep` starts no process.
struct NoProcesses;

impl ProcessObserver for NoProcesses {
    fn spawned(&self, _process: ProcessIdentity) -> ObserverFuture<'_> {
        Box::pin(async { Ok(()) })
    }
}
