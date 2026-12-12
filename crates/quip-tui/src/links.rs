//! OSC 8 hyperlinks: the targets a link may carry, the escapes around its text, the bare links
//! GFM finds in Markdown text, and drawing links.
//!
//! A link is drawn as `ESC ] 8 ; ; target ESC \`, its text, then `ESC ] 8 ; ; ESC \`. Fullscreen
//! frames draw each run of a link's cells on a row as one cell wrapped that way, with the cell's
//! width forced so ratatui's diff and cursor stay where the text is. Regular mode wraps the text
//! of each row as it writes it. Nothing is wrapped while the terminal does not show links.

use ratatui::{
    buffer::{Buffer, Cell, CellDiffOption},
    layout::{Position, Rect},
    style::Style,
};
use std::{num::NonZeroU16, ops::Range, sync::Arc};
use unicode_width::UnicodeWidthStr;

/// The longest target a link carries, the reference agent's `MAX_HYPERLINK_URL_LENGTH`. A longer
/// one would be repeated on every row the link's text wraps to.
pub(crate) const MAX_TARGET: usize = 8192;

/// The program that opens a link a click chose, as the reference agent's `openBrowser` picks it.
pub(crate) const OPENER: &str = if cfg!(target_os = "macos") {
    "open"
} else {
    "xdg-open"
};

/// What starts a link's escape, before its target.
const OPEN: &str = "\x1b]8;;";

/// The escape that ends a link.
pub(crate) const OSC8_CLOSE: &str = "\x1b]8;;\x1b\\";

/// A link drawn on a row: the display columns of its text and its target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LinkSpan {
    pub(crate) start: u16,
    pub(crate) end: u16,
    pub(crate) target: Arc<str>,
}

impl LinkSpan {
    /// The same link drawn `by` columns further right.
    pub(crate) fn shifted(&self, by: u16) -> Self {
        Self {
            start: self.start.saturating_add(by),
            end: self.end.saturating_add(by),
            target: self.target.clone(),
        }
    }
}

/// The links drawn on one row, in column order, or `None` for a row without any.
pub(crate) type RowLinks = Option<Arc<[LinkSpan]>>;

/// The link whose text takes display `column` of a row with `links`.
pub(crate) fn at(links: &[LinkSpan], column: usize) -> Option<&LinkSpan> {
    links
        .iter()
        .find(|link| (usize::from(link.start)..usize::from(link.end)).contains(&column))
}

/// Open `target` with `program`, which takes it as its only argument, as the reference agent's
/// `openBrowser` runs its opener: without a shell, with no standard streams, from `/`, and in a
/// process group of its own, so a signal to the terminal's job leaves it alone. Waits for the
/// program, and says why when it could not start or did not succeed.
pub(crate) async fn open_target(program: &str, target: &str) -> Result<(), String> {
    use std::process::Stdio;
    let status = tokio::process::Command::new(program)
        .arg(target)
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .status()
        .await
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => format!("{program} was not found"),
            _ => format!("{program} could not start: {error}"),
        })?;
    if status.success() {
        Ok(())
    } else {
        Err(match status.code() {
            Some(code) => format!("{program} exited with status {code}"),
            None => format!("{program} was stopped by a signal"),
        })
    }
}

/// The links on a row whose text is laid out as `pieces`: each piece's display width and the
/// target its text links to. Adjacent pieces with the same target make one link.
pub(crate) fn row_links<'a>(
    pieces: impl IntoIterator<Item = (usize, Option<&'a Arc<str>>)>,
) -> RowLinks {
    let mut links: Vec<LinkSpan> = Vec::new();
    let mut column = 0usize;
    for (width, target) in pieces {
        let start = column;
        column += width;
        let Some(target) = target else {
            continue;
        };
        if width == 0 {
            continue;
        }
        let (start, end) = (clamp(start), clamp(column));
        match links.last_mut() {
            Some(last) if last.end == start && last.target == *target => last.end = end,
            _ => links.push(LinkSpan {
                start,
                end,
                target: target.clone(),
            }),
        }
    }
    (!links.is_empty()).then(|| links.into())
}

fn clamp(column: usize) -> u16 {
    u16::try_from(column).unwrap_or(u16::MAX)
}

/// Whether `url` may be a link's target: a scheme of an ASCII letter then letters, digits,
/// `+`, `.` or `-`, then `:`, at most [`MAX_TARGET`] bytes, and no control character or
/// whitespace, which could end the escape early or hide what the link opens. A target
/// therefore never starts with `-`, so a program that opens it never reads it as an option.
pub(crate) fn valid_target(url: &str) -> bool {
    if url.len() > MAX_TARGET {
        return false;
    }
    let Some((scheme, _)) = url.split_once(':') else {
        return false;
    };
    let mut letters = scheme.chars();
    let starts = letters
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic());
    starts
        && letters.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '+' | '.' | '-'))
        && !url
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '\u{feff}')
}

/// The escape that starts a link to `url`, which must be a [`valid_target`].
pub(crate) fn osc8_open(url: &str) -> String {
    format!("{OPEN}{url}\x1b\\")
}

/// A bare link GFM finds in text: the bytes it covers and its target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Autolink {
    pub(crate) range: Range<usize>,
    pub(crate) target: String,
}

/// The bare links in `text`, as the reference agent's Markdown parser finds them with GFM on:
/// `http://`, `https://` and `ftp://` URLs, in any case, and `www.` addresses, which link to
/// `http://` and the address, up to whitespace or `<`, less trailing punctuation that is not part
/// of a balanced parenthesis or of an entity and less anything from the first CJK punctuation;
/// and e-mail addresses, which link to `mailto:` and the address.
///
/// The parser looks for a link only where one of its text tokens ends, so the text is split as
/// it splits it: a token takes its first character, then runs to the next `\`, `<`, `!`, `[`,
/// `` ` ``, `*`, `~`, `_`, `http`, `ftp://` or `www.`, or past the next character that cannot
/// start an address when one follows it, or stops at once when an address follows its first
/// character.
pub(crate) fn autolinks(text: &str) -> Vec<Autolink> {
    let mut found = Vec::new();
    let mut scan = Scan::new(text);
    let mut start = 0;
    while start < text.len() {
        if let Some(link) = url_at(text, start).or_else(|| scan.email_at(start)) {
            start = link.range.end;
            found.push(link);
        } else {
            start = scan.text_end(start);
        }
    }
    found
}

/// The URL that starts at byte `start` of `text`, if one does.
pub(crate) fn url_at(text: &str, start: usize) -> Option<Autolink> {
    let rest = url_shape(&text[start..])?;
    let end = rest.find(ends_url).unwrap_or(rest.len());
    let mut url = backpedal(url_shape(&rest[..end])?);
    if let Some(cut) = url.find(cjk_punctuation) {
        url = backpedal(url_shape(&url[..cut])?);
    }
    let target = if url.starts_with("www.") {
        format!("http://{url}")
    } else {
        url.to_owned()
    };
    Some(Autolink {
        range: start..start + url.len(),
        target,
    })
}

/// Whether `ch` ends a bare URL: whitespace, a byte order mark or `<`.
pub(crate) fn ends_url(ch: char) -> bool {
    ch.is_whitespace() || ch == '\u{feff}' || ch == '<'
}

/// `candidate` when it has a URL's shape: `http://`, `https://` or `ftp://` in any case, or
/// `www.`, then a letter, digit or `-`.
fn url_shape(candidate: &str) -> Option<&str> {
    let prefix = ["https://", "http://", "ftp://"]
        .into_iter()
        .find(|scheme| starts_with_ignore_case(candidate, scheme))
        .map(str::len)
        .or_else(|| candidate.starts_with("www.").then_some(4))?;
    let first = candidate[prefix..].chars().next()?;
    (first.is_ascii_alphanumeric() || first == '-').then_some(candidate)
}

fn starts_with_ignore_case(text: &str, prefix: &str) -> bool {
    text.get(..prefix.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
}

/// marked's `_backpedal`, applied until it changes nothing: the longest start of `url` made of
/// runs without `?!.,:;*_'"~()&`, balanced parentheses, an `&` that does not start an entity
/// ending the URL, and runs of `?!.,:;*_'"~)` that do not end it.
fn backpedal(url: &str) -> &str {
    let mut current = url;
    loop {
        let next = backpedal_once(current);
        if next.len() == current.len() {
            return current;
        }
        current = next;
    }
}

fn backpedal_once(url: &str) -> &str {
    const TRAILING: &[char] = &['?', '!', '.', ',', ':', ';', '*', '_', '\'', '"', '~', ')'];
    let special = |ch: char| TRAILING.contains(&ch) || matches!(ch, '(' | '&');
    let mut position = 0;
    while let Some(ch) = url[position..].chars().next() {
        let rest = &url[position..];
        if !special(ch) {
            position += rest.find(special).unwrap_or(rest.len());
        } else if ch == '(' {
            match rest[1..].find(')') {
                Some(close) => position += close + 2,
                None => break,
            }
        } else if ch == '&' {
            let after = &rest[1..];
            let entity = after.strip_suffix(';').is_some_and(|name| {
                !name.is_empty() && name.chars().all(|ch| ch.is_ascii_alphanumeric())
            });
            if entity {
                break;
            }
            position += 1;
        } else {
            let run = rest
                .find(|ch: char| !TRAILING.contains(&ch))
                .unwrap_or(rest.len());
            if run < rest.len() {
                position += run;
            } else {
                // A run that ends the URL is dropped, but for its first character when there are
                // more: the reference agent's lookahead takes all of it but the last.
                position += run - 1;
                break;
            }
        }
    }
    &url[..position]
}

/// Punctuation of the CJK scripts, where a bare URL stops: the reference agent's
/// `cjkPunctuationRegex`, punctuation whose scripts include Han, Hiragana, Katakana, Hangul or
/// Bopomofo, and the fullwidth and typographic marks it lists.
fn cjk_punctuation(ch: char) -> bool {
    matches!(ch,
        '，' | '．' | '：' | '；' | '！' | '？' | '（' | '）' | '［' | '］' | '｛' | '｝'
        | '“' | '”' | '‘' | '’' | '…' | '—'
        | '\u{3001}'..='\u{3003}' | '\u{3008}'..='\u{3011}' | '\u{3014}'..='\u{301f}'
        | '\u{00b7}' | '\u{3030}' | '\u{303d}' | '\u{30a0}' | '\u{30fb}' | '\u{fe45}'
        | '\u{fe46}' | '\u{ff61}'..='\u{ff65}' | '\u{16fe2}')
}

/// A character of the run before an `@` that marked takes for the start of an e-mail address.
fn email_run(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b".!#$%&'*+/=?_`{|}~-".contains(&byte)
}

/// A character of an e-mail address before its `@`.
fn local_part(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'+' | b'-')
}

/// A character of a label of an e-mail address's domain.
fn label(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')
}

/// Text being split as the reference agent's parser splits it, with the runs it has measured,
/// which every later start inside a run shares, so a long run is measured once.
struct Scan<'a> {
    text: &'a str,
    /// The last run of [`email_run`] characters measured.
    wide: Range<usize>,
    /// The last run of [`local_part`] characters measured.
    local: Range<usize>,
    /// The `@` after `local`, when no domain follows it.
    no_domain: Option<usize>,
}

impl<'a> Scan<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            wide: 0..0,
            local: 0..0,
            no_domain: None,
        }
    }

    /// The end of the run of `accept` characters from `from`, which `cache` holds when `from`
    /// is inside the last run measured.
    fn run(&self, cache: &mut Range<usize>, from: usize, accept: fn(u8) -> bool) -> usize {
        if !cache.contains(&from) {
            let bytes = &self.text.as_bytes()[from..];
            let length = bytes.iter().position(|&byte| !accept(byte));
            *cache = from..from + length.unwrap_or(bytes.len());
        }
        cache.end
    }

    /// Whether an e-mail address's start, a run then `@`, begins at byte `from`.
    fn address_ahead(&mut self, from: usize) -> bool {
        let mut wide = self.wide.clone();
        let end = self.run(&mut wide, from, email_run);
        self.wide = wide;
        end > from && self.text.as_bytes().get(end) == Some(&b'@')
    }

    /// Where the text token that starts at byte `start` ends.
    fn text_end(&mut self, start: usize) -> usize {
        let text = self.text;
        let rest = &text[start..];
        let Some(first) = rest.chars().next() else {
            return start;
        };
        let mut end = start
            + if matches!(first, '`' | '~') {
                rest.find(|ch| ch != first).unwrap_or(rest.len())
            } else {
                first.len_utf8()
            };
        if text[end..].starts_with(['`', '~']) || self.address_ahead(end) {
            return end;
        }
        while let Some(ch) = text[end..].chars().next() {
            let rest = &text[end..];
            if rest.starts_with(['\\', '<', '!', '[', '`', '*', '~', '_'])
                || starts_with_ignore_case(rest, "http")
                || starts_with_ignore_case(rest, "ftp://")
                || rest.starts_with("www.")
            {
                return end;
            }
            end += ch.len_utf8();
            if !(ch.is_ascii() && email_run(ch as u8)) && self.address_ahead(end) {
                return end;
            }
        }
        end
    }

    /// The e-mail address that starts at byte `start`, as marked's GFM rule
    /// `[A-Za-z0-9._+-]+@[a-zA-Z0-9-_]+(\.[a-zA-Z0-9-_]*[a-zA-Z0-9])+` not followed by `-` or `_`
    /// finds it.
    fn email_at(&mut self, start: usize) -> Option<Autolink> {
        let mut local = self.local.clone();
        let at = self.run(&mut local, start, local_part);
        if local != self.local {
            self.local = local;
            self.no_domain = None;
        }
        let bytes = self.text.as_bytes();
        if at == start || bytes.get(at) != Some(&b'@') || self.no_domain == Some(at) {
            return None;
        }
        let found = domain_end(bytes, at + 1);
        if found.is_none() {
            // Every later start in this run reaches the same `@`.
            self.no_domain = Some(at);
        }
        let end = found?;
        let address = &self.text[start..end];
        Some(Autolink {
            range: start..end,
            target: format!("mailto:{address}"),
        })
    }
}

/// The end of the domain of an e-mail address that starts at byte `from`, after its `@`.
fn domain_end(bytes: &[u8], from: usize) -> Option<usize> {
    let run = |from: usize| {
        bytes[from..]
            .iter()
            .position(|&byte| !label(byte))
            .map_or(bytes.len(), |offset| from + offset)
    };
    let host = run(from);
    if host == from {
        return None;
    }
    // Each further label after a dot. All but the last must end in a letter or digit; the last
    // may end early at one, which the regex's backtracking does when `-` or `_` follows it.
    let mut labels = Vec::new();
    let mut end = host;
    while bytes.get(end) == Some(&b'.') {
        let next = run(end + 1);
        labels.push(end + 1..next);
        end = next;
    }
    let ends_well = |position: usize| !matches!(bytes.get(position), Some(b'-' | b'_'));
    // The labels before the first that is empty or ends otherwise are the only ones that can
    // come before the last, so each label is looked at once or twice.
    let first_bad = labels
        .iter()
        .position(|label| label.end == label.start || !bytes[label.end - 1].is_ascii_alphanumeric())
        .unwrap_or(labels.len());
    for count in (1..=labels.len().min(first_bad + 1)).rev() {
        let last = &labels[count - 1];
        let found = (last.start + 1..=last.end)
            .rev()
            .find(|&end| bytes[end - 1].is_ascii_alphanumeric() && ends_well(end));
        if found.is_some() {
            return found;
        }
    }
    None
}

/// The `file:` URL a tool's `path` links to, as the reference agent's
/// `pathToFileURL(resolvePath(path, cwd))` makes it: `~` and a leading `~/` name `home`, a
/// `file://` URL names its decoded path, a relative path is taken from `cwd`, and `.`, `..`,
/// repeated `/` and a trailing `/` are resolved away. Bytes other than ASCII letters, digits and
/// `!$&'()*+,-.:;=@_` are percent-encoded in each part. `None` when the path cannot be made
/// absolute, a `file://` URL names another host or does not decode, or the URL is not a
/// [`valid_target`].
pub(crate) fn file_target(path: &str, cwd: Option<&str>, home: Option<&str>) -> Option<String> {
    let decoded;
    let joined;
    let path = if path == "~" {
        home?
    } else if let Some(rest) = path.strip_prefix("~/") {
        joined = format!("{}/{rest}", home?);
        &joined
    } else if let Some(url) = path.strip_prefix("file://") {
        decoded = file_url_path(url)?;
        &decoded
    } else if path.starts_with('/') {
        path
    } else {
        joined = format!("{}/{path}", cwd.filter(|cwd| cwd.starts_with('/'))?);
        &joined
    };
    if !path.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    let mut url = String::from("file://");
    for part in &parts {
        url.push('/');
        for &byte in part.as_bytes() {
            if byte.is_ascii_alphanumeric() || b"!$&'()*+,-.:;=@_".contains(&byte) {
                url.push(char::from(byte));
            } else {
                url.push_str(&format!("%{byte:02X}"));
            }
        }
    }
    if parts.is_empty() {
        url.push('/');
    }
    valid_target(&url).then_some(url)
}

/// The path a `file://` URL names, given what follows `file://`: its host must be empty or
/// `localhost`, its query and fragment are dropped, and its percent-encoding must decode to
/// UTF-8 without an encoded `/`.
fn file_url_path(url: &str) -> Option<String> {
    let slash = url.find('/')?;
    if !matches!(&url[..slash], "" | "localhost") {
        return None;
    }
    let path = &url[slash..];
    let path = &path[..path.find(['?', '#']).unwrap_or(path.len())];
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = std::str::from_utf8(bytes.get(index + 1..index + 3)?).ok()?;
            let byte = u8::from_str_radix(hex, 16).ok()?;
            if byte == b'/' {
                return None;
            }
            decoded.push(byte);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

/// A cell of a link's text as the transcript drew it, before overlays draw over some.
pub(crate) struct LinkCell {
    position: Position,
    width: u16,
    /// The cell as the transcript drew it: an overlay may replace its text.
    drawn: Cell,
    target: Arc<str>,
}

/// What [`link_cells`] marks the cells of links with until [`wrap_runs`] draws them. An overlay
/// resets the cells it draws on, which clears the mark, while one that only restyles cells, as
/// a selection or a search highlight does, keeps it. Were it ever left, the cell would only be
/// written on every frame.
const MARK: CellDiffOption = CellDiffOption::AlwaysUpdate;

impl LinkCell {
    /// Whether the cell still shows the text the transcript drew in it: no overlay reset it or
    /// replaced its text.
    fn shown(&self, buffer: &Buffer) -> bool {
        buffer
            .cell(self.position)
            .is_some_and(|cell| cell.diff_option == MARK && cell.symbol() == self.drawn.symbol())
    }
}

/// The cells of the links on the rows of `area`, `rows` giving each screen row's links from the
/// top, cut at the area's right edge, in reading order, which are marked until [`wrap_runs`]
/// draws them once overlays have drawn. A wide character's cell is one cell of its link; the
/// cell it covers, and cells without text, are none.
pub(crate) fn link_cells<'a>(
    buffer: &mut Buffer,
    area: Rect,
    rows: impl IntoIterator<Item = Option<&'a [LinkSpan]>>,
) -> Vec<LinkCell> {
    let mut cells = Vec::new();
    for (y, links) in (area.y..area.bottom()).zip(rows) {
        let Some(last) = links.and_then(|links| links.iter().map(|link| link.end).max()) else {
            continue;
        };
        let links = links.unwrap_or_default();
        let end = area.right().min(area.x.saturating_add(last));
        let mut x = area.x;
        while x < end {
            let Some(cell) = buffer.cell_mut((x, y)) else {
                break;
            };
            let column = x - area.x;
            let width = u16::try_from(cell.symbol().width()).unwrap_or(u16::MAX);
            if width > 0
                && let Some(link) = links
                    .iter()
                    .find(|link| (link.start..link.end).contains(&column))
            {
                cell.set_diff_option(MARK);
                cells.push(LinkCell {
                    position: Position::new(x, y),
                    width,
                    drawn: cell.clone(),
                    target: link.target.clone(),
                });
            }
            x = x.saturating_add(width.max(1));
        }
    }
    cells
}

/// Draw each run of adjacent `cells` of one link on a row as one cell: the run's text inside
/// OSC 8, with the style of each cell whose style differs from the one before it, and the first
/// cell's style again at the end, so the terminal is left as ratatui expects. The run's width
/// is forced, so ratatui's diff writes the whole run whenever any of it changed and moves the
/// cursor past it. The cells it covers are marked skipped, so a later frame writes each of them
/// again unless a run covers it there too. A cell whose text an overlay replaced is no longer
/// part of its link.
///
/// Each run carries its target once, as the reference agent writes one link per line, so a
/// frame writes a link's target once per row it shows on, however long the link's text is.
pub(crate) fn wrap_runs(buffer: &mut Buffer, cells: &[LinkCell]) {
    let mut start = 0;
    while start < cells.len() {
        let first = &cells[start];
        let mut end = start + 1;
        if !first.shown(buffer) {
            // An overlay replaced the cell's text but kept the mark.
            if let Some(cell) = buffer.cell_mut(first.position)
                && cell.diff_option == MARK
            {
                cell.set_diff_option(CellDiffOption::None);
            }
            start = end;
            continue;
        }
        let mut right = first.position.x.saturating_add(first.width);
        while let Some(next) = cells.get(end)
            && next.position.y == first.position.y
            && next.position.x == right
            && next.target == first.target
            && next.shown(buffer)
        {
            right = right.saturating_add(next.width);
            end += 1;
        }
        wrap_run(buffer, &cells[start..end], right);
        start = end;
    }
}

/// Draw `run`, whose cells end before column `right`, as one cell.
fn wrap_run(buffer: &mut Buffer, run: &[LinkCell], right: u16) {
    let Position { x, y } = run[0].position;
    let Some(width) = NonZeroU16::new(right - x) else {
        return;
    };
    let first = buffer[(x, y)].style();
    let mut symbol = osc8_open(&run[0].target);
    let mut style = first;
    for cell in run {
        let drawn = &buffer[cell.position];
        if drawn.style() != style {
            style = drawn.style();
            push_style(&mut symbol, style);
        }
        symbol.push_str(drawn.symbol());
    }
    symbol.push_str(OSC8_CLOSE);
    if style != first {
        push_style(&mut symbol, first);
    }
    for covered in x + 1..right {
        buffer[(covered, y)].set_diff_option(CellDiffOption::Skip);
    }
    buffer[(x, y)]
        .set_symbol(&symbol)
        .set_diff_option(CellDiffOption::ForcedWidth(width));
}

/// The SGR escapes that set exactly `style`, after a reset.
fn push_style(symbol: &mut String, style: Style) {
    use crossterm::{
        Command,
        style::{Attribute, SetAttribute, SetStyle},
    };
    use ratatui::prelude::IntoCrossterm;
    // Writing to a string cannot fail.
    let _ = SetAttribute(Attribute::Reset).write_ansi(symbol);
    let _ = SetStyle(style.into_crossterm()).write_ansi(symbol);
}

#[cfg(test)]
mod tests;
