//! A bounded bencode reader that allocates nothing.
//!
//! [`parse`] validates a whole document first: its size, nesting depth,
//! canonical integers, byte-string lengths, strictly increasing dictionary
//! keys and the absence of trailing bytes. [`Value`] then reads the validated
//! bytes in place. Because every dictionary key must sort after the previous
//! one, a repeated key or a different key order cannot make two readers see
//! different values in the same bytes.

use std::ops::Range;

/// Largest document read, the same cap the `.torrent` fetch applies.
pub const MAX_INPUT_BYTES: usize = 4_000_000;
/// Deepest nesting accepted. The top-level value is at depth 1.
pub const MAX_DEPTH: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid bencode at byte {offset}: {reason}")]
pub struct BencodeError {
    pub offset: usize,
    pub reason: &'static str,
}

fn fail<T>(offset: usize, reason: &'static str) -> Result<T, BencodeError> {
    Err(BencodeError { offset, reason })
}

/// One validated value, read in place.
#[derive(Clone, Copy, Debug)]
pub struct Value<'a> {
    input: &'a [u8],
    start: usize,
    end: usize,
}

/// Validate `input` as exactly one bencoded value and return it.
pub fn parse(input: &[u8]) -> Result<Value<'_>, BencodeError> {
    if input.len() > MAX_INPUT_BYTES {
        return fail(MAX_INPUT_BYTES, "document exceeds 4,000,000 bytes");
    }
    let end = validate(input, 0, 1)?;
    if end != input.len() {
        return fail(end, "trailing bytes after the value");
    }
    Ok(Value {
        input,
        start: 0,
        end,
    })
}

/// Validate the value at `position` and return where it ends.
fn validate(input: &[u8], position: usize, depth: usize) -> Result<usize, BencodeError> {
    match input.get(position) {
        None => fail(position, "input ends inside a value"),
        Some(b'i') => integer(input, position).map(|(_, end)| end),
        Some(b'0'..=b'9') => string(input, position).map(|(_, end)| end),
        Some(b'l') => {
            if depth > MAX_DEPTH {
                return fail(position, "nesting is deeper than 16");
            }
            let mut cursor = position + 1;
            loop {
                match input.get(cursor) {
                    Some(b'e') => return Ok(cursor + 1),
                    None => return fail(cursor, "input ends inside a list"),
                    Some(_) => cursor = validate(input, cursor, depth + 1)?,
                }
            }
        }
        Some(b'd') => {
            if depth > MAX_DEPTH {
                return fail(position, "nesting is deeper than 16");
            }
            let mut cursor = position + 1;
            let mut previous: Option<&[u8]> = None;
            loop {
                match input.get(cursor) {
                    Some(b'e') => return Ok(cursor + 1),
                    None => return fail(cursor, "input ends inside a dictionary"),
                    Some(b'0'..=b'9') => {}
                    Some(_) => return fail(cursor, "dictionary key is not a byte string"),
                }
                let (key, value) = string(input, cursor)?;
                if previous.is_some_and(|previous| key <= previous) {
                    return fail(cursor, "dictionary keys are repeated or out of order");
                }
                previous = Some(key);
                cursor = validate(input, value, depth + 1)?;
            }
        }
        Some(_) => fail(position, "unexpected byte"),
    }
}

/// Read a canonical integer that fits in `i64`, returning it and its end.
fn integer(input: &[u8], position: usize) -> Result<(i64, usize), BencodeError> {
    let mut cursor = position + 1;
    let negative = input.get(cursor) == Some(&b'-');
    if negative {
        cursor += 1;
    }
    let digits = cursor;
    let mut value: i64 = 0;
    while let Some(&byte) = input.get(cursor) {
        if !byte.is_ascii_digit() {
            break;
        }
        let digit = i64::from(byte - b'0');
        value = value
            .checked_mul(10)
            .and_then(|value| {
                if negative {
                    value.checked_sub(digit)
                } else {
                    value.checked_add(digit)
                }
            })
            .ok_or(BencodeError {
                offset: position,
                reason: "integer does not fit in 64 bits",
            })?;
        cursor += 1;
    }
    match input.get(cursor) {
        Some(b'e') => {}
        None => return fail(cursor, "input ends inside an integer"),
        Some(_) => return fail(cursor, "integer has a non-digit"),
    }
    let count = cursor - digits;
    if count == 0 {
        return fail(position, "integer has no digits");
    }
    if input[digits] == b'0' && (count > 1 || negative) {
        return fail(position, "integer is not in canonical form");
    }
    Ok((value, cursor + 1))
}

/// Read a byte string, returning its bytes and where the next value starts.
fn string(input: &[u8], position: usize) -> Result<(&[u8], usize), BencodeError> {
    let mut cursor = position;
    let mut length: usize = 0;
    while let Some(&byte) = input.get(cursor) {
        if !byte.is_ascii_digit() {
            break;
        }
        length = length
            .checked_mul(10)
            .and_then(|length| length.checked_add(usize::from(byte - b'0')))
            .filter(|length| *length <= MAX_INPUT_BYTES)
            .ok_or(BencodeError {
                offset: position,
                reason: "byte string is longer than the input",
            })?;
        cursor += 1;
    }
    if input.get(cursor) != Some(&b':') {
        return fail(cursor, "byte string length is not followed by ':'");
    }
    if input[position] == b'0' && cursor - position > 1 {
        return fail(position, "byte string length is not in canonical form");
    }
    let start = cursor + 1;
    let end = start
        .checked_add(length)
        .filter(|end| *end <= input.len())
        .ok_or(BencodeError {
            offset: position,
            reason: "byte string is longer than the input",
        })?;
    Ok((&input[start..end], end))
}

/// The end of a value already validated by [`parse`].
fn end_of(input: &[u8], position: usize) -> Option<usize> {
    validate(input, position, 1).ok()
}

impl<'a> Value<'a> {
    /// Where the value's bytes are in the parsed input.
    pub fn span(&self) -> Range<usize> {
        self.start..self.end
    }

    /// The value's encoded bytes.
    pub fn raw(&self) -> &'a [u8] {
        &self.input[self.start..self.end]
    }

    pub fn as_int(&self) -> Option<i64> {
        (self.input[self.start] == b'i')
            .then(|| integer(self.input, self.start).ok().map(|(value, _)| value))
            .flatten()
    }

    pub fn as_bytes(&self) -> Option<&'a [u8]> {
        self.input[self.start]
            .is_ascii_digit()
            .then(|| string(self.input, self.start).ok().map(|(bytes, _)| bytes))
            .flatten()
    }

    pub fn as_str(&self) -> Option<&'a str> {
        std::str::from_utf8(self.as_bytes()?).ok()
    }

    pub fn is_dict(&self) -> bool {
        self.input[self.start] == b'd'
    }

    /// The items of a list, or `None` for another kind of value.
    pub fn list(&self) -> Option<impl Iterator<Item = Value<'a>> + use<'a>> {
        (self.input[self.start] == b'l').then(|| Items {
            input: self.input,
            cursor: self.start + 1,
        })
    }

    /// The entries of a dictionary in key order, or `None` for another kind
    /// of value.
    pub fn dict(&self) -> Option<impl Iterator<Item = (&'a [u8], Value<'a>)> + use<'a>> {
        self.is_dict().then(|| Entries {
            input: self.input,
            cursor: self.start + 1,
        })
    }

    /// The value of a dictionary key.
    pub fn get(&self, key: &[u8]) -> Option<Value<'a>> {
        self.dict()?
            .find(|(candidate, _)| *candidate == key)
            .map(|(_, value)| value)
    }
}

struct Items<'a> {
    input: &'a [u8],
    cursor: usize,
}

impl<'a> Iterator for Items<'a> {
    type Item = Value<'a>;

    fn next(&mut self) -> Option<Value<'a>> {
        if self.input.get(self.cursor)? == &b'e' {
            return None;
        }
        let start = self.cursor;
        let end = end_of(self.input, start)?;
        self.cursor = end;
        Some(Value {
            input: self.input,
            start,
            end,
        })
    }
}

struct Entries<'a> {
    input: &'a [u8],
    cursor: usize,
}

impl<'a> Iterator for Entries<'a> {
    type Item = (&'a [u8], Value<'a>);

    fn next(&mut self) -> Option<(&'a [u8], Value<'a>)> {
        if self.input.get(self.cursor)? == &b'e' {
            return None;
        }
        let (key, start) = string(self.input, self.cursor).ok()?;
        let end = end_of(self.input, start)?;
        self.cursor = end;
        Some((
            key,
            Value {
                input: self.input,
                start,
                end,
            },
        ))
    }
}

/// Append a byte string in bencode form.
pub fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(bytes.len().to_string().as_bytes());
    out.push(b':');
    out.extend_from_slice(bytes);
}
