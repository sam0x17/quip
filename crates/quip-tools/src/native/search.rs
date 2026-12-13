#[path = "search_walk.rs"]
mod walk;
use walk::collect_entries;

use super::{
    Cancellation, DisplayMode, OutputCapture, ToolContext, check_cancelled, display,
    resolve_read_path,
};
use crate::{FindArgs, GrepArgs, LsArgs, ToolError, ToolResult};
use globset::{GlobBuilder, GlobMatcher};
use quip_types::ToolDisplay;

use regex::bytes::{Regex, RegexBuilder};
use serde_json::json;
use std::{
    collections::{BTreeSet, VecDeque},
    fs::{self, File},
    io::{BufRead, BufReader, Read, Seek},
    os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
    path::{Path, PathBuf},
    time::Instant,
};

const MAX_PATTERN_BYTES: usize = 64 * 1024;
const MAX_CONTEXT_LINES: usize = 10_000;
const MAX_DEPTH: usize = 256;

struct Budget<'a> {
    context: &'a ToolContext,
    cancellation: &'a Cancellation,
    started: Instant,
    input_bytes: u64,
    control_bytes: u64,
    entries: usize,
    reasons: BTreeSet<&'static str>,
    inaccessible: usize,
    binary_files: usize,
}

impl<'a> Budget<'a> {
    fn new(context: &'a ToolContext, cancellation: &'a Cancellation) -> Self {
        Self {
            context,
            cancellation,
            started: Instant::now(),
            input_bytes: 0,
            control_bytes: 0,
            entries: 0,
            reasons: BTreeSet::new(),
            inaccessible: 0,
            binary_files: 0,
        }
    }

    fn checkpoint(&mut self) -> Result<bool, ToolError> {
        check_cancelled(self.cancellation)?;
        if self.started.elapsed() >= self.context.limits.max_execution_time {
            self.reasons.insert("time_limit");
            return Ok(false);
        }
        Ok(true)
    }

    fn input(&mut self, bytes: usize) -> bool {
        self.input_bytes = self.input_bytes.saturating_add(bytes as u64);
        if self.input_bytes > self.context.limits.max_search_bytes {
            self.reasons.insert("input_byte_limit");
            false
        } else {
            true
        }
    }

    fn entry(&mut self) -> bool {
        if self.entries >= self.context.limits.max_search_entries {
            self.reasons.insert("entry_limit");
            false
        } else {
            self.entries += 1;
            true
        }
    }

    fn annotate(&self, mut details: serde_json::Value) -> serde_json::Value {
        details["entries_scanned"] = self.entries.into();
        details["input_bytes"] = self.input_bytes.into();
        details["incomplete"] = (!self.reasons.is_empty()).into();
        details["incomplete_reasons"] = json!(self.reasons);
        details["inaccessible_entries"] = self.inaccessible.into();
        details["binary_files_skipped"] = self.binary_files.into();
        details
    }
}

struct Rows {
    output: OutputCapture,
    count: usize,
}

impl Rows {
    fn new(context: &ToolContext) -> Result<Self, ToolError> {
        Ok(Self {
            output: OutputCapture::new(context, DisplayMode::Head)?,
            count: 0,
        })
    }

    fn push(&mut self, row: &[u8]) -> Result<bool, ToolError> {
        if self.count != 0 && !self.output.push(b"\n")? {
            return Ok(false);
        }
        self.count += 1;
        self.output.push(row)
    }

    fn finish(
        mut self,
        budget: &Budget<'_>,
        details: serde_json::Value,
        empty: &str,
        limit_notice: Option<String>,
    ) -> Result<ToolResult, ToolError> {
        if self.count == 0 {
            self.push(if budget.reasons.is_empty() {
                empty.as_bytes()
            } else {
                b"No results in the portion searched."
            })?;
        }
        if let Some(notice) = limit_notice {
            self.push(format!("\n[{notice}]").as_bytes())?;
        }
        if !budget.reasons.is_empty() {
            self.push(
                format!(
                    "\n[Search incomplete: {}. Narrow the path/pattern or adjust the configured resource limits.]",
                    budget.reasons.iter().copied().collect::<Vec<_>>().join(", ")
                )
                .as_bytes(),
            )?;
        }
        self.output
            .finish(budget.annotate(details), !budget.reasons.is_empty())
    }
}

/// A search's display lines are its results: matches or entries, without
/// context lines and notices.
fn rows(results: usize) -> serde_json::Value {
    display(ToolDisplay {
        lines: Some(results as u64),
        ..ToolDisplay::default()
    })
}

struct Entry {
    path: PathBuf,
    directory: bool,
}

fn inside_repository(path: &Path) -> bool {
    path.ancestors()
        .take(MAX_DEPTH)
        .any(|ancestor| ancestor.join(".git").exists())
}

fn check_pattern(pattern: &str) -> Result<(), ToolError> {
    if pattern.len() > MAX_PATTERN_BYTES || pattern.contains('\0') {
        return Err(ToolError::Invalid(
            "search pattern exceeds 64 KiB or contains NUL".into(),
        ));
    }
    Ok(())
}

fn strip_dot_prefix(mut pattern: &str) -> &str {
    while let Some(stripped) = pattern.strip_prefix("./") {
        pattern = stripped;
    }
    pattern
}

fn display_path<'a>(path: &'a Path, root: &Path) -> &'a [u8] {
    path.strip_prefix(root)
        .unwrap_or(path)
        .as_os_str()
        .as_bytes()
}

fn find_matcher(pattern: &str) -> Result<(GlobMatcher, bool, bool), ToolError> {
    check_pattern(pattern)?;
    let pattern = strip_dot_prefix(pattern);
    let path_pattern = pattern.contains('/');
    let absolute_pattern = Path::new(pattern).is_absolute();
    let matcher = GlobBuilder::new(pattern)
        .case_insensitive(pattern == pattern.to_lowercase())
        .literal_separator(true)
        .backslash_escape(true)
        .build()
        .map_err(|error| ToolError::Invalid(format!("invalid glob: {error}")))?
        .compile_matcher();
    Ok((matcher, path_pattern, absolute_pattern))
}

pub(crate) fn find(
    args: FindArgs,
    context: &ToolContext,
    cancellation: &Cancellation,
) -> Result<ToolResult, ToolError> {
    let logical_root = resolve_read_path(context, args.path.as_deref().unwrap_or("."))?;
    let root = fs::canonicalize(&logical_root)?;
    if !fs::metadata(&root)?.is_dir() {
        return Err(ToolError::Invalid("find path must be a directory".into()));
    }
    let (matcher, path_pattern, absolute_pattern) = find_matcher(&args.pattern)?;
    let effective_limit = args.limit.unwrap_or(1000).max(1);
    let mut budget = Budget::new(context, cancellation);
    let entries = collect_entries(&root, inside_repository(&root), None, false, &mut budget)?;
    let mut output = Rows::new(context)?;
    let mut matches = 0usize;
    let mut limited = false;
    for entry in entries {
        if !budget.checkpoint()? {
            break;
        }
        let relative = entry.path.strip_prefix(&root).unwrap_or(&entry.path);
        let logical_path = logical_root.join(relative);
        let candidate = if absolute_pattern {
            logical_path.as_path()
        } else if path_pattern {
            relative
        } else {
            Path::new(entry.path.file_name().unwrap_or_default())
        };
        if !matcher.is_match(candidate) {
            continue;
        }
        if matches >= effective_limit {
            limited = true;
            break;
        }
        matches += 1;
        let mut name = display_path(&entry.path, &root).to_vec();
        if entry.directory {
            name.push(b'/');
        }
        if !output.push(&name)? {
            break;
        }
    }
    output.finish(
        &budget,
        json!({"matches": matches, "result_limit_reached": limited, "limit": effective_limit, "display": rows(matches)}),
        "No files found matching pattern",
        limited.then(|| {
            format!("{effective_limit} results limit reached. Increase limit or refine pattern.")
        }),
    )
}

pub(crate) fn ls(
    args: LsArgs,
    context: &ToolContext,
    cancellation: &Cancellation,
) -> Result<ToolResult, ToolError> {
    let root = resolve_read_path(context, args.path.as_deref().unwrap_or("."))?;
    if !fs::metadata(&root)?.is_dir() {
        return Err(ToolError::Invalid("ls path must be a directory".into()));
    }
    let effective_limit = args.limit.unwrap_or(500).max(1);
    let mut budget = Budget::new(context, cancellation);
    let mut names = Vec::new();
    let mut name_bytes = 0usize;
    for entry in fs::read_dir(&root)? {
        if !budget.checkpoint()? || !budget.entry() {
            break;
        }
        let entry = entry?;
        let Ok(metadata) = fs::metadata(entry.path()) else {
            // The listing omits dangling links and entries which cannot be statted.
            continue;
        };
        let mut name = entry.file_name().as_bytes().to_vec();
        if metadata.is_dir() {
            name.push(b'/');
        }
        if name_bytes.saturating_add(name.len()) > context.limits.max_search_path_bytes {
            budget.reasons.insert("path_byte_limit");
            break;
        }
        name_bytes += name.len();
        names.push(name);
    }
    names.sort_by_cached_key(|name| (String::from_utf8_lossy(name).to_lowercase(), name.clone()));
    let limited = names.len() > effective_limit;
    let mut returned = 0usize;
    let mut output = Rows::new(context)?;
    for name in names.into_iter().take(effective_limit) {
        if !budget.checkpoint()? || !output.push(&name)? {
            break;
        }
        returned += 1;
    }
    output.finish(
        &budget,
        json!({"entries": returned, "entry_limit_reached": limited, "limit": effective_limit, "display": rows(returned)}),
        "(empty directory)",
        limited
            .then(|| format!("{effective_limit} entries limit reached. Increase limit for more.")),
    )
}

fn build_regex(args: &GrepArgs) -> Result<Regex, ToolError> {
    check_pattern(&args.pattern)?;
    let pattern = if args.literal {
        regex::escape(&args.pattern)
    } else {
        args.pattern.clone()
    };
    RegexBuilder::new(&pattern)
        .case_insensitive(args.ignore_case)
        .size_limit(4 * 1024 * 1024)
        .dfa_size_limit(8 * 1024 * 1024)
        .build()
        .map_err(|error| ToolError::Invalid(format!("invalid regex: {error}")))
}

fn binary(file: &mut File, budget: &mut Budget<'_>) -> Result<Option<bool>, ToolError> {
    let mut buffer = [0u8; 64 * 1024];
    let mut file_bytes = 0u64;
    loop {
        if !budget.checkpoint()? {
            return Ok(None);
        }
        let count = file.read(&mut buffer)?;
        if count == 0 {
            file.rewind()?;
            return Ok(Some(false));
        }
        file_bytes += count as u64;
        if !budget.input(count) {
            return Ok(None);
        }
        if file_bytes > budget.context.limits.max_file_bytes {
            budget.reasons.insert("file_byte_limit");
            return Ok(None);
        }
        if buffer[..count].contains(&0) {
            budget.binary_files += 1;
            return Ok(Some(true));
        }
    }
}

enum Line {
    Bytes(Vec<u8>),
    Oversized,
    End,
    Exhausted,
}

/// `read_until` can allocate a whole hostile single line. Consume bounded
/// fill_buf chunks, dropping oversized lines while retaining accurate numbering.
fn line(reader: &mut impl BufRead, budget: &mut Budget<'_>) -> Result<Line, ToolError> {
    let mut bytes = Vec::new();
    let mut oversized = false;
    let mut had_bytes = false;
    loop {
        if !budget.checkpoint()? {
            return Ok(Line::Exhausted);
        }
        let input = reader.fill_buf()?;
        if input.is_empty() {
            return Ok(if oversized {
                Line::Oversized
            } else if had_bytes {
                Line::Bytes(bytes)
            } else {
                Line::End
            });
        }
        let end = input.iter().position(|byte| *byte == b'\n');
        let count = end.map_or(input.len(), |index| index + 1);
        if !budget.input(count) {
            return Ok(Line::Exhausted);
        }
        had_bytes = true;
        let content_count = end.unwrap_or(count);
        if !oversized {
            if bytes.len().saturating_add(content_count) > budget.context.limits.max_line_bytes {
                bytes.clear();
                oversized = true;
                budget.reasons.insert("line_byte_limit");
            } else {
                bytes.extend_from_slice(&input[..content_count]);
            }
        }
        reader.consume(count);
        if end.is_some() {
            return Ok(if oversized {
                Line::Oversized
            } else {
                Line::Bytes(bytes)
            });
        }
    }
}

fn grep_row(
    output: &mut Rows,
    name: &[u8],
    number: u64,
    bytes: &[u8],
    matched: bool,
) -> Result<bool, ToolError> {
    let separator = if matched { ':' } else { '-' };
    let mut prefix = name.to_vec();
    prefix.extend_from_slice(format!("{separator}{number}{separator} ").as_bytes());
    // Match the upstream display normalization of a trailing CR without changing the
    // bytes against which the expression was matched.
    let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
    prefix.extend_from_slice(bytes);
    output.push(&prefix)
}

pub(crate) fn grep(
    args: GrepArgs,
    context: &ToolContext,
    cancellation: &Cancellation,
) -> Result<ToolResult, ToolError> {
    let root = resolve_read_path(context, args.path.as_deref().unwrap_or("."))?;
    let metadata = fs::metadata(&root)?;
    if !metadata.is_dir() && !metadata.is_file() {
        return Err(ToolError::Invalid(
            "grep path must be a regular file or directory".into(),
        ));
    }
    let root = if metadata.is_dir() {
        fs::canonicalize(&root)?
    } else {
        root
    };
    let regex = build_regex(&args)?;
    let context_lines = args.context.unwrap_or(0);
    if context_lines > MAX_CONTEXT_LINES {
        return Err(ToolError::Invalid(format!(
            "grep context cannot exceed {MAX_CONTEXT_LINES} lines"
        )));
    }
    let effective_limit = args.limit.unwrap_or(100).max(1);
    let mut budget = Budget::new(context, cancellation);
    let entries = if metadata.is_dir() {
        collect_entries(&root, true, args.glob.as_deref(), true, &mut budget)?
    } else {
        // Explicit file roots are searched even when ignored or symlinked.
        vec![Entry {
            path: root.clone(),
            directory: false,
        }]
    };
    let mut output = Rows::new(context)?;
    let mut matches = 0usize;
    let mut limited = false;
    let mut finished = false;
    for entry in entries {
        if finished || !budget.checkpoint()? {
            break;
        }
        let mut file = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
            .open(&entry.path)
        {
            Ok(file) => file,
            Err(_) => {
                budget.inaccessible += 1;
                budget.reasons.insert("inaccessible_file");
                continue;
            }
        };
        if !file.metadata()?.is_file() {
            budget.reasons.insert("changed_file_type");
            continue;
        }
        if file.metadata()?.len() > context.limits.max_file_bytes {
            budget.reasons.insert("file_byte_limit");
            continue;
        }
        match binary(&mut file, &mut budget)? {
            Some(true) => continue,
            Some(false) => {}
            None => break,
        }
        let name = if metadata.is_dir() {
            display_path(&entry.path, &root).to_vec()
        } else {
            root.file_name().unwrap_or_default().as_bytes().to_vec()
        };
        let mut reader = BufReader::new(file);
        let mut number = 0u64;
        let mut before = VecDeque::<(u64, Vec<u8>)>::new();
        let mut before_bytes = 0usize;
        let mut last_output = 0u64;
        let mut trailing_end = 0u64;
        loop {
            let bytes = match line(&mut reader, &mut budget)? {
                Line::Bytes(bytes) => bytes,
                Line::Oversized => {
                    number += 1;
                    before.clear();
                    before_bytes = 0;
                    continue;
                }
                Line::End => break,
                Line::Exhausted => {
                    finished = true;
                    break;
                }
            };
            number += 1;
            let matched = regex.is_match(&bytes);
            if matches >= effective_limit {
                if matched {
                    limited = true;
                }
                if number <= trailing_end && !grep_row(&mut output, &name, number, &bytes, false)? {
                    finished = true;
                    break;
                }
                if limited && number >= trailing_end {
                    finished = true;
                    break;
                }
                continue;
            }
            if matched {
                for (before_number, before_line) in &before {
                    if *before_number > last_output {
                        if !grep_row(&mut output, &name, *before_number, before_line, false)? {
                            finished = true;
                            break;
                        }
                        last_output = *before_number;
                    }
                }
                if finished {
                    break;
                }
                matches += 1;
                if !grep_row(&mut output, &name, number, &bytes, true)? {
                    finished = true;
                    break;
                }
                last_output = number;
                trailing_end = number.saturating_add(context_lines as u64);
            } else if number <= trailing_end {
                if !grep_row(&mut output, &name, number, &bytes, false)? {
                    finished = true;
                    break;
                }
                last_output = number;
            }
            if context_lines > 0 {
                before_bytes = before_bytes.saturating_add(bytes.len());
                before.push_back((number, bytes));
                while before.len() > context_lines
                    || before_bytes > context.limits.max_search_path_bytes
                {
                    if before.len() <= context_lines {
                        budget.reasons.insert("context_byte_limit");
                    }
                    if let Some((_, removed)) = before.pop_front() {
                        before_bytes -= removed.len();
                    }
                }
            }
        }
    }
    output.finish(
        &budget,
        json!({"matches": matches, "match_limit_reached": limited, "limit": effective_limit, "display": rows(matches)}),
        "No matches found",
        limited.then(|| {
            format!("{effective_limit} matches limit reached. Increase limit or refine pattern.")
        }),
    )
}
