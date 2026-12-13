use quip_test_support::http::{
    Body, Exchange, FakeHttp, Framing, Limits, Reply, WireFault, refused_endpoint, url_address,
};
use serde_json::json;
use std::{
    io::ErrorKind,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::Notify,
};

/// How the server ended the connection, as a raw client saw it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum End {
    /// A clean close (FIN).
    Eof,
    /// An abortive close (RST).
    Reset,
    /// Still open after the idle wait.
    Open,
}

pub(crate) async fn read_response(stream: &mut TcpStream, idle: Duration) -> (Vec<u8>, End) {
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        match tokio::time::timeout(idle, stream.read(&mut buffer)).await {
            Err(_) => return (bytes, End::Open),
            Ok(Ok(0)) => return (bytes, End::Eof),
            Ok(Ok(read)) => bytes.extend_from_slice(&buffer[..read]),
            Ok(Err(error)) if error.kind() == ErrorKind::ConnectionReset => {
                return (bytes, End::Reset);
            }
            Ok(Err(error)) => panic!("unexpected read error: {error}"),
        }
    }
}

fn post(path: &str, body: &[u8]) -> Vec<u8> {
    [
        format!(
            "POST {path} HTTP/1.1\r\nHost: fixture\r\ncontent-type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .as_bytes(),
        body,
    ]
    .concat()
}

pub(crate) async fn send(address: SocketAddr, request: &[u8]) -> TcpStream {
    let mut stream = TcpStream::connect(address).await.unwrap();
    stream.write_all(request).await.unwrap();
    stream
}

pub(crate) async fn roundtrip(address: SocketAddr, request: &[u8]) -> (Vec<u8>, End) {
    let mut stream = send(address, request).await;
    read_response(&mut stream, Duration::from_secs(5)).await
}

/// Splits a response into its head and body.
pub(crate) fn split(response: &[u8]) -> (String, Vec<u8>) {
    let end = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("complete response head")
        + 4;
    (
        String::from_utf8(response[..end].to_vec()).unwrap(),
        response[end..].to_vec(),
    )
}

/// Decodes a chunked body, returning the payload and whether the final chunk
/// arrived.
pub(crate) fn dechunk(mut body: &[u8]) -> (Vec<u8>, bool) {
    let mut payload = Vec::new();
    while let Some(line) = body.windows(2).position(|window| window == b"\r\n") {
        let size = usize::from_str_radix(std::str::from_utf8(&body[..line]).unwrap(), 16).unwrap();
        if size == 0 {
            assert_eq!(&body[line..], b"\r\n\r\n");
            return (payload, true);
        }
        payload.extend_from_slice(&body[line + 2..line + 2 + size]);
        assert_eq!(&body[line + 2 + size..line + 4 + size], b"\r\n");
        body = &body[line + 4 + size..];
    }
    assert!(body.is_empty(), "partial chunk: {body:?}");
    (payload, false)
}

fn events() -> Vec<String> {
    vec!["data: one\n\n".into(), "data: two\n\n".into()]
}

#[tokio::test]
async fn replies_use_their_framing_and_requests_match_by_path() {
    let server = FakeHttp::start(vec![
        Exchange::post("/json", Reply::json(201, json!({"a": 1}))),
        Exchange::post("/sse", Reply::sse(events())),
        Exchange::path(
            "/chunked-json",
            Reply::json(200, json!([1])).with_framing(Framing::Chunked),
        ),
        Exchange::any(
            Reply::new(200, Body::Raw(b"raw".to_vec()))
                .with_header("Content-Type", "text/plain")
                .with_header("X-Fixture", "yes"),
        ),
    ])
    .await;
    let address = server.address();
    assert_eq!(server.url("/v1"), format!("http://{address}/v1"));

    // The event stream is scripted second but requested first.
    let (response, end) = roundtrip(address, &post("/sse?key=value", b"{\"n\":2}")).await;
    assert_eq!(end, End::Eof);
    let (head, body) = split(&response);
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert!(
        head.contains("Content-Type: text/event-stream\r\n"),
        "{head}"
    );
    assert!(head.contains("Transfer-Encoding: chunked\r\n"), "{head}");
    assert_eq!(
        dechunk(&body),
        (b"data: one\n\ndata: two\n\n".to_vec(), true)
    );
    // Each event is its own chunk.
    assert!(body.starts_with(b"b\r\ndata: one\n\n\r\nb\r\n"), "{body:?}");

    let (response, end) = roundtrip(address, &post("/json", b"{\"n\":1}")).await;
    assert_eq!(end, End::Eof);
    let (head, body) = split(&response);
    assert!(head.starts_with("HTTP/1.1 201 Created\r\n"), "{head}");
    assert!(
        head.contains("Content-Type: application/json\r\n"),
        "{head}"
    );
    assert!(head.contains("Content-Length: 7\r\n"), "{head}");
    assert_eq!(body, br#"{"a":1}"#);

    let (response, _) = roundtrip(address, &post("/chunked-json", b"")).await;
    let (head, body) = split(&response);
    assert!(head.contains("Transfer-Encoding: chunked\r\n"), "{head}");
    assert_eq!(dechunk(&body), (b"[1]".to_vec(), true));

    let (response, _) = roundtrip(address, &post("/anything", b"")).await;
    let (head, body) = split(&response);
    assert!(head.contains("Content-Type: text/plain\r\n"), "{head}");
    assert!(!head.contains("octet-stream"), "{head}");
    assert!(head.contains("X-Fixture: yes\r\n"), "{head}");
    assert_eq!(body, b"raw");

    let requests = server.finish().await;
    let targets: Vec<&str> = requests.iter().map(|r| r.target.as_str()).collect();
    assert_eq!(
        targets,
        ["/sse?key=value", "/json", "/chunked-json", "/anything"]
    );
    assert_eq!(requests[0].path(), "/sse");
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].header("Content-Type"), Some("application/json"));
    assert_eq!(requests[0].json(), json!({"n": 2}));
    assert_eq!(requests[1].text(), r#"{"n":1}"#);
}

#[tokio::test]
async fn chunked_request_bodies_are_decoded() {
    let server =
        FakeHttp::start(vec![Exchange::post("/upload", Reply::json(200, json!({})))]).await;
    let request = b"POST /upload HTTP/1.1\r\nHost: fixture\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nquip\r\n6;ext=1\r\n-fixed\r\n0\r\n\r\n";
    let (_, end) = roundtrip(server.address(), request).await;
    assert_eq!(end, End::Eof);
    assert_eq!(server.finish().await[0].body, b"quip-fixed");
}

#[tokio::test]
async fn truncation_ends_with_fin_and_a_reset_ends_with_rst() {
    let event = "data: hello\n\n".to_owned();
    let server = FakeHttp::start(vec![
        Exchange::post(
            "/truncate",
            Reply::sse(vec![event.clone()]).with_fault(WireFault::TruncateAfter(5)),
        ),
        Exchange::post(
            "/truncate-length",
            Reply::json(200, json!({"long": "value"})).with_fault(WireFault::TruncateAfter(3)),
        ),
        Exchange::post(
            "/reset",
            Reply::sse(vec![event.clone()]).with_fault(WireFault::ResetAfter(5)),
        ),
    ])
    .await;
    let address = server.address();

    let (response, end) = roundtrip(address, &post("/truncate", b"")).await;
    assert_eq!(end, End::Eof);
    let (_, body) = split(&response);
    assert_eq!(body, b"5\r\ndata:\r\n");
    assert_eq!(dechunk(&body), (b"data:".to_vec(), false));

    let (response, end) = roundtrip(address, &post("/truncate-length", b"")).await;
    assert_eq!(end, End::Eof);
    let (head, body) = split(&response);
    assert!(head.contains("Content-Length: 16\r\n"), "{head}");
    assert_eq!(body, br#"{"l"#);

    let (response, end) = roundtrip(address, &post("/reset", b"")).await;
    assert_eq!(end, End::Reset);
    // The reset may overtake bytes the client had not read yet.
    let mut expected = response.clone();
    if let Some(head_end) = response.windows(4).position(|w| w == b"\r\n\r\n") {
        expected.truncate(head_end + 4);
        expected.extend_from_slice(b"5\r\ndata:\r\n");
    }
    assert!(expected.starts_with(&response), "{response:?}");

    server.finish().await;
}

#[tokio::test]
async fn held_replies_wait_for_release_and_hold_open_never_completes() {
    let release = Arc::new(Notify::new());
    let server = FakeHttp::start(vec![
        Exchange::post(
            "/held",
            Reply::json(200, json!({"released": true}))
                .with_fault(WireFault::HoldBeforeReply(release.clone())),
        ),
        Exchange::post(
            "/open",
            Reply::sse(events()).with_fault(WireFault::HoldOpen),
        ),
        Exchange::post(
            "/open-length",
            Reply::json(200, json!(1)).with_fault(WireFault::HoldOpen),
        ),
    ])
    .await;
    let address = server.address();

    let mut held = send(address, &post("/held", b"{}")).await;
    assert_eq!(server.wait_for_request(1).await.path(), "/held");
    let (bytes, end) = read_response(&mut held, Duration::from_millis(200)).await;
    assert_eq!((bytes.len(), end), (0, End::Open));
    release.notify_one();
    let (response, end) = read_response(&mut held, Duration::from_secs(5)).await;
    assert_eq!(end, End::Eof);
    assert_eq!(split(&response).1, br#"{"released":true}"#);

    let mut open = send(address, &post("/open", b"")).await;
    let (response, end) = read_response(&mut open, Duration::from_millis(200)).await;
    assert_eq!(end, End::Open);
    assert_eq!(
        dechunk(&split(&response).1),
        (b"data: one\n\ndata: two\n\n".to_vec(), false)
    );
    drop(open);

    let mut open = send(address, &post("/open-length", b"")).await;
    let (response, end) = read_response(&mut open, Duration::from_millis(200)).await;
    assert_eq!(end, End::Open);
    let (head, body) = split(&response);
    assert!(head.contains("Content-Length: 2\r\n"), "{head}");
    assert_eq!(body, b"1");
    drop(open);

    // Held connections do not keep finish waiting.
    assert_eq!(server.finish().await.len(), 3);
}

#[tokio::test]
async fn close_before_headers_sends_nothing_and_a_delay_is_observed() {
    let delay = Duration::from_millis(150);
    let server = FakeHttp::start(vec![
        Exchange::post(
            "/close",
            Reply::json(200, json!({})).with_fault(WireFault::CloseBeforeHeaders),
        ),
        Exchange::post(
            "/slow",
            Reply::json(200, json!({})).with_fault(WireFault::Delay(delay)),
        ),
    ])
    .await;
    let (response, end) = roundtrip(server.address(), &post("/close", b"")).await;
    assert_eq!((response.len(), end), (0, End::Eof));
    let started = Instant::now();
    let (response, end) = roundtrip(server.address(), &post("/slow", b"")).await;
    assert!(started.elapsed() >= delay);
    assert_eq!(end, End::Eof);
    assert_eq!(split(&response).1, b"{}");
    server.finish().await;
}

#[tokio::test]
async fn a_schedule_paces_pieces_and_every_reply_records_its_timing() {
    let events: Vec<String> = ["a", "b", "c", "d"]
        .iter()
        .map(|name| format!("data: {name}\n\n"))
        .collect();
    let ms = Duration::from_millis;
    let server = FakeHttp::start(vec![
        Exchange::post(
            "/paced",
            Reply::sse(events)
                .with_schedule(vec![ms(60), ms(60), ms(120)])
                .with_tag(7),
        ),
        Exchange::post("/plain", Reply::json(201, json!({"ok": true}))),
        Exchange::post(
            "/cut",
            Reply::sse(vec!["data: long\n\n".into()]).with_fault(WireFault::TruncateAfter(3)),
        ),
        Exchange::post(
            "/closed",
            Reply::json(200, json!({})).with_fault(WireFault::CloseBeforeHeaders),
        ),
    ])
    .await;
    let address = server.address();
    let before = Instant::now();
    let (response, _) = roundtrip(address, &post("/paced", b"{\"n\":1}")).await;
    assert_eq!(
        dechunk(&split(&response).1),
        (
            b"data: a\n\ndata: b\n\ndata: c\n\ndata: d\n\n".to_vec(),
            true
        )
    );
    roundtrip(address, &post("/plain", b"12345")).await;
    roundtrip(address, &post("/cut", b"")).await;
    roundtrip(address, &post("/closed", b"")).await;

    let timings = server.wait_for_replies(4).await;
    let requests: Vec<usize> = timings.iter().map(|timing| timing.request).collect();
    assert_eq!(requests, [0, 1, 2, 3]);

    let paced = &timings[0];
    assert_eq!((paced.tag, paced.status), (Some(7), 200));
    assert_eq!(paced.request_body_bytes, 7);
    let headers = paced.headers_sent.expect("headers were sent");
    assert!(before <= paced.request_started, "{paced:?}");
    assert!(paced.request_started <= paced.received, "{paced:?}");
    assert!(paced.received <= headers, "{paced:?}");
    assert_eq!(paced.pieces.len(), 4);
    // Offsets are deadlines from the headers, not gaps between pieces; the
    // piece past the schedule follows at once.
    assert!(paced.pieces[0] >= headers + ms(60), "{paced:?}");
    assert!(paced.pieces[1] >= headers + ms(60), "{paced:?}");
    assert!(paced.pieces[1] - paced.pieces[0] < ms(60), "{paced:?}");
    assert!(paced.pieces[2] >= headers + ms(120), "{paced:?}");
    assert!(paced.pieces.windows(2).all(|pair| pair[0] <= pair[1]));
    assert_eq!(paced.body_bytes_written, 36);
    assert!(paced.completed.expect("completed") >= paced.pieces[3]);

    let plain = &timings[1];
    assert_eq!((plain.tag, plain.status), (None, 201));
    assert_eq!(plain.request_body_bytes, 5);
    assert_eq!((plain.pieces.len(), plain.body_bytes_written), (1, 11));
    assert!(plain.completed.is_some());

    let cut = &timings[2];
    assert_eq!((cut.pieces.len(), cut.body_bytes_written), (1, 3));
    assert_eq!(cut.completed, None);

    let closed = &timings[3];
    assert_eq!((closed.headers_sent, closed.completed), (None, None));
    assert!(closed.pieces.is_empty());
    let (requests, finished) = server.try_finish_timed().await.unwrap();
    assert_eq!(requests.len(), 4);
    assert_eq!(finished, timings);
}

#[tokio::test]
async fn a_reply_whose_client_leaves_publishes_its_timing_unfinished() {
    let ms = Duration::from_millis;
    let events: Vec<String> = (0..6).map(|n| format!("data: {n}\n\n")).collect();
    let schedule = (0..6).map(|n| ms(80 * n)).collect();
    let server = FakeHttp::start(vec![Exchange::post(
        "/stream",
        Reply::sse(events).with_schedule(schedule),
    )])
    .await;
    let mut stream = send(server.address(), &post("/stream", b"")).await;
    let mut first = [0; 64];
    let read = stream.read(&mut first).await.unwrap();
    assert!(read > 0);
    drop(stream);
    let timings = server.wait_for_replies(1).await;
    assert!(timings[0].headers_sent.is_some());
    assert!(timings[0].pieces.len() < 6, "{:?}", timings[0]);
    assert_eq!(timings[0].completed, None);
    server.finish().await;
}

#[tokio::test]
async fn unexpected_and_oversized_requests_are_refused_and_fail_finish() {
    let server = FakeHttp::start_with_limits(
        vec![Exchange::post("/expected", Reply::json(200, json!("ok")))],
        Limits {
            max_header_bytes: 256,
            max_body_bytes: 8,
        },
    )
    .await;
    let address = server.address();

    let (response, _) = roundtrip(address, &post("/other", b"")).await;
    let (head, body) = split(&response);
    assert!(head.starts_with("HTTP/1.1 500 "), "{head}");
    assert!(
        String::from_utf8_lossy(&body).contains("no scripted reply for POST /other"),
        "{body:?}"
    );

    let (response, _) = roundtrip(address, &post("/expected", b"123456789")).await;
    assert!(split(&response).0.starts_with("HTTP/1.1 413 "));

    let long = format!(
        "GET /expected HTTP/1.1\r\nX-Long: {}\r\n\r\n",
        "x".repeat(300)
    );
    let (response, _) = roundtrip(address, long.as_bytes()).await;
    assert!(split(&response).0.starts_with("HTTP/1.1 431 "));

    // The refused request did not use the exchange.
    let (response, _) = roundtrip(address, &post("/expected", b"12345678")).await;
    assert_eq!(split(&response).1, br#""ok""#);

    let error = server.try_finish().await.unwrap_err();
    for expected in [
        "no scripted reply for POST /other",
        "POST /expected body exceeds 8 bytes",
        "request headers exceed 256 bytes",
        "requests received: [POST /other, POST /expected]",
    ] {
        assert!(
            error.contains(expected),
            "{expected:?} missing from {error}"
        );
    }
}

#[tokio::test]
async fn a_responder_computes_each_reply_and_its_failures_fail_finish() {
    let server = FakeHttp::respond_with(|request| match request.path() {
        "/echo" => Ok(Reply::json(
            200,
            json!({"method": request.method, "body": request.text()}),
        )
        .with_header("X-Seen", request.header("x-sent").unwrap_or("none"))),
        "/refuse" => Err("the fake refused this request".into()),
        _ => panic!("no route for {}", request.target),
    })
    .await;
    let address = server.address();

    let (response, end) = roundtrip(address, &post("/echo", b"first")).await;
    assert_eq!(end, End::Eof);
    let (head, body) = split(&response);
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert!(head.contains("X-Seen: none\r\n"), "{head}");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
        json!({"method": "POST", "body": "first"})
    );
    let (response, _) = roundtrip(
        address,
        b"GET /echo HTTP/1.1\r\nx-sent: yes\r\nContent-Length: 0\r\n\r\n",
    )
    .await;
    let (head, body) = split(&response);
    assert!(head.contains("X-Seen: yes\r\n"), "{head}");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
        json!({"method": "GET", "body": ""})
    );

    // A finished responder server with no problems returns every request.
    let clean = FakeHttp::respond_with(|_| Ok(Reply::json(202, json!(null)))).await;
    let (response, _) = roundtrip(clean.address(), &post("/any", b"")).await;
    assert!(split(&response).0.starts_with("HTTP/1.1 202 Accepted\r\n"));
    assert_eq!(clean.finish().await.len(), 1);

    let (response, _) = roundtrip(address, &post("/refuse", b"")).await;
    let (head, body) = split(&response);
    assert!(head.starts_with("HTTP/1.1 400 "), "{head}");
    assert!(
        String::from_utf8_lossy(&body).contains("the fake refused this request"),
        "{body:?}"
    );
    let (response, _) = roundtrip(address, &post("/missing", b"")).await;
    let (head, body) = split(&response);
    assert!(head.starts_with("HTTP/1.1 500 "), "{head}");
    assert!(
        String::from_utf8_lossy(&body).contains("no route for /missing"),
        "{body:?}"
    );

    let error = server.try_finish().await.unwrap_err();
    for expected in [
        "POST /refuse: the fake refused this request",
        "POST /missing: the responder panicked: no route for /missing",
        "requests received: [POST /echo, GET /echo, POST /refuse, POST /missing]",
    ] {
        assert!(
            error.contains(expected),
            "{expected:?} missing from {error}"
        );
    }
}

#[tokio::test]
async fn finish_reports_exchanges_that_were_never_requested() {
    let server = FakeHttp::start(vec![
        Exchange::post("/used", Reply::json(200, json!(null))),
        Exchange::post("/unused", Reply::json(200, json!(null))),
    ])
    .await;
    roundtrip(server.address(), &post("/used", b"")).await;
    let error = server
        .try_finish_within(Duration::from_millis(50))
        .await
        .unwrap_err();
    assert!(
        error.contains("1 scripted exchange(s) were never requested: POST /unused"),
        "{error}"
    );
}

#[tokio::test]
async fn a_refused_endpoint_refuses_until_a_server_takes_its_port() {
    for attempt in 0.. {
        let endpoint = refused_endpoint();
        assert!(endpoint.ends_with("/v1/chat/completions"), "{endpoint}");
        let address = url_address(&endpoint);
        match TcpStream::connect(address).await {
            // A listener can take the released port and close it during
            // connect. A reset proves nothing about refusal. Try another
            // port, still requiring a refusal and a successful round trip.
            Err(error) if error.kind() == ErrorKind::ConnectionReset && attempt < 3 => continue,
            Err(error) => assert_eq!(error.kind(), ErrorKind::ConnectionRefused),
            // A parallel test or another process bound the released port
            // before the probe; try a new one.
            Ok(_) if attempt < 3 => continue,
            Ok(stream) => panic!("{address} accepted a connection: {stream:?}"),
        }
        let server = match FakeHttp::start_on(
            address,
            vec![Exchange::any(Reply::json(200, json!("back")))],
        )
        .await
        {
            Ok(server) => server,
            // Another process took the released port; try a new one.
            Err(error) if error.kind() == ErrorKind::AddrInUse && attempt < 3 => continue,
            Err(error) => panic!("{error}"),
        };
        let (response, _) = roundtrip(address, &post("/v1/chat/completions", b"")).await;
        assert_eq!(split(&response).1, br#""back""#);
        server.finish().await;
        break;
    }
}

#[tokio::test]
async fn receive_leaves_the_socket_available_for_a_custom_reply() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut client = send(listener.local_addr().unwrap(), &post("/some?query", b"{}")).await;
    let (mut socket, _) = listener.accept().await.unwrap();
    let request = quip_test_support::http::receive(&mut socket).await;
    assert_eq!(request.method, "POST");
    assert_eq!(request.target, "/some?query");
    assert_eq!(request.header("Host"), Some("fixture"));
    assert_eq!(request.json(), json!({}));
    socket.write_all(b"ok").await.unwrap();
    socket.shutdown().await.unwrap();
    assert_eq!(
        read_response(&mut client, Duration::from_secs(1)).await,
        (b"ok".to_vec(), End::Eof)
    );
}

#[tokio::test]
#[should_panic(expected = "exceed")]
async fn receive_rejects_an_oversized_declaration_before_reading_the_body() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _client = send(
        listener.local_addr().unwrap(),
        b"POST / HTTP/1.1\r\nContent-Length: 16777217\r\n\r\n",
    )
    .await;
    let (mut socket, _) = listener.accept().await.unwrap();
    quip_test_support::http::receive(&mut socket).await;
}
