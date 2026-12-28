//! Real stdio discovery and attachment handling, with local HTTP fixtures and
//! stub executables. No daemon, model weights or credentials required.
use image::{ImageFormat, RgbImage};
use quip_tools::{
    ArtifactSink, Cancellation, ObserverFuture, ProcessObserver, ToolContext, ToolError,
    ToolLimits,
    mcp::{McpEndpoint, McpSession},
};
use quip_types::{BlobRef, ContentBlock, JobId, ProcessIdentity, SessionId};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Cursor, Read},
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    time::timeout,
};

fn digest(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut output = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        write!(output, "{byte:02x}").unwrap();
    }
    output
}

struct Sink;
impl ArtifactSink for Sink {
    fn store(
        &self,
        media_type: &str,
        reader: &mut dyn Read,
        limit: u64,
    ) -> Result<BlobRef, ToolError> {
        let mut bytes = Vec::new();
        reader.take(limit + 1).read_to_end(&mut bytes)?;
        assert!(bytes.len() as u64 <= limit);
        Ok(BlobRef {
            sha256: digest(&bytes),
            byte_length: bytes.len() as u64,
            media_type: media_type.to_owned(),
        })
    }
    fn open(&self, _: &BlobRef) -> Result<Box<dyn Read + Send>, ToolError> {
        unreachable!()
    }
}
impl ProcessObserver for Sink {
    fn spawned(&self, _: ProcessIdentity) -> ObserverFuture<'_> {
        Box::pin(async { Ok(()) })
    }
}

fn client(root: &Path, session: SessionId, flag: &str, value: impl ToString) -> McpSession {
    McpSession::new(
        "media".into(),
        McpEndpoint::Stdio {
            executable: env!("CARGO_BIN_EXE_quip").into(),
            args: vec![
                "mcp".into(),
                "media".into(),
                flag.into(),
                value.to_string().into(),
                "--output-dir".into(),
                root.join("output").into(),
            ],
            cwd: root.to_owned(),
            environment: vec![
                ("HOME".into(), root.into()),
                ("QUIP_SESSION_ID".into(), session.to_string().into()),
            ],
            verify: Vec::new(),
        },
    )
    .unwrap()
}

async fn http<R: Into<Option<Vec<u8>>>>(
    listener: &TcpListener,
    mut reply: impl FnMut(&str, Value) -> R,
    count: usize,
) {
    for _ in 0..count {
        let (socket, _) = listener.accept().await.unwrap();
        let mut input = BufReader::new(socket);
        let mut first = String::new();
        input.read_line(&mut first).await.unwrap();
        let mut length = 0;
        loop {
            let mut line = String::new();
            assert!(input.read_line(&mut line).await.unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse::<usize>().unwrap();
            }
        }
        assert!(length < 65536);
        let mut body = vec![0; length];
        input.read_exact(&mut body).await.unwrap();
        let data = reply(
            first.trim_end().strip_suffix(" HTTP/1.1").unwrap(),
            if body.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&body).unwrap()
            },
        );
        let Some(data) = data.into() else {
            // Drop the connection after receiving the complete request.
            continue;
        };
        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            data.len()
        );
        input.get_mut().write_all(headers.as_bytes()).await.unwrap();
        input.get_mut().write_all(&data).await.unwrap();
    }
}

fn context(root: &Path) -> ToolContext {
    ToolContext {
        cwd: root.to_owned(),
        shell: "/bin/sh".into(),
        exec_helper: "/unused-helper".into(),
        environment: vec![],
        limits: ToolLimits::default(),
        artifacts: Arc::new(Sink),
        process_observer: Arc::new(Sink),
        jobs: None,
    }
}

async fn exercise(
    port: u16,
    flag: &str,
    name: &str,
    args: Value,
    media_type: &str,
    expected: &[u8],
) {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let session = SessionId::new();
    let context = context(root);
    let cancel = Cancellation::new();
    let mut server = client(root, session, flag, port);
    assert_eq!(server.definitions(&cancel).await.unwrap().len(), 2);
    let created = server
        .call_advertised_if(
            &format!("mcp__media__{name}"),
            &args,
            &context,
            &cancel,
            || true,
        )
        .await
        .unwrap();
    assert!(!created.is_error, "{created:?}");
    let [ContentBlock::Text { text, .. }] = created.content.as_slice() else {
        panic!("missing receipt")
    };
    let receipt: Value = serde_json::from_str(text).unwrap();
    let id = receipt["job_id"].as_str().unwrap();
    let lookup = json!({"job_id":id});
    let result_tool = "mcp__media__media_result";
    assert!(server.close());
    let mut other = client(root, SessionId::new(), flag, port);
    assert!(
        other
            .call_if(result_tool, &lookup, &context, &cancel, || true)
            .await
            .unwrap()
            .is_error
    );
    other.close();
    let mut resumed = client(root, session, flag, port);
    for _ in 0..2 {
        let reply = resumed
            .call_if(result_tool, &lookup, &context, &cancel, || true)
            .await
            .unwrap();
        assert!(!reply.is_error, "{reply:?}");
        let [ContentBlock::Text { text, .. }, block] = reply.content.as_slice() else {
            panic!("missing attachment")
        };
        let (source, ext) = match block {
            ContentBlock::Image { source } => (source, "png"),
            ContentBlock::Resource { source, .. } => (source, "flac"),
            _ => panic!("unexpected attachment"),
        };
        assert_eq!(source.media_type, media_type);
        assert_eq!(source.sha256, digest(expected));
        let file = root
            .join("output")
            .join(session.to_string())
            .join(format!("{id}.{ext}"));
        assert!(text.contains(file.to_str().unwrap()));
        assert_eq!(fs::read(file).unwrap(), expected);
    }
    resumed.close();
}

async fn managed_launch(kind: &str, program: &str, field: &str, command: &str) {
    let home = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let root = home.path();
    let executable = root.join(program);
    let calls = executable.with_extension("calls");
    fs::create_dir_all(executable.parent().unwrap()).unwrap();
    fs::write(
        &executable,
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$0.calls\"\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();

    let mut server = client(root, SessionId::new(), "--managed", kind);
    let context = context(root);
    let cancel = Cancellation::new();
    let generate = format!("mcp__media__generate_{kind}");
    let result = "mcp__media__media_result";
    let tools = server.definitions(&cancel).await.unwrap();
    let mut names: Vec<_> = tools.iter().map(|tool| tool.name.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, [generate.as_str(), result]);
    assert!(!calls.try_exists().unwrap());

    for (name, args) in [
        (result, json!({"job_id": JobId::new()})),
        (generate.as_str(), json!({(field): "   "})),
    ] {
        let rejected = server
            .call_advertised_if(name, &args, &context, &cancel, || true)
            .await
            .unwrap();
        assert!(rejected.is_error, "{rejected:?}");
        assert!(!calls.try_exists().unwrap(), "{name} started the service");
    }

    // The stub exits before readiness, so a valid request reports startup failure.
    let args = json!({(field): "summer rain"});
    let reply = server
        .call_advertised_if(&generate, &args, &context, &cancel, || true)
        .await
        .unwrap();
    assert!(reply.is_error, "{reply:?}");
    let [ContentBlock::Text { text, .. }] = reply.content.as_slice() else {
        panic!("expected a startup error")
    };
    assert!(text.contains("could not start"), "{text}");
    let recorded = fs::read_to_string(calls).unwrap();
    assert_eq!(recorded.lines().count(), 1);
    assert!(recorded.starts_with(command), "{recorded}");
    assert!(server.close());
}

#[tokio::test]
async fn media_managed_image_starts_only_for_a_valid_request() {
    managed_launch(
        "image",
        "runtime/venv/bin/python",
        "prompt",
        "-s ComfyUI/main.py --listen 127.0.0.1 --port ",
    )
    .await;
}

#[tokio::test]
async fn media_managed_music_starts_only_for_a_valid_request() {
    managed_launch(
        "music",
        "acemusic",
        "caption",
        "serve --model flash --port ",
    )
    .await;
}

#[tokio::test]
async fn media_unconfirmed_submission_warns_against_duplicate_jobs() {
    let home = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut server = client(home.path(), SessionId::new(), "--comfy-port", port);
    let context = context(home.path());
    let cancel = Cancellation::new();
    let args = json!({"prompt":"green hills"});
    for response in [None, Some(b"{}".to_vec())] {
        let fixture = http(
            &listener,
            |line, body| {
                assert_eq!(line, "POST /prompt");
                assert!(body["prompt_id"].is_string());
                response.clone()
            },
            1,
        );
        let call = server.call_if(
            "mcp__media__generate_image",
            &args,
            &context,
            &cancel,
            || true,
        );
        let (_, result) = timeout(Duration::from_secs(10), async {
            tokio::join!(fixture, call)
        })
        .await
        .unwrap();
        let result = result.unwrap();
        assert!(result.is_error);
        let [ContentBlock::Text { text, .. }] = result.content.as_slice() else {
            panic!("expected a single submission warning")
        };
        assert!(text.contains("may already be running"));
        assert!(text.contains("Do not submit again"));
    }
    server.close();
}

#[tokio::test]
async fn media_image_job_reopens_as_pixels_in_the_same_chat() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut png = Cursor::new(Vec::new());
    RgbImage::new(2, 2)
        .write_to(&mut png, ImageFormat::Png)
        .unwrap();
    let mut id = String::new();
    let mut pending = true;
    let fixture = http(
        &listener,
        |line, body| {
            if line == "POST /prompt" {
                id = body["prompt_id"].as_str().unwrap().to_owned();
                assert_eq!(body["prompt"]["4"]["inputs"]["text"], "green hills");
                return json!({"prompt_id":id,"node_errors":{}})
                    .to_string()
                    .into_bytes();
            }
            let file = format!("quip-{id}_00001_.png");
            if line == format!("GET /api/jobs/{id}") {
                assert!(pending);
                pending = false;
                return json!({"id":id,"status":"in_progress"})
                    .to_string()
                    .into_bytes();
            }
            if line == format!("GET /history/{id}") {
                if pending {
                    return b"{}".to_vec();
                }
                return json!({(id.clone()):{"status":{"status_str":"success","completed":true},"outputs":{"9":{"images":[{"filename":file,"subfolder":"","type":"output"}]}}}}).to_string().into_bytes();
            }
            assert_eq!(line, format!("GET /view?filename={file}&type=output"));
            png.get_ref().clone()
        },
        5,
    );
    let check = exercise(
        listener.local_addr().unwrap().port(),
        "--comfy-port",
        "generate_image",
        json!({"prompt":"green hills"}),
        "image/png",
        png.get_ref(),
    );
    timeout(Duration::from_secs(30), async {
        tokio::join!(fixture, check)
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn media_music_job_saves_flac_and_keeps_short_audio_in_the_chat() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut flac = vec![0; 54];
    flac[..8].copy_from_slice(b"fLaC\x80\0\0\x22");
    flac[18..26]
        .copy_from_slice(&((48000u64 << 44) | (1 << 41) | (23 << 36) | 48000).to_be_bytes());
    flac[42..44].copy_from_slice(&[0xff, 0xf8]);
    let id = "0123456789abcdef0123456789abcdef";
    let fixture = http(
        &listener,
        |line, body| {
            match line {
            "GET /api/identity"=>json!({"service":"acemusic","version":"0.4.2"}),
            "GET /api/service/config"=>json!({"model":"flash","backend":"mlx","lm-backend":"mlx"}),
            "GET /api/info"=>json!({"readiness":"ready","lm_backend":"mlx","audio_backend":"mlx","audio_device":"gpu"}),
            "POST /api/sessions"=>{
                assert_eq!(body["caption"],"soft piano");
                assert_eq!(body["max_duration"],30);
                json!({"id":id,"batch":[id],"status":"queued"})
            }
            _ if line==format!("GET /api/sessions/{id}")=>json!({"id":id,"status":"complete"}),
            _ if line==format!("GET /api/sessions/{id}/flac")=>return flac.clone(),
            _=>panic!("unexpected API request")
        }.to_string().into_bytes()
        },
        6,
    );
    let check = exercise(
        listener.local_addr().unwrap().port(),
        "--ace-port",
        "generate_music",
        json!({"caption":"soft piano"}),
        "audio/flac",
        &flac,
    );
    timeout(Duration::from_secs(30), async {
        tokio::join!(fixture, check)
    })
    .await
    .unwrap();
}
