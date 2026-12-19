use std::{error::Error, fmt};

const UTF8_BOM: &[u8; 3] = b"\xef\xbb\xbf";

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SseError {
    LineTooLarge,
    EventTooLarge,
    InvalidUtf8,
    Incomplete,
}

impl fmt::Display for SseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::LineTooLarge => "SSE line exceeds the byte limit",
            Self::EventTooLarge => "SSE event exceeds the byte limit",
            Self::InvalidUtf8 => "SSE stream contains invalid UTF-8",
            Self::Incomplete => "SSE stream ended before an event boundary",
        })
    }
}

impl Error for SseError {}

/// Incremental SSE framing with strict UTF-8 and bounded retained field data.
/// Limits exclude line endings and the optional initial BOM. The event limit
/// includes the event name, data values, and inserted multiline separators.
pub(crate) struct SseDecoder {
    max_line_bytes: usize,
    max_event_bytes: usize,
    line: Vec<u8>,
    data: String,
    event: Option<String>,
    has_data: bool,
    pending_fields: bool,
    skip_lf: bool,
    at_start: bool,
    bom_prefix_len: usize,
}

impl SseDecoder {
    pub(crate) fn new(max_line_bytes: usize, max_event_bytes: usize) -> Self {
        Self {
            max_line_bytes,
            max_event_bytes,
            line: Vec::new(),
            data: String::new(),
            event: None,
            has_data: false,
            pending_fields: false,
            skip_lf: false,
            at_start: true,
            bom_prefix_len: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<Vec<SseEvent>, SseError> {
        let mut events = Vec::new();
        self.push_into(bytes, &mut events)?;
        Ok(events)
    }

    /// Feed a bounded transport chunk, retaining completed events even if a
    /// later byte fails. Event count scales with chunk size, so callers must
    /// cap chunks separately from line/event limits and drain completed events
    /// before reporting an error. Discard this decoder after any error.
    #[inline]
    pub(crate) fn push_into(
        &mut self,
        bytes: &[u8],
        events: &mut Vec<SseEvent>,
    ) -> Result<(), SseError> {
        // Skip delimiter scanning for a single payload byte.
        if let [byte] = bytes
            && !self.at_start
            && !self.skip_lf
            && !matches!(byte, b'\n' | b'\r')
        {
            return self.append(bytes);
        }
        self.push_lines(bytes, events)
    }

    fn push_lines(&mut self, mut bytes: &[u8], events: &mut Vec<SseEvent>) -> Result<(), SseError> {
        while self.at_start {
            let Some((&first, rest)) = bytes.split_first() else {
                return Ok(());
            };
            if first != UTF8_BOM[self.bom_prefix_len] {
                // A partial match is ordinary data, even across chunks.
                self.append(&UTF8_BOM[..self.bom_prefix_len])?;
                self.at_start = false;
                break;
            }
            bytes = rest;
            self.bom_prefix_len += 1;
            self.at_start = self.bom_prefix_len < UTF8_BOM.len();
        }

        while !bytes.is_empty() {
            if std::mem::take(&mut self.skip_lf) {
                bytes = bytes.strip_prefix(b"\n").unwrap_or(bytes);
            }
            let Some(end) = bytes.iter().position(|b| matches!(b, b'\r' | b'\n')) else {
                return self.append(bytes);
            };
            self.append(&bytes[..end])?;
            self.skip_lf = bytes[end] == b'\r';
            self.finish_line(events)?;
            bytes = &bytes[end + 1..];
        }
        Ok(())
    }

    #[inline]
    fn append(&mut self, bytes: &[u8]) -> Result<(), SseError> {
        let len = self.line.len();
        if bytes.len() > self.max_line_bytes - len {
            return Err(SseError::LineTooLarge);
        }
        let capacity = self.line.capacity();
        if bytes.len() > capacity - len {
            // A bulk append can start the buffer just below the limit.
            // Keep geometric growth without doubling past that limit.
            let target = capacity.saturating_mul(2).max(8).min(self.max_line_bytes);
            self.line.reserve_exact(bytes.len().max(target - len));
        }
        self.line.extend_from_slice(bytes);
        Ok(())
    }

    /// EOF never dispatches a buffered event. A trailing UTF-8 comment may lack
    /// its line ending, but noncomment fields need an empty-line terminator.
    pub(crate) fn finish(&mut self) -> Result<(), SseError> {
        if (self.at_start && self.bom_prefix_len != 0) || self.pending_fields {
            return Err(SseError::Incomplete);
        }
        if self.line.is_empty() {
            return Ok(());
        }
        let line = std::str::from_utf8(&self.line).map_err(|_| SseError::InvalidUtf8)?;
        if line.starts_with(':') {
            Ok(())
        } else {
            Err(SseError::Incomplete)
        }
    }

    fn finish_line(&mut self, events: &mut Vec<SseEvent>) -> Result<(), SseError> {
        if self.line.is_empty() {
            if self.has_data {
                events.push(SseEvent {
                    event: self.event.take(),
                    data: std::mem::take(&mut self.data),
                });
            } else {
                self.event = None;
            }
            self.has_data = false;
            self.pending_fields = false;
            return Ok(());
        }

        let line = std::str::from_utf8(&self.line).map_err(|_| SseError::InvalidUtf8)?;
        if !line.starts_with(':') {
            self.pending_fields = true;
            let (field, value) = line.split_once(':').unwrap_or((line, ""));
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "data" => {
                    let length = self
                        .data
                        .len()
                        .checked_add(usize::from(self.has_data))
                        .and_then(|length| length.checked_add(value.len()))
                        .and_then(|length| {
                            length.checked_add(self.event.as_ref().map_or(0, String::len))
                        })
                        .ok_or(SseError::EventTooLarge)?;
                    if length > self.max_event_bytes {
                        return Err(SseError::EventTooLarge);
                    }
                    if self.has_data {
                        self.data.push('\n');
                    }
                    self.data.push_str(value);
                    self.has_data = true;
                }
                "event" => {
                    let length = self
                        .data
                        .len()
                        .checked_add(value.len())
                        .ok_or(SseError::EventTooLarge)?;
                    if length > self.max_event_bytes {
                        return Err(SseError::EventTooLarge);
                    }
                    self.event = Some(value.to_owned());
                }
                _ => {}
            }
        }
        self.line.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(name: Option<&str>, data: &str) -> SseEvent {
        SseEvent {
            event: name.map(str::to_owned),
            data: data.into(),
        }
    }

    #[test]
    fn all_chunk_boundaries_preserve_bom_utf8_crlf_and_multiple_events() {
        let input = "\u{feff}: comment\r\nid: 4\r\nevent: error\r\ndata: hλ\r\ndata: 終\r\n\r\ndata:[DONE]\n\n";
        let expected = vec![event(Some("error"), "hλ\n終"), event(None, "[DONE]")];
        for split in 0..=input.len() {
            let mut decoder = SseDecoder::new(64, 64);
            let mut output = decoder.push(&input.as_bytes()[..split]).unwrap();
            output.extend(decoder.push(&input.as_bytes()[split..]).unwrap());
            decoder.finish().unwrap();
            assert_eq!(output, expected, "byte split {split}");
        }
        let mut decoder = SseDecoder::new(64, 64);
        let mut output = Vec::new();
        for byte in input.as_bytes() {
            output.extend(decoder.push(&[*byte]).unwrap());
        }
        decoder.finish().unwrap();
        assert_eq!(output, expected);
    }

    #[test]
    fn cr_lf_and_crlf_dispatch_identically() {
        for delimiter in ["\r", "\n", "\r\n"] {
            let input = ["data: one", "", "data: two", "", ""].join(delimiter);
            let mut decoder = SseDecoder::new(32, 32);
            assert_eq!(
                decoder.push(input.as_bytes()).unwrap(),
                [event(None, "one"), event(None, "two")]
            );
            decoder.finish().unwrap();
        }
    }

    #[test]
    fn data_waits_for_empty_line_and_empty_data_still_dispatches() {
        let mut decoder = SseDecoder::new(32, 32);
        assert!(decoder.push(b"data: pending\n").unwrap().is_empty());
        assert_eq!(decoder.push(b"\n").unwrap(), [event(None, "pending")]);
        assert_eq!(decoder.push(b"data:\n\n").unwrap(), [event(None, "")]);
        decoder.finish().unwrap();
    }

    #[test]
    fn multiline_values_strip_one_space_and_preserve_empty_fields() {
        let mut decoder = SseDecoder::new(32, 64);
        assert_eq!(
            decoder
                .push(b"data: first\ndata:\ndata:  third\ndata\ndata:\tlast\n\n")
                .unwrap(),
            [event(None, "first\n\n third\n\n\tlast")]
        );
    }

    #[test]
    fn latest_event_field_is_preserved_and_resets_at_each_boundary() {
        let mut decoder = SseDecoder::new(32, 32);
        assert_eq!(
            decoder
                .push(b"event: discarded\n\nevent: old\nevent: error\ndata:x\n\ndata:y\n\nevent:\ndata:z\n\n")
                .unwrap(),
            [
                event(Some("error"), "x"),
                event(None, "y"),
                event(Some(""), "z")
            ]
        );
    }

    #[test]
    fn comments_and_unknown_fields_do_not_change_data() {
        let mut decoder = SseDecoder::new(32, 32);
        assert_eq!(
            decoder
                .push(b":data: fake\nid: 1\nretry: 4\nunknown\ndata:x\n: heartbeat\n\n")
                .unwrap(),
            [event(None, "x")]
        );
        decoder.finish().unwrap();
    }

    #[test]
    fn bom_is_ignored_only_at_stream_start() {
        let mut decoder = SseDecoder::new(32, 32);
        assert_eq!(
            decoder.push("data: \u{feff}value\n\n".as_bytes()).unwrap(),
            [event(None, "\u{feff}value")]
        );
        assert!(
            decoder
                .push("\u{feff}data:ignored\n\n".as_bytes())
                .unwrap()
                .is_empty()
        );

        let mut decoder = SseDecoder::new(0, 0);
        assert!(decoder.push(UTF8_BOM).unwrap().is_empty());
        decoder.finish().unwrap();
    }

    #[test]
    fn non_bom_prefix_is_not_discarded() {
        // U+FEFE shares the first two UTF-8 bytes with the BOM.
        let mut decoder = SseDecoder::new(32, 32);
        assert!(decoder.push(b"\xef\xbb").unwrap().is_empty());
        assert!(decoder.push(b"\xbedata: ignored\n\n").unwrap().is_empty());
        decoder.finish().unwrap();
    }

    #[test]
    fn a_full_line_can_end_in_a_later_chunk_but_cannot_grow() {
        for width in [1, 2, 3, 7, 64, 1024] {
            let mut decoder = SseDecoder::new(64, 64);
            let mut events = Vec::new();
            let payload = format!("{}x", "λ".repeat(29));
            let input = format!("data:{payload}\r");
            for piece in input.as_bytes().chunks(width) {
                decoder.push_into(piece, &mut events).unwrap();
            }
            decoder.push_into(b"", &mut events).unwrap();
            decoder.push_into(b"\n", &mut events).unwrap();
            assert!(events.is_empty());
            decoder.push_into(b"\r\n", &mut events).unwrap();
            assert_eq!(events, [event(None, &payload)]);
            decoder.push_into(&[b'x'; 61], &mut events).unwrap();
            assert_eq!(
                decoder.push_into(b"four\n", &mut events),
                Err(SseError::LineTooLarge)
            );
            assert!(decoder.line.len() <= 64);
        }
    }

    #[test]
    fn a_nearly_full_line_does_not_double_its_buffer_on_the_last_piece() {
        let line = [b':'; 64];
        for split in [63, 56] {
            let mut decoder = SseDecoder::new(line.len(), 0);
            assert!(decoder.push(&line[..split]).unwrap().is_empty());
            assert!(decoder.push(&line[split..]).unwrap().is_empty());
            assert_eq!(decoder.line.len(), line.len());
            assert!(decoder.push(b"\n").unwrap().is_empty());
            assert!(decoder.line.capacity() <= line.len());
        }
    }

    #[test]
    fn line_limit_applies_to_bytes_before_appending() {
        let mut decoder = SseDecoder::new(8, 8);
        assert_eq!(
            decoder.push("data: λ\r\n\r\n".as_bytes()).unwrap(),
            [event(None, "λ")]
        );
        let mut decoder = SseDecoder::new(8, 8);
        decoder.push(b"12345678").unwrap();
        assert_eq!(decoder.push(b"9"), Err(SseError::LineTooLarge));
        assert_eq!(decoder.line.len(), 8);
    }

    #[test]
    fn event_limit_counts_multiline_separators_and_event_name() {
        let mut decoder = SseDecoder::new(32, 6);
        assert_eq!(
            decoder.push(b"event:e\ndata:ab\ndata:cd\n\n").unwrap(),
            [event(Some("e"), "ab\ncd")]
        );
        let mut decoder = SseDecoder::new(32, 5);
        decoder.push(b"event:e\ndata:ab\n").unwrap();
        assert_eq!(decoder.push(b"data:cd\n"), Err(SseError::EventTooLarge));
        assert_eq!(decoder.data, "ab");

        let mut decoder = SseDecoder::new(32, 3);
        decoder.push(b"data:ab\n").unwrap();
        assert_eq!(decoder.push(b"event:cd\n"), Err(SseError::EventTooLarge));
        assert!(decoder.event.is_none());
    }

    #[test]
    fn zero_event_limit_accepts_one_empty_data_field_but_not_a_separator() {
        let mut decoder = SseDecoder::new(32, 0);
        assert_eq!(decoder.push(b"data:\n\n").unwrap(), [event(None, "")]);
        assert_eq!(
            decoder.push(b"data:\ndata:\n"),
            Err(SseError::EventTooLarge)
        );
    }

    #[test]
    fn malformed_utf8_is_rejected_in_data_comments_and_unknown_fields() {
        for input in [
            &b"data:\xff\n\n"[..],
            &b":\xc0\xaf\n"[..],
            &b"unknown:\xed\xa0\x80\n"[..],
        ] {
            let mut decoder = SseDecoder::new(32, 32);
            assert_eq!(decoder.push(input), Err(SseError::InvalidUtf8));
        }
    }

    #[test]
    fn completed_events_survive_later_errors_independently_of_chunk_boundaries() {
        let complete = b"data:kept\n\n";
        for (bad, expected_error) in [
            (&b"data:\xff\n"[..], SseError::InvalidUtf8),
            (&b"0123456789abcdefg"[..], SseError::LineTooLarge),
            (&b"data:123456789\n"[..], SseError::EventTooLarge),
        ] {
            let input = [complete.as_slice(), bad].concat();
            let mut decoder = SseDecoder::new(16, 8);
            let mut combined = vec![event(None, "earlier")];
            assert_eq!(
                decoder.push_into(&input, &mut combined),
                Err(expected_error)
            );
            assert_eq!(combined, [event(None, "earlier"), event(None, "kept")]);

            for split in 0..=input.len() {
                let mut decoder = SseDecoder::new(16, 8);
                let mut split_events = vec![event(None, "earlier")];
                let result = decoder
                    .push_into(&input[..split], &mut split_events)
                    .and_then(|()| decoder.push_into(&input[split..], &mut split_events));
                assert_eq!(result, Err(expected_error), "byte split {split}");
                assert_eq!(split_events, combined, "byte split {split}");
            }
        }
    }

    #[test]
    fn eof_rejects_incomplete_noncomment_blocks_without_dispatching() {
        for input in [
            &b"data:partial"[..],
            &b"data:partial\n"[..],
            &b"data:\n:heartbeat\n"[..],
            &b"event:error\n"[..],
            &b"unknown:value\n"[..],
            &b"\xef\xbb"[..],
        ] {
            let mut decoder = SseDecoder::new(32, 32);
            assert!(decoder.push(input).unwrap().is_empty());
            assert_eq!(decoder.finish(), Err(SseError::Incomplete));
        }
    }

    #[test]
    fn eof_permits_only_comments_and_empty_lines_after_an_event() {
        for tail in ["", ":heartbeat", ":heartbeat\r", "\r\n\n: λ\r\n"] {
            let mut decoder = SseDecoder::new(32, 32);
            assert_eq!(decoder.push(b"data:x\n\n").unwrap(), [event(None, "x")]);
            assert!(decoder.push(tail.as_bytes()).unwrap().is_empty());
            decoder.finish().unwrap();
        }
        let mut decoder = SseDecoder::new(32, 32);
        decoder.push(b":\xff").unwrap();
        assert_eq!(decoder.finish(), Err(SseError::InvalidUtf8));
    }
}
