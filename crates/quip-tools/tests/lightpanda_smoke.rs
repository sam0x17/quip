#![cfg(feature = "native")]

mod common;

use common::{Fixture, text};
use quip_tools::{
    Cancellation, ToolContext,
    browser::{BrowserError, LIGHTPANDA_TOOL_PREFIX, LIGHTPANDA_TOOLS, LightpandaSession},
};
use serde_json::{Value, json};
use std::{collections::BTreeSet, io, path::PathBuf, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

const PAGE: &str = r#"<!doctype html><html><head><title>Quip browser fixture</title></head><body>
<h1>Quip browser fixture</h1><a href="/next">Fixture link</a>
<label for="name">Name</label><input id="name"><button id="apply">Apply</button>
<p id="result">Not applied</p><p id="key">No key</p><p id="scroll">Not scrolled</p>
<section id="long"></section><div style="height:3000px">Tall page</div>
<script>
const element = id => document.getElementById(id);
element('long').textContent = 'Long fixture line. '.repeat(1000);
element('apply').addEventListener('click', () => {
  element('result').textContent = 'APPLIED:' + element('name').value;
});
element('name').addEventListener('keydown', event => { element('key').textContent = event.key; });
window.addEventListener('scroll', () => {
  element('scroll').textContent = 'SCROLLED';
  element('scroll').setAttribute('data-ready', 'true');
});
setTimeout(async () => {
  const response = await fetch('/data');
  const { marker } = await response.json();
  const paragraph = document.createElement('p');
  paragraph.id = 'async';
  paragraph.textContent = marker;
  document.body.appendChild(paragraph);
}, 75);
</script></body></html>"#;

#[tokio::test]
#[ignore = "requires QUIP_TEST_LIGHTPANDA pointing to the pinned Lightpanda executable"]
async fn real_lightpanda_exposes_the_expected_tools_and_isolates_sessions() {
    let executable =
        PathBuf::from(std::env::var_os("QUIP_TEST_LIGHTPANDA").expect("set QUIP_TEST_LIGHTPANDA"));
    let fixture = Fixture::new();
    let context = &fixture.context;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let _ = timeout(Duration::from_secs(2), serve_fixture(stream)).await;
        }
    });
    let mut browser = LightpandaSession::new(&executable).unwrap();
    let definitions = browser.definitions(&Cancellation::new()).await.unwrap();
    let names: BTreeSet<_> = definitions.iter().map(|tool| tool.name.clone()).collect();
    let expected: BTreeSet<_> = LIGHTPANDA_TOOLS
        .iter()
        .map(|name| format!("{LIGHTPANDA_TOOL_PREFIX}{name}"))
        .collect();
    assert_eq!(names, expected);
    let search = definitions
        .iter()
        .find(|tool| tool.name.ends_with("__search"))
        .unwrap();
    assert_eq!(search.parameters["required"], json!(["query"]));

    assert!(
        browse(&mut browser, context, "goto", json!({"url": url}))
            .await
            .contains("200")
    );
    browse(
        &mut browser,
        context,
        "waitForSelector",
        json!({"selector":"#async","timeout":2000}),
    )
    .await;
    browse(
        &mut browser,
        context,
        "waitForState",
        json!({"state":"networkidle","timeout":2000}),
    )
    .await;
    let markdown = browse(
        &mut browser,
        context,
        "markdown",
        json!({"selector":"#async","maxBytes":1000}),
    )
    .await;
    assert!(markdown.contains("Fixture ready"));
    let links = browse(&mut browser, context, "links", json!({"limit":1})).await;
    assert_eq!(
        serde_json::from_str::<Value>(&links).unwrap()[0]["href"],
        format!("{url}next")
    );
    let tree = browse(&mut browser, context, "tree", json!({"maxBytes":2048})).await;
    assert!(tree.contains("Name") && tree.len() < 4096);
    let bounded = browse(
        &mut browser,
        context,
        "markdown",
        json!({"selector":"#long","maxBytes":512}),
    )
    .await;
    assert!(bounded.contains("truncated") && bounded.len() < 1024);
    let extracted = browse(
        &mut browser,
        context,
        "extract",
        json!({"schema":json!({"heading":"h1","ready":"#async"}).to_string()}),
    )
    .await;
    assert_eq!(
        serde_json::from_str::<Value>(&extracted).unwrap(),
        json!({"heading":"Quip browser fixture","ready":"Fixture ready"})
    );

    browse(
        &mut browser,
        context,
        "fill",
        json!({"selector":"#name","value":"Café 417"}),
    )
    .await;
    browse(
        &mut browser,
        context,
        "press",
        json!({"selector":"#name","key":"Escape"}),
    )
    .await;
    browse(&mut browser, context, "click", json!({"selector":"#apply"})).await;
    browse(&mut browser, context, "scroll", json!({"y":400})).await;
    browse(
        &mut browser,
        context,
        "waitForSelector",
        json!({"selector":"#scroll[data-ready]","timeout":2000}),
    )
    .await;
    let observed = browse(&mut browser, context, "evaluate", json!({"script": "({result:document.querySelector('#result').textContent,key:document.querySelector('#key').textContent,scroll:document.querySelector('#scroll').textContent})"})).await;
    assert_eq!(
        serde_json::from_str::<Value>(&observed).unwrap(),
        json!({"result":"APPLIED:Café 417","key":"Escape","scroll":"SCROLLED"})
    );

    let missing = browser
        .call(
            "mcp__lightpanda__waitForSelector",
            &json!({"selector":"#missing","timeout":50}),
            context,
            &Cancellation::new(),
        )
        .await;
    assert!(matches!(missing, Err(BrowserError::Remote(-32602))));
    assert_eq!(
        browse(&mut browser, context, "evaluate", json!({"script":"6 * 7"}))
            .await
            .trim(),
        "42"
    );

    let cookie = browse(
        &mut browser,
        context,
        "evaluate",
        json!({"script":"document.cookie = 'quip_fixture=first; Path=/'; document.cookie"}),
    )
    .await;
    assert!(cookie.contains("quip_fixture=first"));
    let mut other_chat = LightpandaSession::new(&executable).unwrap();
    assert_fresh_browser(&mut other_chat, context, &url).await;
    assert!(
        browse(
            &mut browser,
            context,
            "evaluate",
            json!({"script":"document.cookie"})
        )
        .await
        .contains("quip_fixture=first")
    );
    assert!(browser.close_if_idle(Duration::ZERO));
    assert!(!browser.close());
    assert_fresh_browser(&mut browser, context, &url).await;

    if std::env::var("QUIP_TEST_LIGHTPANDA_WEB").as_deref() == Ok("1") {
        let search = browser
            .call(
                "mcp__lightpanda__search",
                &json!({"query":"Lightpanda browser GitHub","timeout":20000}),
                context,
                &Cancellation::new(),
            )
            .await
            .unwrap();
        let matches = text(&search);
        assert!(!search.is_error, "search: {matches}");
        assert!(matches.contains("https://") && matches.to_lowercase().contains("lightpanda"));
        assert_eq!(search.structured_content["searchEngine"], "keenable");
    }
    server.abort();
}

async fn browse(
    browser: &mut LightpandaSession,
    context: &ToolContext,
    name: &str,
    args: Value,
) -> String {
    let result = browser
        .call(
            &format!("{LIGHTPANDA_TOOL_PREFIX}{name}"),
            &args,
            context,
            &Cancellation::new(),
        )
        .await
        .unwrap_or_else(|error| panic!("{name}: {error}"));
    let output = text(&result);
    assert!(!result.is_error, "{name}: {output}");
    output
}

async fn assert_fresh_browser(browser: &mut LightpandaSession, context: &ToolContext, url: &str) {
    browse(browser, context, "goto", json!({"url":url})).await;
    let cookie = browse(
        browser,
        context,
        "evaluate",
        json!({"script":"document.cookie || 'no cookie'"}),
    )
    .await;
    assert_eq!(cookie.trim(), "no cookie");
}

async fn serve_fixture(mut stream: TcpStream) -> io::Result<()> {
    let mut request = [0; 8192];
    let mut length = 0;
    while !request[..length].windows(4).any(|part| part == b"\r\n\r\n") {
        if length == request.len() {
            return Err(io::Error::other(
                "fixture request exceeded the header limit",
            ));
        }
        let read = stream.read(&mut request[length..]).await?;
        if read == 0 {
            return Ok(());
        }
        length += read;
    }
    let request = String::from_utf8_lossy(&request[..length]);
    let (status, media_type, body) = match request.split_whitespace().nth(1) {
        Some("/") => ("200 OK", "text/html; charset=utf-8", PAGE),
        Some("/data") => (
            "200 OK",
            "application/json",
            r#"{"marker":"Fixture ready"}"#,
        ),
        _ => ("404 Not Found", "text/plain", "Not found"),
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {media_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await
}
