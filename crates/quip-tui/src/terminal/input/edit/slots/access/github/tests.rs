use super::*;
use tokio::io::{AsyncWriteExt, duplex};

fn response(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

#[test]
fn status_mapping_cannot_return_server_data() {
    for (body, expected) in [
        (r#"{"workflow_runs":[]}"#, Some(Outcome::NoRuns)),
        (
            r#"{"workflow_runs":[{"status":"completed","conclusion":"success","title":"synthetic"}]}"#,
            Some(Outcome::Passed),
        ),
        (
            r#"{"workflow_runs":[{"status":"completed","conclusion":"failure"}]}"#,
            Some(Outcome::Failed),
        ),
        (
            r#"{"workflow_runs":[{"status":"in_progress","conclusion":null}]}"#,
            Some(Outcome::Running),
        ),
        (
            r#"{"workflow_runs":[{"status":"synthetic","conclusion":null}]}"#,
            None,
        ),
        (
            r#"{"workflow_runs":[{"status":"completed","conclusion":"success","conclusion":"failure"}]}"#,
            None,
        ),
        (
            r#"{"workflow_runs":[{"status":"completed","conclusion":"success"},{"status":"queued"}]}"#,
            None,
        ),
        (
            r#"{"workflow_runs":[{"status":"completed","conclusion":"cancelled"}]}"#,
            None,
        ),
        (
            r#"{"workflow_runs":[{"status":"queued","conclusion":"failure"}]}"#,
            None,
        ),
        (r#"{"message":"synthetic"}"#, None),
    ] {
        assert_eq!(parse(response(body).as_bytes()), expected);
    }
}

#[test]
fn response_framing_is_unique_and_bounded() {
    let body = r#"{"workflow_runs":[]}"#;
    let ok = response(body);
    for n in 0..ok.len() {
        assert!(parse(&ok.as_bytes()[..n]).is_none());
    }
    for extra in [
        "Transfer-Encoding: chunked",
        "Content-Length: 0",
        "Location: /x",
        "Content-Encoding: gzip",
        "Content-Type: text/html",
    ] {
        let malformed = ok.replace("200 OK", &format!("200 OK\r\n{extra}"));
        assert_eq!(parse(malformed.as_bytes()), None);
    }
    let prefix =
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n";
    for i in 1..body.len() {
        let chunked = format!(
            "{prefix}{i:x}\r\n{}\r\n{:x}\r\n{}\r\n0\r\n\r\n",
            &body[..i],
            body.len() - i,
            &body[i..]
        );
        assert_eq!(parse(chunked.as_bytes()), Some(Outcome::NoRuns));
    }
    for extra in [
        "0\r\n",
        "0\r\n\r\njunk",
        "1\r\na",
        "ffffffff\r\n",
        "broken\r\n",
    ] {
        assert_eq!(parse(format!("{prefix}{extra}").as_bytes()), None);
    }
    assert_eq!(
        parse(b"HTTP/1.1 302 Found\r\nLocation: https://example.invalid\r\n\r\n"),
        Some(Outcome::Unavailable)
    );
    assert_eq!(
        parse(b"HTTP/1.1 401 Unauthorized\r\n\r\n"),
        Some(Outcome::Refused)
    );
}

#[test]
fn address_and_header_exclusions_are_enforced() {
    for addr in [
        "127.0.0.1",
        "10.1.2.3",
        "100.64.1.1",
        "169.254.169.254",
        "192.168.2.1",
        "192.0.2.1",
        "198.19.1.1",
        "255.255.255.255",
        "::1",
        "::ffff:127.0.0.1",
        "fd00::1",
        "fe80::1",
        "2001:db8::1",
        "2002::1",
        "3fff::1",
    ] {
        assert!(!allowed(addr.parse().unwrap()));
    }
    for addr in ["1.1.1.1", "2606:4700::1"] {
        assert!(allowed(addr.parse().unwrap()));
    }
    for input in ["", "a\r\nX-Test: input", "a b", "\t", "👋"] {
        assert!(!token(input.as_bytes()));
    }
    assert!(!token(&[b'a'; 4097]));
}

#[tokio::test]
async fn fixed_destination_only_one_header_and_no_response_escapes() {
    let repo = Repository::new("fixture", "checks").unwrap();
    let (mut client, mut server) = duplex(64);
    let fake = async move {
        let mut buf = Zeroizing::new([0; 1024]);
        let mut used = 0;
        while !buf[..used].ends_with(b"\r\n\r\n") {
            let n = server.read(&mut buf[used..]).await.unwrap();
            assert!(n > 0);
            used += n;
        }
        let wire = std::str::from_utf8(&buf[..used]).unwrap();
        assert!(wire.starts_with(
            "GET /repos/fixture/checks/actions/runs?per_page=1 HTTP/1.1\r\nHost: api.github.com\r\n"
        ));
        assert!(wire.ends_with("Authorization: Bearer synthetic-value\r\n\r\n"));
        assert!(wire.matches("synthetic-value").count() == 1);
        let reflected =
            response(r#"{"workflow_runs":[{"status":"in_progress","title":"synthetic-value"}]}"#)
                .replace("200 OK", "200 OK\r\nX-Reflected: synthetic-value");
        for part in reflected.as_bytes().chunks(3) {
            server.write_all(part).await.unwrap();
        }
        server.shutdown().await.unwrap();
    };
    let mut started = false;
    let (received, ()) = tokio::join!(
        exchange(
            &mut client,
            &repo,
            b"synthetic-value",
            || true,
            &mut started
        ),
        fake
    );
    assert!(started);
    assert_eq!(received, Outcome::Running);
}

#[tokio::test]
async fn reject_before_writing_and_stop_at_the_cap() {
    let repo = Repository::new("fixture", "checks").unwrap();
    let mut started = false;
    let (mut client, mut server) = duplex(1024);
    assert_eq!(
        exchange(&mut client, &repo, b"fake\ninput", || true, &mut started).await,
        Outcome::Refused
    );
    assert!(!started);
    drop(client);
    assert_eq!(server.read(&mut [0; 1]).await.unwrap(), 0);
    let (mut client, mut server) = duplex(MAX_RESPONSE + 1);
    server.write_all(&vec![0; MAX_RESPONSE + 1]).await.unwrap();
    assert_eq!(
        exchange(&mut client, &repo, b"fake", || true, &mut started).await,
        Outcome::Uncertain
    );
}

#[tokio::test]
async fn a_blocked_write_checks_expiry_again_before_resuming() {
    use std::cell::Cell;
    let repo = Repository::new("fixture", "checks").unwrap();
    for prefill in [true, false] {
        let (mut client, mut server) = duplex(1);
        if prefill {
            client.write_all(b"x").await.unwrap();
        }
        let active = Cell::new(true);
        let mut started = false;
        {
            let send = exchange(
                &mut client,
                &repo,
                b"synthetic",
                || active.get(),
                &mut started,
            );
            tokio::pin!(send);
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            assert!(send.as_mut().poll(&mut cx).is_pending());
            active.set(false);
            let first = server.read_u8().await.unwrap();
            assert_eq!(first, if prefill { b'x' } else { b'G' });
            assert_eq!(send.await, Outcome::Uncertain);
        }
        drop(client);
        assert_eq!(server.read(&mut [0; 1]).await.unwrap(), 0);
    }
}

#[tokio::test]
async fn interruptions_stop_even_within_a_single_write_and_after_the_response() {
    use std::cell::Cell;
    let repo = Repository::new("fixture", "checks").unwrap();
    let complete = response(r#"{"workflow_runs":[]}"#);
    let value = b"synthetic-value";
    let prefix = "GET /repos/fixture/checks/actions/runs?per_page=1 HTTP/1.1\r\nHost: api.github.com\r\nUser-Agent: Quip\r\nAccept: application/vnd.github+json\r\nAccept-Encoding: identity\r\nConnection: close\r\nAuthorization: Bearer ";
    let full = [prefix.as_bytes(), value, b"\r\n\r\n"].concat();
    // Each tuple specifies stream capacity, the check that loses
    // authority, and the number of bytes already on the wire.
    for (capacity, stop, expected) in [
        (1024, 0, 0),
        (8, 1, 8),
        (1024, 1, prefix.len()),
        (prefix.len() + 3, 2, prefix.len() + 3),
        (1024, 2, prefix.len() + value.len()),
        (1024, 3, full.len()),
        (1024, 4, full.len()),
        (1024, 5, full.len()),
        (1024, 6, full.len()),
    ] {
        let (mut client, mut server) = duplex(capacity);
        if stop >= 4 {
            server.write_all(complete.as_bytes()).await.unwrap();
            server.shutdown().await.unwrap();
        }
        let calls = Cell::new(0);
        let active = || {
            let n = calls.get();
            calls.set(n + 1);
            n < stop
        };
        let mut started = false;
        let outcome = tokio::time::timeout(
            Duration::from_secs(1),
            exchange(&mut client, &repo, value, active, &mut started),
        )
        .await
        .unwrap();
        assert_eq!(
            outcome,
            if expected == 0 {
                Outcome::Refused
            } else {
                Outcome::Uncertain
            }
        );
        assert_eq!(started, expected != 0);
        assert_eq!(calls.get(), stop + 1);
        drop(client);
        let mut received = Vec::new();
        server.read_to_end(&mut received).await.unwrap();
        assert_eq!(received, &full[..expected]);
    }
}

#[tokio::test]
async fn clean_eof_with_incomplete_data_cannot_confirm_the_result() {
    let repo = Repository::new("fixture", "checks").unwrap();
    for reply in [
        "",
        "HTTP/1.1 403 Forbidden\r\nContent-Length: 3\r\n\r\n{}",
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n",
    ] {
        let (mut client, mut server) = duplex(1024);
        server.write_all(reply.as_bytes()).await.unwrap();
        server.shutdown().await.unwrap();
        let mut started = false;
        let outcome = exchange(&mut client, &repo, b"synthetic", || true, &mut started).await;
        assert!(started);
        assert_eq!(outcome, Outcome::Uncertain);
    }
}
