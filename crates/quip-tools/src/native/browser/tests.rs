use super::*;
use crate::{ArtifactSink, ObserverFuture, ProcessObserver, ToolLimits};
use quip_types::{BlobRef, ContentBlock, ProcessIdentity};
use rustix::{
    io::Errno,
    process::{Pid, test_kill_process},
};
use std::{
    fs,
    io::{Cursor, Read, Write},
    sync::{Arc, Mutex},
};

#[derive(Default)]
struct Artifacts(Mutex<Vec<u8>>);

impl ArtifactSink for Artifacts {
    fn store(
        &self,
        media_type: &str,
        reader: &mut dyn Read,
        limit: u64,
    ) -> Result<BlobRef, ToolError> {
        let mut bytes = self.0.lock().unwrap();
        bytes.clear();
        reader.take(limit + 1).read_to_end(&mut bytes)?;
        assert!(bytes.len() as u64 <= limit);
        Ok(BlobRef {
            sha256: "00".repeat(32),
            byte_length: bytes.len() as u64,
            media_type: media_type.into(),
        })
    }

    fn open(&self, _: &BlobRef) -> Result<Box<dyn Read + Send>, ToolError> {
        Ok(Box::new(Cursor::new(self.0.lock().unwrap().clone())))
    }
}

struct NoopObserver;

impl ProcessObserver for NoopObserver {
    fn spawned(&self, _: ProcessIdentity) -> ObserverFuture<'_> {
        Box::pin(async { Ok(()) })
    }
}

fn fixture() -> (TempDir, PathBuf, ToolContext) {
    let directory = tempfile::tempdir().unwrap();
    let child = directory.path().join("lightpanda-fixture");
    let listed = json!({"jsonrpc":"2.0","id":2,"result":{"tools": LIGHTPANDA_TOOLS.iter()
        .map(|name| json!({"name":name,"description":"fixture schema","inputSchema":{"type":"object"}}))
        .collect::<Vec<_>>()}});
    let script = format!(
        r#"#!/bin/sh
set -eu
[ "$#" -eq 7 ]
[ "$1" = mcp ]
[ "$2" = --tools ]
[ "$3" = '{}' ]
[ "$4" = --v8-max-heap-mb ] && [ "$5" = 512 ]
[ "$6" = --http-max-response-size ] && [ "$7" = 33554432 ]
[ "$QUIP_TOOL_PROCESS" = 1 ]
[ "$LIGHTPANDA_DISABLE_TELEMETRY" = true ]
[ "$LIGHTPANDA_DISABLE_CORE_DUMP" = 1 ]
[ -z "${{KEENABLE_API_KEY+x}}${{BRAVE_API_KEY+x}}${{LP_BROWSER_FIXTURE_SECRET+x}}" ]
[ "$HOME" = "$TMPDIR" ]
printf '%s\n' "$$" > "$HOME/browser.pid"
read -r init
case "$init" in *'"method":"initialize"'*) ;; *) exit 71 ;; esac
printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":"2024-11-05","serverInfo":{{"name":"lightpanda"}},"capabilities":{{"tools":{{}}}}}}}}'
read -r initialized
case "$initialized" in *'"method":"notifications/initialized"'*) ;; *) exit 72 ;; esac
read -r discovery
case "$discovery" in *'"method":"tools/list"'*) ;; *) exit 73 ;; esac
printf '%s\n' '{}'
while IFS= read -r request; do
    id=${{request#*'"id":'}}
    id=${{id%%,*}}
    case "$request" in *'"name":"search"'*) ;; *) exit 74 ;; esac
    case "$request" in
        *'"slow":true'*) : > "$HOME/request.started"; /bin/sleep 10 ;;
        *'"error":true'*) printf '{{"jsonrpc":"2.0","id":%s,"error":{{"code":-32602,"message":"ignored diagnostics"}}}}\n' "$id" ;;
        *) printf '{{"jsonrpc":"2.0","id":%s,"result":{{"content":[{{"type":"text","text":"a result"}}],"_meta":{{"io.lightpanda/searchEngine":"keenable"}}}}}}\n' "$id" ;;
    esac
done
"#,
        LIGHTPANDA_TOOLS.join(","),
        listed
    );
    write_script(&child, &script);
    let context = ToolContext {
        cwd: directory.path().to_owned(),
        shell: "/bin/sh".into(),
        exec_helper: "/bin/false".into(),
        environment: Vec::new(),
        limits: ToolLimits::default(),
        artifacts: Arc::new(Artifacts::default()),
        process_observer: Arc::new(NoopObserver),
        jobs: None,
    };
    (directory, child, context)
}

/// Writes an executable script through a child `sh`, so this process never
/// holds it open for writing. A descriptor opened here would be copied into
/// any process another test thread is starting at that moment, and Linux
/// refuses to execute a file that is open for writing anywhere ("Text file
/// busy").
fn write_script(path: &Path, script: &str) {
    let mut writer = quip_types::spawning::exclusive(|| {
        Command::new("/bin/sh")
            .args(["-c", "cat > \"$1\" && chmod 700 \"$1\"", "sh"])
            .arg(path)
            .stdin(Stdio::piped())
            .spawn()
    })
    .unwrap();
    writer
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    assert!(writer.wait().unwrap().success());
}

#[tokio::test]
async fn browser_sessions_discover_the_tools_and_own_distinct_profiles() {
    let (_directory, executable, context) = fixture();
    let cancellation = Cancellation::new();
    let mut browser = LightpandaSession::new(&executable).unwrap();
    let definitions = browser.definitions(&cancellation).await.unwrap();
    assert_eq!(definitions.len(), LIGHTPANDA_TOOLS.len());
    assert_eq!(definitions[0].name, "mcp__lightpanda__search");
    assert_eq!(definitions[0].parameters, json!({"type":"object"}));
    let first_profile = browser
        .connection
        .as_ref()
        .unwrap()
        ._profile
        .path()
        .to_owned();
    let pid = fs::read_to_string(first_profile.join("browser.pid")).unwrap();
    assert!(crate::is_tool_process(Some(pid.trim().parse().unwrap())));
    let mut isolated = LightpandaSession::new(&executable).unwrap();
    isolated.definitions(&cancellation).await.unwrap();
    assert_ne!(
        first_profile,
        isolated.connection.as_ref().unwrap()._profile.path()
    );
    let result = browser
        .call(
            "mcp__lightpanda__search",
            &json!({}),
            &context,
            &cancellation,
        )
        .await
        .unwrap();
    assert_eq!(result.content, [ContentBlock::text("a result")]);
    assert_eq!(result.structured_content["searchEngine"], "keenable");
    assert!(!result.is_error);
    assert!(browser.close_if_idle(Duration::ZERO));
    assert!(!first_profile.exists());
    let result = isolated
        .call(
            "mcp__lightpanda__search",
            &json!({}),
            &context,
            &cancellation,
        )
        .await
        .unwrap();
    assert!(!result.is_error);
}

#[tokio::test]
async fn cancelling_an_inflight_call_reaps_the_child_and_resets_state() {
    let (_directory, executable, context) = fixture();
    let cancellation = Cancellation::new();
    let mut browser = LightpandaSession::new(&executable).unwrap();
    browser.definitions(&cancellation).await.unwrap();
    let profile = browser
        .connection
        .as_ref()
        .unwrap()
        ._profile
        .path()
        .to_owned();
    let pid = fs::read_to_string(profile.join("browser.pid")).unwrap();
    let pid = Pid::from_raw(pid.trim().parse().unwrap()).unwrap();
    let slow = json!({"slow":true});
    let cancel = async {
        tokio::time::timeout(Duration::from_secs(2), async {
            while !profile.join("request.started").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        cancellation.cancel();
    };
    let (result, ()) = tokio::join!(
        browser.call("mcp__lightpanda__search", &slow, &context, &cancellation),
        cancel,
    );
    assert!(matches!(result, Err(BrowserError::Cancelled)));
    assert_eq!(test_kill_process(pid), Err(Errno::SRCH));
    assert!(!profile.exists());
    assert!(browser.connection.is_none());
    browser.definitions(&Cancellation::new()).await.unwrap();
    assert_ne!(
        profile,
        browser.connection.as_ref().unwrap()._profile.path()
    );
}

#[tokio::test]
async fn remote_errors_keep_the_current_browser_but_timeouts_close_it() {
    let (_directory, executable, context) = fixture();
    let cancellation = Cancellation::new();
    let mut browser = LightpandaSession::new(&executable).unwrap();
    let error = browser
        .call(
            "mcp__lightpanda__search",
            &json!({"error":true}),
            &context,
            &cancellation,
        )
        .await;
    assert!(
        matches!(error, Err(BrowserError::Remote(-32602))),
        "{error:?}"
    );
    assert!(browser.connection.is_some());
    browser.timeout = Duration::from_millis(50);
    let error = browser
        .call(
            "mcp__lightpanda__search",
            &json!({"slow":true}),
            &context,
            &cancellation,
        )
        .await;
    assert!(matches!(error, Err(BrowserError::Timeout)), "{error:?}");
    assert!(browser.connection.is_none());
}

#[test]
fn longer_results_keep_a_utf8_preview_and_the_complete_artifact() {
    let (_directory, _, mut context) = fixture();
    context.limits.max_inline_bytes = 129;
    let text = "é".repeat(1024);
    let result = call_output(
        CallResult {
            content: vec![CallContent::Text { text: text.clone() }],
            is_error: false,
            metadata: Value::Null,
        },
        &context,
    )
    .unwrap();
    assert_eq!(result.content[0], ContentBlock::text("é".repeat(64)));
    assert_eq!(result.structured_content["display_truncated"], true);
    let reference = result.full_output.unwrap();
    assert_eq!(reference.byte_length, text.len() as u64);
    let mut full = String::new();
    context
        .artifacts
        .open(&reference)
        .unwrap()
        .read_to_string(&mut full)
        .unwrap();
    assert_eq!(full, text);
}
