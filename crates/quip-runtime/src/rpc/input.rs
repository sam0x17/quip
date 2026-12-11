//! Reads `quip-rpc` input as the upstream `jsonl.js` splits it: records end at LF
//! only, one CR before the LF is dropped, U+2028 and U+2029 stay inside a
//! record, invalid UTF-8 becomes U+FFFD, and a last line without an LF is a
//! record when the input ends.
//!
//! A line longer than the record limit is never held: the reader discards it
//! through its LF and reports its size. Every record holds its bytes against
//! the in-flight input budget until the request it carries is answered, so a
//! host that sends faster than the process answers stops being read.

use quip_types::rpc::{MAX_RPC_INPUT_RECORD_BYTES, RPC_IN_FLIGHT_INPUT_BYTES};
use std::sync::Arc;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt},
    sync::{OwnedSemaphorePermit, Semaphore},
};

/// The least a record counts against the input budget, so a flood of tiny
/// records cannot hold an unbounded number of requests.
pub(crate) const MIN_RECORD_COST: usize = 4096;

/// One input line.
#[derive(Debug)]
pub(crate) enum Line {
    /// A record's text, without its LF and one CR before it.
    Record {
        text: String,
        /// The record's share of the input budget, released when dropped.
        permit: OwnedSemaphorePermit,
    },
    /// A line longer than the record limit, discarded through its LF.
    /// `bytes` counts it without the LF.
    TooLarge { bytes: u64 },
}

pub(crate) struct Input<R> {
    reader: R,
    budget: Arc<Semaphore>,
    capacity: usize,
    max_record: usize,
    line: Vec<u8>,
    /// Bytes of an oversize line discarded so far.
    discarded: Option<u64>,
    /// A complete line waiting for its budget, kept here so a cancelled read
    /// loses nothing.
    complete: Option<Vec<u8>>,
}

impl<R: AsyncBufRead + Unpin> Input<R> {
    pub fn new(reader: R) -> Self {
        Self::with_limits(
            reader,
            MAX_RPC_INPUT_RECORD_BYTES,
            RPC_IN_FLIGHT_INPUT_BYTES,
        )
    }

    pub fn with_limits(reader: R, max_record: usize, budget: usize) -> Self {
        Self {
            reader,
            budget: Arc::new(Semaphore::new(budget)),
            capacity: budget,
            max_record,
            line: Vec::new(),
            discarded: None,
            complete: None,
        }
    }

    /// The next line, or `None` once the input has ended. Cancel-safe: a
    /// call dropped while it waits loses no input.
    pub async fn next(&mut self) -> std::io::Result<Option<Line>> {
        loop {
            if let Some(line) = &self.complete {
                let cost = line
                    .len()
                    .max(MIN_RECORD_COST)
                    .min(self.capacity)
                    .min(u32::MAX as usize) as u32;
                let permit = self
                    .budget
                    .clone()
                    .acquire_many_owned(cost)
                    .await
                    .expect("the input budget is never closed");
                let mut line = self.complete.take().expect("checked above");
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                let text = String::from_utf8(line)
                    .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned());
                return Ok(Some(Line::Record { text, permit }));
            }
            let chunk = self.reader.fill_buf().await?;
            if chunk.is_empty() {
                if let Some(bytes) = self.discarded.take() {
                    return Ok(Some(Line::TooLarge { bytes }));
                }
                if self.line.is_empty() {
                    return Ok(None);
                }
                self.complete = Some(std::mem::take(&mut self.line));
                continue;
            }
            let end = chunk.iter().position(|&byte| byte == b'\n');
            let taken = end.unwrap_or(chunk.len());
            if let Some(discarded) = &mut self.discarded {
                *discarded += taken as u64;
            } else if self.line.len() + taken > self.max_record {
                self.discarded = Some((self.line.len() + taken) as u64);
                self.line = Vec::new();
            } else {
                self.line.extend_from_slice(&chunk[..taken]);
            }
            let consumed = end.map_or(taken, |end| end + 1);
            self.reader.consume(consumed);
            if end.is_some() {
                if let Some(bytes) = self.discarded.take() {
                    return Ok(Some(Line::TooLarge { bytes }));
                }
                self.complete = Some(std::mem::take(&mut self.line));
            }
        }
    }

    /// Input bytes the parsed requests may still hold.
    #[cfg(test)]
    fn available(&self) -> usize {
        self.budget.available_permits()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{pin::Pin, task::Poll};
    use tokio::io::{AsyncRead, BufReader, ReadBuf};

    /// Hands out its bytes `step` at a time, as a pipe may.
    struct Trickle {
        bytes: Vec<u8>,
        at: usize,
        step: usize,
    }

    impl AsyncRead for Trickle {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let end = (self.at + self.step)
                .min(self.bytes.len())
                .min(self.at + buf.remaining());
            buf.put_slice(&self.bytes[self.at..end]);
            self.at = end;
            Poll::Ready(Ok(()))
        }
    }

    fn input(bytes: &[u8], step: usize, max_record: usize) -> Input<BufReader<Trickle>> {
        let trickle = Trickle {
            bytes: bytes.to_vec(),
            at: 0,
            step,
        };
        Input::with_limits(BufReader::new(trickle), max_record, 1 << 20)
    }

    async fn lines(mut input: Input<BufReader<Trickle>>) -> Vec<Result<String, u64>> {
        let mut lines = Vec::new();
        while let Some(line) = input.next().await.unwrap() {
            lines.push(match line {
                Line::Record { text, .. } => Ok(text),
                Line::TooLarge { bytes } => Err(bytes),
            });
        }
        lines
    }

    #[tokio::test]
    async fn records_end_at_lf_alone_and_drop_one_cr_before_it() {
        let bytes = "{\"a\":1}\r\n{\"b\":\"x\u{2028}y\u{2029}z\"}\n\r\r\n\n{\"c\":3}";
        for step in [1, 2, 3, 7, 4096] {
            assert_eq!(
                lines(input(bytes.as_bytes(), step, 1024)).await,
                [
                    Ok("{\"a\":1}".to_owned()),
                    Ok("{\"b\":\"x\u{2028}y\u{2029}z\"}".to_owned()),
                    Ok("\r".to_owned()),
                    Ok(String::new()),
                    Ok("{\"c\":3}".to_owned()),
                ],
                "{step} bytes at a time"
            );
        }
    }

    #[tokio::test]
    async fn invalid_utf8_becomes_replacement_characters() {
        let mut bytes = b"{\"text\":\"a".to_vec();
        bytes.extend_from_slice(&[0xff, 0xe2, 0x82]);
        bytes.extend_from_slice("b\u{20ac}\"}\n".as_bytes());
        for step in [1, 2, 4096] {
            assert_eq!(
                lines(input(&bytes, step, 1024)).await,
                [Ok("{\"text\":\"a\u{fffd}\u{fffd}b\u{20ac}\"}".to_owned())]
            );
        }
    }

    #[tokio::test]
    async fn oversize_lines_are_discarded_through_their_lf_and_reading_goes_on() {
        let long = "x".repeat(40);
        let bytes = format!("{long}\n{{}}\n{long}y\r\n{}\n{long}", "z".repeat(16));
        for step in [1, 5, 4096] {
            assert_eq!(
                lines(input(bytes.as_bytes(), step, 16)).await,
                [
                    Err(40),
                    Ok("{}".to_owned()),
                    Err(42),
                    Ok("z".repeat(16)),
                    Err(40),
                ],
                "{step} bytes at a time"
            );
        }
    }

    #[tokio::test]
    async fn an_empty_input_has_no_records() {
        assert!(lines(input(b"", 1, 16)).await.is_empty());
    }

    #[tokio::test]
    async fn records_hold_their_bytes_until_dropped_and_reading_waits_for_them() {
        let bytes = format!("{}\n{}\n", "a".repeat(5000), "b".repeat(10));
        let mut input = Input::with_limits(BufReader::new(bytes.as_bytes()), 8192, 6000);
        let Some(Line::Record { text, permit }) = input.next().await.unwrap() else {
            panic!("expected a record");
        };
        assert_eq!(text.len(), 5000);
        assert_eq!(input.available(), 1000);
        // The second record costs at least 4 KiB, more than is left.
        let waiting = tokio::time::timeout(std::time::Duration::from_millis(50), input.next());
        assert!(waiting.await.is_err());
        drop(permit);
        let Some(Line::Record { text, .. }) = input.next().await.unwrap() else {
            panic!("expected the second record after the first was dropped");
        };
        assert_eq!(text, "b".repeat(10));
    }
}
