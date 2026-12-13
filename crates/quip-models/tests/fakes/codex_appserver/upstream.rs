//! The fake's model provider client in `app-server` mode: one
//! `POST <base_url>/responses` over plain HTTP/1.1, read as server-sent
//! events, as Codex sends a request with its retries off. Only `http://`
//! base URLs work: calibration's upstream is on loopback.

use serde_json::Value;
use std::{
    io::{ErrorKind, Read, Write},
    net::{TcpStream, ToSocketAddrs},
    time::Duration,
};

/// How long connecting may take.
const CONNECT: Duration = Duration::from_secs(1);

/// How often a quiet stream checks that its turn still runs.
const POLL: Duration = Duration::from_millis(100);

/// How a request ended.
pub enum Outcome {
    /// The response completed.
    Completed,
    /// The stream ended, or broke, before the response completed.
    Ended,
    /// The upstream answered with this status instead of a stream.
    Status(u16),
    /// No connection could be made.
    Unreachable,
    /// The turn went away, so the stream was dropped.
    Stopped,
}

/// Posts `body` to `<base_url>/responses` and hands each event to `play`,
/// which answers `None` to stop (the turn went away) or whether the
/// response completed. While the stream is quiet, `running` says whether
/// to keep waiting.
pub fn post(
    base_url: &str,
    body: &Value,
    mut play: impl FnMut(&Value) -> Option<bool>,
    mut running: impl FnMut() -> bool,
) -> Outcome {
    let Some(rest) = base_url.strip_prefix("http://") else {
        return Outcome::Unreachable;
    };
    let (authority, path) = rest.find('/').map_or((rest, ""), |at| rest.split_at(at));
    let path = format!("{}/responses", path.trim_end_matches('/'));
    let Some(address) = authority
        .to_socket_addrs()
        .ok()
        .and_then(|mut addresses| addresses.next())
    else {
        return Outcome::Unreachable;
    };
    let Ok(mut stream) = TcpStream::connect_timeout(&address, CONNECT) else {
        return Outcome::Unreachable;
    };
    let body = body.to_string();
    let head = format!(
        "POST {path} HTTP/1.1\r\nhost: {authority}\r\ncontent-type: application/json\r\n\
         accept: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    if stream
        .write_all(head.as_bytes())
        .and_then(|()| stream.write_all(body.as_bytes()))
        .is_err()
        || stream.set_read_timeout(Some(POLL)).is_err()
    {
        return Outcome::Ended;
    }
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 8192];
    let mut streaming = false;
    loop {
        if !streaming && let Some(end) = find(&buffer, b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buffer[..end]).into_owned();
            buffer.drain(..end + 4);
            let status = head
                .split_whitespace()
                .nth(1)
                .and_then(|status| status.parse::<u16>().ok())
                .unwrap_or_default();
            if status != 200 {
                return Outcome::Status(status);
            }
            streaming = true;
        }
        while streaming && let Some(end) = find(&buffer, b"\n\n") {
            let event: Vec<u8> = buffer.drain(..end + 2).collect();
            let event = String::from_utf8_lossy(&event).into_owned();
            for data in event.lines().filter_map(|line| line.strip_prefix("data:")) {
                let Ok(event) = serde_json::from_str::<Value>(data.trim()) else {
                    continue;
                };
                match play(&event) {
                    None => return Outcome::Stopped,
                    Some(true) => return Outcome::Completed,
                    Some(false) => {}
                }
            }
        }
        match stream.read(&mut chunk) {
            Ok(0) => return Outcome::Ended,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if !running() {
                    return Outcome::Stopped;
                }
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => return Outcome::Ended,
        }
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
