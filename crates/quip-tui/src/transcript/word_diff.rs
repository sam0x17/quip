//! A port of jsdiff 8.0.4's `diffWords`, which upstream 1.8 uses to highlight the
//! words a one-line edit changed. Tokens, their equality, Myers' search with
//! jsdiff's tie-breaks and the whitespace clean-up all follow jsdiff, so the
//! same words are highlighted. Whitespace is JavaScript's `\s`.

/// A side with more tokens than this is not diffed; the line is shown whole.
pub(super) const MAX_TOKENS: usize = 400;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Change {
    pub(super) value: String,
    pub(super) added: bool,
    pub(super) removed: bool,
}

/// jsdiff's `diffWords(old, new)`, or `None` when either side has more than
/// [`MAX_TOKENS`] tokens.
pub(super) fn diff_words(old: &str, new: &str) -> Option<Vec<Change>> {
    let old = tokenize(old);
    let new = tokenize(new);
    if old.len() > MAX_TOKENS || new.len() > MAX_TOKENS {
        return None;
    }
    let mut changes = myers(&old, &new);
    post_process(&mut changes);
    Some(changes)
}

/// JavaScript's `\s`: its white space and line terminators.
pub(super) fn is_space(character: char) -> bool {
    matches!(
        character,
        '\t' | '\n' | '\u{0b}' | '\u{0c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// jsdiff's `extendedWordChars`: ASCII letters, digits and `_`, and Latin
/// letters with diacritics.
fn is_word(character: char) -> bool {
    matches!(
        character,
        'a'..='z'
            | 'A'..='Z'
            | '0'..='9'
            | '_'
            | '\u{ad}'
            | '\u{c0}'..='\u{d6}'
            | '\u{d8}'..='\u{f6}'
            | '\u{f8}'..='\u{2c6}'
            | '\u{2c8}'..='\u{2d7}'
            | '\u{2de}'..='\u{2ff}'
            | '\u{1e00}'..='\u{1eff}'
    )
}

/// Runs of word characters, runs of whitespace and single other characters,
/// as jsdiff's `tokenizeIncludingWhitespace` matches them.
fn parts(text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut characters = text.char_indices().peekable();
    while let Some((start, character)) = characters.next() {
        let mut end = start + character.len_utf8();
        let run = if is_word(character) {
            Some(is_word as fn(char) -> bool)
        } else if is_space(character) {
            Some(is_space as fn(char) -> bool)
        } else {
            None
        };
        if let Some(run) = run {
            while let Some(&(index, next)) = characters.peek() {
                if !run(next) {
                    break;
                }
                end = index + next.len_utf8();
                characters.next();
            }
        }
        parts.push(&text[start..end]);
    }
    parts
}

/// Each word or punctuation token carries the whitespace on both sides, so a
/// run of whitespace between two tokens appears in both.
fn tokenize(text: &str) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    let mut previous: Option<&str> = None;
    for part in parts(text) {
        if part.chars().any(is_space) {
            match (previous, tokens.last_mut()) {
                (Some(_), Some(last)) => last.push_str(part),
                _ => tokens.push(part.to_owned()),
            }
        } else if let Some(space) = previous.filter(|previous| previous.chars().any(is_space)) {
            match tokens.last_mut() {
                Some(last) if last == space => last.push_str(part),
                _ => tokens.push(format!("{space}{part}")),
            }
        } else {
            tokens.push(part.to_owned());
        }
        previous = Some(part);
    }
    tokens.retain(|token| !token.is_empty());
    tokens
}

fn trim(text: &str) -> &str {
    text.trim_matches(is_space)
}

fn equals(left: &str, right: &str) -> bool {
    trim(left) == trim(right)
}

/// Tokens of one text, joined: each after the first loses the whitespace it
/// shares with the token before it.
fn join(tokens: &[String]) -> String {
    let mut joined = String::new();
    for (index, token) in tokens.iter().enumerate() {
        if index == 0 {
            joined.push_str(token);
        } else {
            joined.push_str(token.trim_start_matches(is_space));
        }
    }
    joined
}

#[derive(Clone, Copy)]
struct Component {
    count: usize,
    added: bool,
    removed: bool,
    previous: Option<usize>,
}

#[derive(Clone, Copy)]
struct Path {
    old_pos: isize,
    last: Option<usize>,
}

/// jsdiff's `Diff.diffWithOptionsObj` without a time or edit limit.
fn myers(old: &[String], new: &[String]) -> Vec<Change> {
    let (old_len, new_len) = (old.len() as isize, new.len() as isize);
    let max_edit_length = old_len + new_len;
    let offset = max_edit_length + 1;
    let mut best: Vec<Option<Path>> = vec![None; (2 * offset + 1) as usize];
    let slot = |diagonal: isize| (diagonal + offset) as usize;
    let mut arena: Vec<Component> = Vec::new();
    let mut seed = Path {
        old_pos: -1,
        last: None,
    };
    let new_pos = extract_common(&mut seed, &mut arena, old, new, 0);
    if seed.old_pos + 1 >= old_len && new_pos + 1 >= new_len {
        return build_values(&arena, seed.last, old, new);
    }
    best[slot(0)] = Some(seed);
    let (mut min_diagonal, mut max_diagonal) = (isize::MIN, isize::MAX);
    let mut edit_length = 1;
    while edit_length <= max_edit_length {
        let mut diagonal = min_diagonal.max(-edit_length);
        while diagonal <= max_diagonal.min(edit_length) {
            let remove_path = best[slot(diagonal - 1)];
            let add_path = best[slot(diagonal + 1)];
            if remove_path.is_some() {
                best[slot(diagonal - 1)] = None;
            }
            let can_add = add_path.is_some_and(|path| {
                let new_pos = path.old_pos - diagonal;
                0 <= new_pos && new_pos < new_len
            });
            let can_remove = remove_path.is_some_and(|path| path.old_pos + 1 < old_len);
            if !can_add && !can_remove {
                best[slot(diagonal)] = None;
                diagonal += 2;
                continue;
            }
            let mut base = match (remove_path, add_path) {
                (Some(remove), Some(add))
                    if can_remove && !(can_add && remove.old_pos < add.old_pos) =>
                {
                    add_to_path(&mut arena, remove, false, true, 1)
                }
                (Some(remove), None) if can_remove => {
                    add_to_path(&mut arena, remove, false, true, 1)
                }
                (_, Some(add)) => add_to_path(&mut arena, add, true, false, 0),
                (_, None) => unreachable!("an insertion needs a path to extend"),
            };
            let new_pos = extract_common(&mut base, &mut arena, old, new, diagonal);
            if base.old_pos + 1 >= old_len && new_pos + 1 >= new_len {
                return build_values(&arena, base.last, old, new);
            }
            best[slot(diagonal)] = Some(base);
            if base.old_pos + 1 >= old_len {
                max_diagonal = max_diagonal.min(diagonal - 1);
            }
            if new_pos + 1 >= new_len {
                min_diagonal = min_diagonal.max(diagonal + 1);
            }
            diagonal += 2;
        }
        edit_length += 1;
    }
    unreachable!("an edit script never needs more edits than tokens")
}

fn add_to_path(
    arena: &mut Vec<Component>,
    path: Path,
    added: bool,
    removed: bool,
    old_pos_increment: isize,
) -> Path {
    let component = match path.last.map(|index| arena[index]) {
        Some(last) if last.added == added && last.removed == removed => Component {
            count: last.count + 1,
            previous: last.previous,
            ..last
        },
        _ => Component {
            count: 1,
            added,
            removed,
            previous: path.last,
        },
    };
    arena.push(component);
    Path {
        old_pos: path.old_pos + old_pos_increment,
        last: Some(arena.len() - 1),
    }
}

fn extract_common(
    path: &mut Path,
    arena: &mut Vec<Component>,
    old: &[String],
    new: &[String],
    diagonal: isize,
) -> isize {
    let (old_len, new_len) = (old.len() as isize, new.len() as isize);
    let mut old_pos = path.old_pos;
    let mut new_pos = old_pos - diagonal;
    let mut common = 0;
    while new_pos + 1 < new_len
        && old_pos + 1 < old_len
        && equals(&old[(old_pos + 1) as usize], &new[(new_pos + 1) as usize])
    {
        new_pos += 1;
        old_pos += 1;
        common += 1;
    }
    if common > 0 {
        arena.push(Component {
            count: common,
            added: false,
            removed: false,
            previous: path.last,
        });
        path.last = Some(arena.len() - 1);
    }
    path.old_pos = old_pos;
    new_pos
}

fn build_values(
    arena: &[Component],
    last: Option<usize>,
    old: &[String],
    new: &[String],
) -> Vec<Change> {
    let mut components = Vec::new();
    let mut next = last;
    while let Some(index) = next {
        components.push(arena[index]);
        next = arena[index].previous;
    }
    components.reverse();
    let (mut old_pos, mut new_pos) = (0, 0);
    components
        .into_iter()
        .map(|component| {
            let value = if component.removed {
                old_pos += component.count;
                join(&old[old_pos - component.count..old_pos])
            } else {
                new_pos += component.count;
                if !component.added {
                    old_pos += component.count;
                }
                join(&new[new_pos - component.count..new_pos])
            };
            Change {
                value,
                added: component.added,
                removed: component.removed,
            }
        })
        .collect()
}

/// jsdiff's `WordDiff.postProcess`: between two kept runs there is at most
/// one deletion and one insertion, whose shared whitespace is deduplicated.
fn post_process(changes: &mut [Change]) {
    let (mut last_keep, mut insertion, mut deletion) = (None, None, None);
    for index in 0..changes.len() {
        if changes[index].added {
            insertion = Some(index);
        } else if changes[index].removed {
            deletion = Some(index);
        } else {
            if insertion.is_some() || deletion.is_some() {
                dedupe(changes, last_keep, deletion, insertion, Some(index));
            }
            last_keep = Some(index);
            insertion = None;
            deletion = None;
        }
    }
    if insertion.is_some() || deletion.is_some() {
        dedupe(changes, last_keep, deletion, insertion, None);
    }
}

fn leading_ws(text: &str) -> &str {
    &text[..text.len() - text.trim_start_matches(is_space).len()]
}

fn trailing_ws(text: &str) -> &str {
    &text[text.trim_end_matches(is_space).len()..]
}

fn common_prefix<'a>(first: &'a str, second: &str) -> &'a str {
    let length = first
        .char_indices()
        .zip(second.chars())
        .find(|((_, left), right)| left != right)
        .map_or_else(
            || first.len().min(prefix_bytes(first, second.chars().count())),
            |((index, _), _)| index,
        );
    &first[..length]
}

/// The byte length of the first `count` characters of `text`, or all of it.
fn prefix_bytes(text: &str, count: usize) -> usize {
    text.char_indices()
        .nth(count)
        .map_or(text.len(), |(index, _)| index)
}

fn common_suffix<'a>(first: &'a str, second: &str) -> &'a str {
    let common = first
        .chars()
        .rev()
        .zip(second.chars().rev())
        .take_while(|(left, right)| left == right)
        .map(|(left, _)| left.len_utf8())
        .sum::<usize>();
    &first[first.len() - common..]
}

fn replace_prefix(text: &str, old: &str, new: &str) -> String {
    debug_assert!(text.starts_with(old), "{text:?} lacks prefix {old:?}");
    format!("{new}{}", text.strip_prefix(old).unwrap_or(text))
}

fn replace_suffix(text: &str, old: &str, new: &str) -> String {
    debug_assert!(text.ends_with(old), "{text:?} lacks suffix {old:?}");
    format!("{}{new}", text.strip_suffix(old).unwrap_or(text))
}

/// The longest end of `first` that starts `second`, as `second`'s prefix.
fn maximum_overlap<'a>(first: &str, second: &'a str) -> &'a str {
    let a: Vec<char> = first.chars().collect();
    let b: Vec<char> = second.chars().collect();
    let start_a = a.len().saturating_sub(b.len());
    let end_b = a.len().min(b.len());
    // jsdiff's KMP back-references, over `b`.
    let mut map = vec![0; end_b.max(1)];
    let mut k = 0;
    for j in 1..end_b {
        map[j] = if b[j] == b[k] { map[k] } else { k };
        while k > 0 && b[j] != b[k] {
            k = map[k];
        }
        if b[j] == b[k] {
            k += 1;
        }
    }
    k = 0;
    for &character in &a[start_a..] {
        while k > 0 && character != b[k] {
            k = map[k];
        }
        if k < b.len() && character == b[k] {
            k += 1;
        }
    }
    &second[..prefix_bytes(second, k)]
}

fn dedupe(
    changes: &mut [Change],
    start_keep: Option<usize>,
    deletion: Option<usize>,
    insertion: Option<usize>,
    end_keep: Option<usize>,
) {
    match (deletion, insertion) {
        (Some(deletion), Some(insertion)) => {
            let old_prefix = leading_ws(&changes[deletion].value).to_owned();
            let old_suffix = trailing_ws(&changes[deletion].value).to_owned();
            let new_prefix = leading_ws(&changes[insertion].value).to_owned();
            let new_suffix = trailing_ws(&changes[insertion].value).to_owned();
            if let Some(start) = start_keep {
                let common = common_prefix(&old_prefix, &new_prefix);
                changes[start].value = replace_suffix(&changes[start].value, &new_prefix, common);
                changes[deletion].value = replace_prefix(&changes[deletion].value, common, "");
                changes[insertion].value = replace_prefix(&changes[insertion].value, common, "");
            }
            if let Some(end) = end_keep {
                let common = common_suffix(&old_suffix, &new_suffix);
                changes[end].value = replace_prefix(&changes[end].value, &new_suffix, common);
                changes[deletion].value = replace_suffix(&changes[deletion].value, common, "");
                changes[insertion].value = replace_suffix(&changes[insertion].value, common, "");
            }
        }
        (None, Some(insertion)) => {
            if start_keep.is_some() {
                let space = leading_ws(&changes[insertion].value).len();
                changes[insertion].value.drain(..space);
            }
            if let Some(end) = end_keep {
                let space = leading_ws(&changes[end].value).len();
                changes[end].value.drain(..space);
            }
        }
        (Some(deletion), None) => match (start_keep, end_keep) {
            (Some(start), Some(end)) => {
                let new_full = leading_ws(&changes[end].value).to_owned();
                let deleted_start = leading_ws(&changes[deletion].value).to_owned();
                let deleted_end = trailing_ws(&changes[deletion].value).to_owned();
                let new_start = common_prefix(&new_full, &deleted_start);
                changes[deletion].value = replace_prefix(&changes[deletion].value, new_start, "");
                let rest = replace_prefix(&new_full, new_start, "");
                let new_end = common_suffix(&rest, &deleted_end).to_owned();
                changes[deletion].value = replace_suffix(&changes[deletion].value, &new_end, "");
                changes[end].value = replace_prefix(&changes[end].value, &new_full, &new_end);
                changes[start].value = replace_suffix(
                    &changes[start].value,
                    &new_full,
                    &new_full[..new_full.len() - new_end.len()],
                );
            }
            (None, Some(end)) => {
                let overlap = maximum_overlap(
                    trailing_ws(&changes[deletion].value),
                    leading_ws(&changes[end].value),
                )
                .to_owned();
                changes[deletion].value = replace_suffix(&changes[deletion].value, &overlap, "");
            }
            (Some(start), None) => {
                let overlap = maximum_overlap(
                    trailing_ws(&changes[start].value),
                    leading_ws(&changes[deletion].value),
                )
                .to_owned();
                changes[deletion].value = replace_prefix(&changes[deletion].value, &overlap, "");
            }
            (None, None) => {}
        },
        (None, None) => {}
    }
}
