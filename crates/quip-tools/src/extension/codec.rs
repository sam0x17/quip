//! Bounded newline-delimited JSON frames shared by hosts and extensions.

use super::{MAX_FRAME_BYTES, ProtocolError, Request, Response, Result};
use std::io::{BufRead, Read, Write};

/// Reads one frame without its line terminator. Returns `None` at a clean end
/// of input. A frame longer than [`MAX_FRAME_BYTES`] is rejected after reading
/// at most one byte past the limit, so a peer cannot force an unbounded buffer.
pub fn read_frame(reader: &mut impl BufRead) -> Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    reader
        .by_ref()
        .take(MAX_FRAME_BYTES as u64 + 1)
        .read_until(b'\n', &mut line)?;
    finish_frame(line)
}

/// Shared by synchronous and asynchronous readers after a bounded read.
pub(crate) fn finish_frame(mut line: Vec<u8>) -> Result<Option<Vec<u8>>> {
    if line.is_empty() {
        return Ok(None);
    }
    if line.len() > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge);
    }
    if line.pop() != Some(b'\n') {
        return Err(ProtocolError::Truncated);
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    Ok(Some(line))
}

pub fn decode_request(frame: &[u8]) -> Result<Request> {
    let request: Request = serde_json::from_slice(frame)
        .map_err(|error| ProtocolError::Malformed(error.to_string()))?;
    request.validate()?;
    Ok(request)
}

pub fn decode_response(frame: &[u8]) -> Result<Response> {
    let response: Response = serde_json::from_slice(frame)
        .map_err(|error| ProtocolError::Malformed(error.to_string()))?;
    response.validate()?;
    Ok(response)
}

/// Validates and serializes one request, including its newline.
pub fn encode_request(request: &Request) -> Result<Vec<u8>> {
    request.validate()?;
    encode(request)
}

/// Validates and serializes one response, including its newline.
pub fn encode_response(response: &Response) -> Result<Vec<u8>> {
    response.validate()?;
    encode(response)
}

fn encode(message: &impl serde::Serialize) -> Result<Vec<u8>> {
    let mut bytes =
        serde_json::to_vec(message).map_err(|error| ProtocolError::Malformed(error.to_string()))?;
    bytes.push(b'\n');
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge);
    }
    Ok(bytes)
}

/// Extension side: the next host message, or `None` when the host closed input.
pub fn read_request(reader: &mut impl BufRead) -> Result<Option<Request>> {
    read_frame(reader)?
        .map(|frame| decode_request(&frame))
        .transpose()
}

/// Extension side.
pub fn write_response(writer: &mut impl Write, response: &Response) -> Result<()> {
    write_all(writer, &encode_response(response)?)
}

/// Host side.
pub fn write_request(writer: &mut impl Write, request: &Request) -> Result<()> {
    write_all(writer, &encode_request(request)?)
}

/// Host side: the next extension message, or `None` when the extension closed output.
pub fn read_response(reader: &mut impl BufRead) -> Result<Option<Response>> {
    read_frame(reader)?
        .map(|frame| decode_response(&frame))
        .transpose()
}

fn write_all(writer: &mut impl Write, bytes: &[u8]) -> Result<()> {
    writer.write_all(bytes)?;
    writer.flush()?;
    Ok(())
}
