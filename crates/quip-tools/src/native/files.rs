use super::{
    Cancellation, DisplayMode, OutputCapture, ToolContext, check_cancelled, display, resolve_path,
    resolve_read_path,
};
use crate::{EditArgs, ReadArgs, ToolError, ToolResult, WriteArgs};
use quip_types::{ContentBlock, DiffCounter, DiffStat, MAX_UPLOAD_IMAGE_BYTES, ToolDisplay};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};

mod edit_diagnostics;

pub(crate) fn read(
    args: ReadArgs,
    ctx: &ToolContext,
    cancel: &Cancellation,
) -> Result<ToolResult, ToolError> {
    if args.path.is_some() == args.blob.is_some() {
        return Err(ToolError::Invalid(
            "supply exactly one of path or blob".into(),
        ));
    }
    let byte_mode = args.byte_offset.is_some() || args.byte_limit.is_some();
    if byte_mode && (args.offset.is_some() || args.limit.is_some()) {
        return Err(ToolError::Invalid(
            "byte ranges and line ranges cannot be combined".into(),
        ));
    }
    if args.offset == Some(0) || args.limit == Some(0) || args.byte_limit == Some(0) {
        return Err(ToolError::Invalid(
            "line offset and range limits must be positive".into(),
        ));
    }
    check_cancelled(cancel)?;
    let mut source: Box<dyn Read + Send>;
    let length;
    let mut remaining_skip = args.byte_offset.unwrap_or(0);
    if let Some(path) = &args.path {
        let path = resolve_read_path(ctx, path)?;
        let mut file = open_regular(&path)?;
        let metadata = file.metadata()?;
        length = metadata.len();
        if byte_mode {
            file.seek(SeekFrom::Start(remaining_skip))?;
            remaining_skip = 0;
        }
        source = Box::new(file);
    } else {
        let reference = args.blob.as_ref().expect("validated source");
        length = reference.byte_length;
        source = ctx.artifacts.open(reference)?;
    }
    let started = Instant::now();
    let mut reader = BufReader::with_capacity(16 * 1024, &mut source);
    if byte_mode {
        if args.byte_offset.unwrap_or(0) > length {
            return Err(ToolError::Invalid(
                "byte offset is beyond the end of the source".into(),
            ));
        }
        while remaining_skip > 0 {
            check_read_budget(cancel, started, ctx)?;
            let available = reader.fill_buf()?;
            if available.is_empty() {
                break;
            }
            let count = available
                .len()
                .min(usize::try_from(remaining_skip).unwrap_or(usize::MAX));
            reader.consume(count);
            remaining_skip -= count as u64;
        }
        let requested = args.byte_limit.unwrap_or(ctx.limits.max_inline_bytes);
        if requested as u64 > ctx.limits.max_artifact_bytes {
            return Err(ToolError::Invalid(
                "byte limit exceeds the output capture limit".into(),
            ));
        }
        let mut capture = OutputCapture::new(ctx, DisplayMode::Head)?;
        let mut remaining = requested;
        while remaining > 0 {
            check_read_budget(cancel, started, ctx)?;
            let available = reader.fill_buf()?;
            if available.is_empty() {
                break;
            }
            let count = available.len().min(remaining);
            let complete = capture.push(&available[..count])?;
            reader.consume(count);
            remaining -= count;
            if !complete {
                break;
            }
        }
        let next = args
            .byte_offset
            .unwrap_or(0)
            .saturating_add(capture.captured_bytes());
        return capture.finish(json!({"byte_offset": args.byte_offset.unwrap_or(0), "next_byte_offset": next, "source_bytes":length, "has_more":next < length}), false);
    }
    if let Some(media_type) = image_type(reader.fill_buf()?) {
        if length > ctx.limits.max_file_bytes || length > ctx.limits.max_artifact_bytes {
            return Err(ToolError::Invalid(
                "image exceeds the configured file limit".into(),
            ));
        }
        // A larger image cannot be displayed or sent with the next request.
        // Keep the turn usable and enforce the same bound if the file grows.
        if length > MAX_UPLOAD_IMAGE_BYTES as u64 {
            return Err(ToolError::Invalid(format!(
                "image exceeds the {} MiB preview limit. Read a smaller copy or use byte_offset and byte_limit for raw bytes.",
                MAX_UPLOAD_IMAGE_BYTES / (1024 * 1024)
            )));
        }
        let mut checked = CheckedReader {
            reader: &mut reader,
            cancel,
            started,
            ctx,
        };
        let reference = ctx.artifacts.store(
            media_type,
            &mut checked,
            ctx.limits
                .max_file_bytes
                .min(ctx.limits.max_artifact_bytes)
                .min(MAX_UPLOAD_IMAGE_BYTES as u64),
        )?;
        return Ok(ToolResult {
            content: vec![ContentBlock::Image {
                source: reference.clone(),
            }],
            is_error: false,
            full_output: Some(reference),
            structured_content: json!({"media_type":media_type,"source_bytes":length}),
        });
    }
    let offset = args.offset.unwrap_or(1);
    let mut current_line = 1u64;
    let mut scanned = 0u64;
    let mut shown = 0usize;
    let mut in_shown_line = false;
    let mut capture = OutputCapture::new(ctx, DisplayMode::Head)?;
    let mut exhausted = false;
    loop {
        check_read_budget(cancel, started, ctx)?;
        if args.limit.is_some_and(|limit| shown >= limit) {
            break;
        }
        let available = reader.fill_buf()?;
        if available.is_empty() {
            exhausted = true;
            break;
        }
        let remaining = ctx.limits.max_file_bytes.saturating_sub(scanned);
        if remaining == 0 {
            return Err(ToolError::Invalid(
                "read scan exceeds the configured file limit; use a byte range".into(),
            ));
        }
        let count = available
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(available.len(), |index| index + 1)
            .min(usize::try_from(remaining).unwrap_or(usize::MAX));
        let ended = available[count - 1] == b'\n';
        let complete = if current_line >= offset {
            in_shown_line = true;
            capture.push(&available[..count])?
        } else {
            true
        };
        reader.consume(count);
        scanned += count as u64;
        if ended {
            current_line = current_line.saturating_add(1);
            if in_shown_line {
                shown += 1;
                in_shown_line = false;
            }
        }
        if !complete {
            break;
        }
    }
    if in_shown_line {
        shown += 1;
    }
    if offset > current_line && exhausted {
        return Err(ToolError::Invalid(format!(
            "line offset {offset} is beyond the end of the source"
        )));
    }
    let mut result = capture.finish(json!({"offset":offset,"lines_read":shown,"next_offset":offset.saturating_add(shown as u64),"source_bytes":length,"has_more":!exhausted && scanned < length}), false)?;
    let mut lines = shown as u64;
    if result.structured_content["display_truncated"] == true {
        lines = result.structured_content["display_complete_lines"]
            .as_u64()
            .unwrap_or(0);
        result.structured_content["next_offset"] = json!(offset.saturating_add(lines));
    }
    // The lines the model received, which next_offset continues after.
    result.structured_content["display"] = display(ToolDisplay {
        lines: Some(lines),
        ..ToolDisplay::default()
    });
    Ok(result)
}

fn check_read_budget(
    cancel: &Cancellation,
    started: Instant,
    ctx: &ToolContext,
) -> Result<(), ToolError> {
    check_cancelled(cancel)?;
    if started.elapsed() > ctx.limits.max_execution_time {
        return Err(ToolError::Invalid(
            "read exceeded the configured execution time".into(),
        ));
    }
    Ok(())
}

struct CheckedReader<'a> {
    reader: &'a mut dyn Read,
    cancel: &'a Cancellation,
    started: Instant,
    ctx: &'a ToolContext,
}
impl Read for CheckedReader<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        check_read_budget(self.cancel, self.started, self.ctx)
            .map_err(|error| std::io::Error::new(std::io::ErrorKind::Interrupted, error))?;
        self.reader.read(bytes)
    }
}

pub(super) use quip_types::image_media_type as image_type;

// A write can replace a file much larger than what was supplied. Do not
// build an unbounded line index merely to draw its optional preview.
const WRITE_DIFF_BYTES: u64 = 2 * 1024 * 1024;
const WRITE_DIFF_LINES: usize = 65_536;

// Only preflight failures are safe refusals. Even an error before the
// rename in atomic_replace can follow a durable directory creation.
pub(super) fn write_preflight_error(error: ToolError) -> ToolError {
    let reason = match error {
        ToolError::Invalid(reason) => reason,
        ToolError::Io(error) => error.to_string(),
        other => return other,
    };
    ToolError::Refused(format!(
        "{reason}. No write was started. Check the destination and content before retrying."
    ))
}

pub(crate) fn write(
    args: WriteArgs,
    ctx: &ToolContext,
    cancel: &Cancellation,
) -> Result<ToolResult, ToolError> {
    let budget = FileBudget::new(cancel, ctx.limits.max_execution_time);
    budget.check()?;
    if args.content.len() as u64 > ctx.limits.max_file_bytes {
        return Err(write_preflight_error(ToolError::Invalid(
            "write exceeds the configured file limit".into(),
        )));
    }
    let path = resolve_path(ctx, &args.path)
        .and_then(mutation_path)
        .map_err(write_preflight_error)?;
    let bytes = args.content.as_bytes();
    let preview_limit = WRITE_DIFF_BYTES.min(ctx.limits.max_file_bytes);
    // Equal-length content is still compared for the goal's change evidence,
    // even when the file is too large to diff.
    let snapshot = fs::symlink_metadata(&path)
        .ok()
        .filter(|meta| {
            meta.is_file()
                && (meta.len() == bytes.len() as u64
                    || (meta.len() <= preview_limit && bytes.len() as u64 <= preview_limit))
        })
        .and_then(|meta| {
            read_bounded_file(&path, meta.len(), &budget)
                .ok()
                .map(|before| (meta, before))
        });
    check_cancelled(cancel)?;
    let replaced = atomic_replace(&path, bytes, None, &budget)?;
    let before = match (&replaced, &snapshot) {
        (None, _) => Some(&[][..]),
        (Some(prior), Some((meta, data))) if same_revision(prior, meta) => Some(data.as_slice()),
        _ => None,
    };
    let changed = match &replaced {
        Some(meta) if meta.len() == bytes.len() as u64 => before.map(|data| data != bytes),
        _ => Some(true),
    };
    let mut result = ToolResult::text(format!(
        "Wrote {} bytes to {}.",
        args.content.len(),
        args.path
    ));
    let mut facts = ToolDisplay {
        lines: Some(args.content.lines().count() as u64),
        created: Some(replaced.is_none()),
        ..ToolDisplay::default()
    };
    result.structured_content = json!({
        "bytes_written": bytes.len(),
        "artifact_version": artifact_version(&path, bytes, changed),
        "patch": null,
    });
    // Only the saved display metadata receives the patch. The result sent to
    // the model remains the write receipt, even for a cut preview.
    if let Some(original) = before
        && changed == Some(true)
        && original.len() as u64 <= preview_limit
        && bytes.len() as u64 <= preview_limit
        && let Ok(original) = std::str::from_utf8(original)
        && let Some((patch, truncated)) = write_patch(original, &args, ctx, &mut facts)
    {
        result.structured_content["patch"] = patch.into();
        result.structured_content["display_truncated"] = truncated.into();
    }
    result.structured_content["display"] = display(facts);
    Ok(result)
}

fn write_patch(
    original: &str,
    args: &WriteArgs,
    ctx: &ToolContext,
    facts: &mut ToolDisplay,
) -> Option<(String, bool)> {
    let revised = &args.content;
    if original.contains('\0') || revised.contains('\0') {
        return None;
    }
    let old = normalize_lines(original);
    let new = normalize_lines(revised);
    if old == new
        || old
            .lines()
            .chain(new.lines())
            .nth(WRITE_DIFF_LINES)
            .is_some()
    {
        return None;
    }
    let diff = similar::TextDiff::configure()
        .timeout(Duration::from_millis(250))
        .diff_lines(&old, &new);
    let path = args.path.replace('\n', "\\n").replace('\r', "\\r");
    let from = if facts.created == Some(true) {
        "/dev/null".into()
    } else {
        format!("a/{path}")
    };
    let mut patch = diff
        .unified_diff()
        .context_radius(4)
        .header(&from, &format!("b/{path}"))
        .to_string();
    let stat = DiffStat::of_patch(&patch);
    facts.added = Some(stat.added);
    facts.removed = Some(stat.removed);
    facts.hunks = Some(stat.hunks);
    facts.file_lines = Some(new.lines().count() as u64);
    facts.final_newline = Some(new.ends_with('\n'));
    let full_len = patch.len();
    let mut end = ctx.limits.max_inline_bytes.min(full_len);
    while !patch.is_char_boundary(end) {
        end -= 1;
    }
    patch.truncate(end);
    if let Some((end, _)) = patch
        .match_indices('\n')
        .nth(ctx.limits.max_inline_lines - 1)
    {
        patch.truncate(end + 1);
    }
    let truncated = patch.len() < full_len;
    Some((patch, truncated))
}

// Only use this before the replacement. A failed durability check after
// rename, for example, still needs reconciliation.
fn edit_refusal(reason: String) -> ToolError {
    ToolError::Refused(format!("{reason}. {}", quip_types::EDIT_RETRY_GUIDANCE))
}

pub(super) fn preflight_error(error: ToolError) -> ToolError {
    match error {
        ToolError::Invalid(reason) => edit_refusal(reason),
        ToolError::Io(error) => edit_refusal(error.to_string()),
        other => other,
    }
}

struct EditMatch {
    index: usize,
    start: usize,
    end: usize,
    replacement: String,
}

/// Start the second search one character into the first match so it
/// catches overlapping occurrences too. The needle must be nonempty.
fn first_two(text: &str, needle: &str) -> Option<(usize, Option<usize>)> {
    let start = text.find(needle)?;
    let next = start
        + text[start..]
            .chars()
            .next()
            .expect("nonempty match")
            .len_utf8();
    Some((start, text[next..].find(needle).map(|offset| next + offset)))
}

pub(crate) fn edit(
    args: EditArgs,
    ctx: &ToolContext,
    cancel: &Cancellation,
) -> Result<ToolResult, ToolError> {
    let budget = FileBudget::new(cancel, ctx.limits.max_execution_time);
    budget.check()?;
    if args.edits.is_empty() || args.edits.len() > 1024 {
        return Err(edit_refusal(
            "edits must contain between 1 and 1024 replacements".into(),
        ));
    }
    let path = resolve_path(ctx, &args.path)
        .and_then(mutation_path)
        .map_err(preflight_error)?;
    let metadata = fs::metadata(&path)
        .map_err(ToolError::from)
        .map_err(preflight_error)?;
    if !metadata.is_file() || metadata.len() > ctx.limits.max_file_bytes {
        return Err(edit_refusal(
            "edit requires a regular file within the configured size limit".into(),
        ));
    }
    let raw =
        read_bounded_file(&path, ctx.limits.max_file_bytes, &budget).map_err(preflight_error)?;
    let original = std::str::from_utf8(&raw)
        .map_err(|_| edit_refusal("edit requires valid UTF-8 text".into()))?;
    let (bom, original) = original
        .strip_prefix('\u{feff}')
        .map_or(("", original), |text| ("\u{feff}", text));
    let normalized = normalize_lines(original);
    let mut matches = Vec::with_capacity(args.edits.len());
    let total = args.edits.len();
    for (index, replacement) in args.edits.iter().enumerate() {
        budget.check()?;
        let old = normalize_lines(&replacement.old_text);
        let label = || format!("Edit {} of {total}, edits[{index}].oldText", index + 1);
        if old.is_empty() {
            return Err(edit_refusal(format!("{} is empty", label())));
        }
        let Some((start, second)) = first_two(&normalized, &old) else {
            let hint = edit_diagnostics::missing(
                &path,
                original,
                &normalized,
                &old,
                &replacement.new_text,
                &matches,
            );
            return Err(edit_refusal(format!(
                "{} does not exactly match the original file. {hint}",
                label()
            )));
        };
        if let Some(second) = second {
            let hint = edit_diagnostics::ambiguous(original, &normalized, start, second);
            return Err(edit_refusal(format!(
                "{} is not unique in the original file. {hint}",
                label()
            )));
        }
        matches.push(EditMatch {
            index,
            start,
            end: start + old.len(),
            replacement: normalize_lines(&replacement.new_text),
        });
    }
    matches.sort_by_key(|entry| entry.start);
    if let Some(pair) = matches.windows(2).find(|pair| pair[0].end > pair[1].start) {
        let (a, b) = (pair[0].index, pair[1].index);
        return Err(edit_refusal(format!(
            "Edits {} and {} of {total} (edits[{a}] and edits[{b}]) overlap in the original file. Combine them into one replacement",
            a + 1,
            b + 1
        )));
    }
    let offsets: Vec<_> = matches
        .iter()
        .flat_map(|entry| [entry.start, entry.end])
        .collect();
    let mapped = original_offsets(original, &offsets);
    let mut revised = String::from(bom);
    let mut position = 0;
    let mut changes = Vec::with_capacity(matches.len());
    for (index, entry) in matches.iter().enumerate() {
        budget.check()?;
        let (original_start, original_end) = (mapped[2 * index], mapped[2 * index + 1]);
        append_preserving_breaks(&mut revised, &original[position..original_start]);
        let ending = line_ending(original, original_start);
        let replacement = entry.replacement.replace('\n', ending);
        append_preserving_breaks(&mut revised, &replacement);
        changes.push(json!({"original_start_byte":original_start + bom.len(),"original_end_byte":original_end + bom.len(),"line":normalized[..entry.start].bytes().filter(|&byte|byte==b'\n').count()+1,"replacement_bytes":replacement.len()}));
        position = original_end;
        if revised.len() as u64 > ctx.limits.max_file_bytes {
            return Err(edit_refusal(
                "edited file exceeds the configured file limit".into(),
            ));
        }
    }
    append_preserving_breaks(&mut revised, &original[position..]);
    if revised.as_bytes() == raw {
        return Err(edit_refusal("replacements produce no change".into()));
    }
    if revised.len() as u64 > ctx.limits.max_file_bytes {
        return Err(edit_refusal(
            "edited file exceeds the configured file limit".into(),
        ));
    }
    budget.check()?;
    let mut capture = OutputCapture::new(ctx, DisplayMode::Head)?;
    let new_normalized = normalize_lines(revised.strip_prefix('\u{feff}').unwrap_or(&revised));
    let diff = similar::TextDiff::configure()
        .timeout(
            budget
                .maximum
                .saturating_sub(budget.started.elapsed())
                .min(Duration::from_secs(5)),
        )
        .diff_lines(&normalized, &new_normalized);
    let old_label = format!("a/{}", args.path.replace('\n', "\\n").replace('\r', "\\r"));
    let new_label = format!("b/{}", args.path.replace('\n', "\\n").replace('\r', "\\r"));
    let mut patch = PatchWriter {
        capture: &mut capture,
        budget: &budget,
        counter: DiffCounter::default(),
    };
    diff.unified_diff()
        .context_radius(4)
        .header(&old_label, &new_label)
        .to_writer(&mut patch)?;
    // Counted over the whole patch, which a long one displays only in part.
    let stat = patch.counter.stat();
    budget.check()?;
    let first_changed_line = changes[0]["line"].clone();
    let facts = display(ToolDisplay {
        added: Some(stat.added),
        removed: Some(stat.removed),
        hunks: Some(stat.hunks),
        file_lines: Some(new_normalized.lines().count() as u64),
        final_newline: Some(new_normalized.ends_with('\n')),
        ..ToolDisplay::default()
    });
    let mut result = capture.finish(json!({"changes":changes,"bytes_written":revised.len(),"first_changed_line":first_changed_line,"display":facts}), false)?;
    let patch = match &result.content[0] {
        ContentBlock::Text { text, .. } => text.clone(),
        _ => unreachable!("capture always begins with text"),
    };
    result.structured_content["patch"] = patch.into();
    result.content[0] = ContentBlock::text(format!(
        "Replaced {} block(s) in {}.",
        args.edits.len(),
        args.path,
    ));
    atomic_replace(&path, revised.as_bytes(), Some((&raw, &metadata)), &budget)?;
    result.structured_content["artifact_version"] =
        artifact_version(&path, revised.as_bytes(), Some(true));
    Ok(result)
}

fn artifact_version(path: &Path, bytes: &[u8], changed: Option<bool>) -> serde_json::Value {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return serde_json::Value::Null;
    };
    if !metadata.is_file() || metadata.len() != bytes.len() as u64 {
        return serde_json::Value::Null;
    }
    let sha256: [u8; 32] = Sha256::digest(bytes).into();
    json!({
        "path": path,
        "sha256": sha256,
        "revision": [metadata.dev(), metadata.ino()],
        "changed_at": [metadata.ctime(), metadata.ctime_nsec()],
        "content_changed": changed,
    })
}

struct PatchWriter<'a, 'b> {
    capture: &'a mut OutputCapture,
    budget: &'a FileBudget<'b>,
    counter: DiffCounter,
}

impl Write for PatchWriter<'_, '_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.budget.check().map_err(std::io::Error::other)?;
        if !self.capture.push(bytes).map_err(std::io::Error::other)? {
            return Err(std::io::Error::other(
                "edit patch exceeds the output artifact limit",
            ));
        }
        self.counter.push(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn normalize_lines(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn original_offsets(original: &str, offsets: &[usize]) -> Vec<usize> {
    let mut result = Vec::with_capacity(offsets.len());
    let (mut raw, mut normalized) = (0, 0);
    for &target in offsets {
        while normalized < target {
            raw += if original.as_bytes()[raw] == b'\r'
                && original.as_bytes().get(raw + 1) == Some(&b'\n')
            {
                2
            } else {
                1
            };
            normalized += 1;
        }
        result.push(raw);
    }
    result
}

fn line_ending(original: &str, offset: usize) -> &'static str {
    let next = original[offset..]
        .find('\n')
        .map(|index| index + offset)
        .or_else(|| original[..offset].rfind('\n'));
    match next {
        Some(index) if index > 0 && original.as_bytes()[index - 1] == b'\r' => "\r\n",
        Some(_) => "\n",
        None if original.contains('\r') => "\r",
        None => "\n",
    }
}

fn append_preserving_breaks(output: &mut String, addition: &str) {
    if output.ends_with('\r') && addition.starts_with('\n') {
        output.push('\n');
    }
    output.push_str(addition);
}

/// The file a `write` or `edit` of `path` changes, with every symlink
/// followed (see [`real_path`]). An error is one the tool reports for the
/// same path.
pub fn write_target(context: &ToolContext, path: &str) -> Result<PathBuf, ToolError> {
    Ok(real_path(&resolve_path(context, path)?))
}

/// The absolute `path` with every symlink followed, whether or not it
/// exists: each leading part that exists is canonicalized, and a part that
/// does not is kept as a write creates it, with a `..` after it returning to
/// its parent. A part that does not resolve, such as a dangling symlink, is
/// one a write through it fails on too.
pub fn real_path(path: &Path) -> PathBuf {
    if let Ok(real) = fs::canonicalize(path) {
        return real;
    }
    let mut real = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                real.pop();
            }
            part => {
                real.push(part);
                if let Ok(resolved) = fs::canonicalize(&real) {
                    real = resolved;
                }
            }
        }
    }
    real
}

fn mutation_path(path: PathBuf) -> Result<PathBuf, ToolError> {
    match fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let target = fs::canonicalize(path)?;
            if !fs::symlink_metadata(&target)?.is_file() {
                return Err(ToolError::Invalid(
                    "file mutation requires a regular symlink target".into(),
                ));
            }
            Ok(target)
        }
        Ok(metadata) if !metadata.is_file() => Err(ToolError::Invalid(
            "file mutation requires a regular file".into(),
        )),
        Ok(_) => Ok(path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(path),
        Err(error) => Err(error.into()),
    }
}

fn read_bounded_file(
    path: &Path,
    limit: u64,
    budget: &FileBudget<'_>,
) -> Result<Vec<u8>, ToolError> {
    let mut file = open_regular(path)?;
    let mut bytes = Vec::new();
    let mut buffer = [0; 16 * 1024];
    loop {
        budget.check()?;
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        if (bytes.len() as u64).saturating_add(count as u64) > limit {
            return Err(ToolError::Invalid(
                "file grew beyond the configured size limit".into(),
            ));
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
    Ok(bytes)
}

fn open_regular(path: &Path) -> Result<File, ToolError> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(ToolError::Invalid(
            "operation requires a regular file".into(),
        ));
    }
    Ok(file)
}

fn same_revision(left: &Metadata, right: &Metadata) -> bool {
    left.dev() == right.dev()
        && left.ino() == right.ino()
        && left.len() == right.len()
        && left.mtime() == right.mtime()
        && left.mtime_nsec() == right.mtime_nsec()
        && left.ctime() == right.ctime()
        && left.ctime_nsec() == right.ctime_nsec()
}

fn atomic_replace(
    path: &Path,
    bytes: &[u8],
    expected: Option<(&[u8], &Metadata)>,
    budget: &FileBudget<'_>,
) -> Result<Option<Metadata>, ToolError> {
    let parent = path
        .parent()
        .ok_or_else(|| ToolError::Invalid("file has no parent directory".into()))?;
    create_directories_durable(parent, budget, &mut |directory| {
        File::open(directory)?.sync_all()
    })?;
    let prior = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && !metadata.file_type().is_symlink() => Some(metadata),
        Ok(_) => {
            return Err(ToolError::Invalid(
                "file target is no longer a regular file".into(),
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    let mut builder = tempfile::Builder::new();
    builder.prefix(".strapon-write-");
    if prior.is_none() {
        builder.permissions(fs::Permissions::from_mode(0o666));
    }
    let mut temporary = builder.tempfile_in(parent)?;
    for chunk in bytes.chunks(16 * 1024) {
        budget.check()?;
        temporary.write_all(chunk)?;
    }
    if let Some(prior) = &prior {
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(prior.mode() & 0o777))?;
    }
    temporary.as_file().sync_all()?;
    budget.check()?;
    if let Some((original, metadata)) = expected {
        let latest = fs::symlink_metadata(path)?;
        if !same_revision(metadata, &latest)
            || read_bounded_file(path, original.len() as u64, budget)? != original
        {
            return Err(edit_refusal("File changed while preparing the edit".into()));
        }
    }
    budget.check()?;
    let replaced = match fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.is_file() || metadata.file_type().is_symlink() => {
            return Err(ToolError::Invalid(
                "file target changed to a non-regular resource".into(),
            ));
        }
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    temporary
        .persist(path)
        .map_err(|error| ToolError::Io(error.error))?;
    File::open(parent)
        .and_then(|file| file.sync_all())
        .map_err(|error| {
            ToolError::Uncertain(format!(
                "replacement is visible but directory synchronization failed: {error}"
            ))
        })?;
    Ok(replaced)
}

fn create_directories_durable(
    directory: &Path,
    budget: &FileBudget<'_>,
    sync_directory: &mut impl FnMut(&Path) -> std::io::Result<()>,
) -> Result<(), ToolError> {
    let mut missing = Vec::new();
    let mut existing = directory;
    loop {
        budget.check()?;
        match fs::metadata(existing) {
            Ok(metadata) if metadata.is_dir() => break,
            Ok(_) => return Err(ToolError::Invalid("parent path is not a directory".into())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                missing.push(existing);
                existing = existing.parent().ok_or(error)?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    // Persist an existing ancestor too: it may be left from an interrupted mkdir.
    if let Some(parent) = existing.parent() {
        sync_directory(parent)?;
    }
    for directory in missing.into_iter().rev() {
        budget.check()?;
        match fs::create_dir(directory) {
            Ok(()) => {}
            Err(error)
                if error.kind() == std::io::ErrorKind::AlreadyExists
                    && fs::metadata(directory)?.is_dir() => {}
            Err(error) => return Err(error.into()),
        }
        if let Some(parent) = directory.parent() {
            sync_directory(parent)?;
        }
    }
    Ok(())
}

struct FileBudget<'a> {
    cancel: &'a Cancellation,
    started: Instant,
    maximum: Duration,
}

impl<'a> FileBudget<'a> {
    fn new(cancel: &'a Cancellation, maximum: Duration) -> Self {
        Self {
            cancel,
            started: Instant::now(),
            maximum,
        }
    }
    fn check(&self) -> Result<(), ToolError> {
        check_cancelled(self.cancel)?;
        if self.started.elapsed() >= self.maximum {
            return Err(ToolError::Invalid(
                "filesystem operation exceeded the configured execution time".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parent_entries_are_synced_before_descendants_are_created() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first");
        let second = first.join("second");
        let leaf = second.join("leaf");
        let mut synced = Vec::new();
        create_directories_durable(
            &leaf,
            &FileBudget::new(&Cancellation::new(), Duration::from_secs(120)),
            &mut |path| {
                if path == root.path() {
                    assert!(first.is_dir());
                    assert!(!second.exists());
                }
                if path == first {
                    assert!(second.is_dir());
                    assert!(!leaf.exists());
                }
                if path == second {
                    assert!(leaf.is_dir());
                }
                synced.push(path.to_owned());
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            synced,
            [
                root.path().parent().unwrap(),
                root.path(),
                first.as_path(),
                second.as_path()
            ]
        );
    }

    #[test]
    fn interrupted_directory_sync_is_retried_before_descendant_creation() {
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first");
        let leaf = first.join("leaf");
        let result = create_directories_durable(
            &leaf,
            &FileBudget::new(&Cancellation::new(), Duration::from_secs(120)),
            &mut |path| {
                if path == root.path() {
                    return Err(std::io::Error::other("injected sync failure"));
                }
                Ok(())
            },
        );
        assert!(result.is_err());
        assert!(first.is_dir());
        assert!(!leaf.exists());
        let mut retried_parent = false;
        create_directories_durable(
            &leaf,
            &FileBudget::new(&Cancellation::new(), Duration::from_secs(120)),
            &mut |path| {
                if path == root.path() {
                    assert!(!leaf.exists());
                    retried_parent = true;
                }
                if path == first {
                    assert!(retried_parent);
                }
                Ok(())
            },
        )
        .unwrap();
    }
}
