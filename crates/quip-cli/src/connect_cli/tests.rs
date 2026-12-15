use super::*;
use crate::{Action, Arguments, fake_daemon};
use clap::Parser;
use quip_types::{BranchId, Session};

fn parse(args: &[&str]) -> Options {
    let parsed =
        Arguments::try_parse_from(["quip", "connect"].into_iter().chain(args.iter().copied()))
            .unwrap();
    let Some(Action::Connect(options)) = parsed.command else {
        panic!("expected connect")
    };
    options
}

#[test]
fn connect_keeps_shell_metacharacters_and_chat_text_out_of_ssh_arguments() {
    let cwd = "~/my 'project' $(echo hi)";
    let chat = "one; echo two";
    let options = parse(&["-p", "2222", "-i", "a key", "sam@office", cwd, chat]);
    let selection = options.selection().unwrap();
    let wire = serde_json::to_vec(&selection).unwrap();
    let round_trip: Selection = serde_json::from_slice(&wire).unwrap();
    assert_eq!(round_trip.dir.as_deref(), Some(cwd));
    assert_eq!(round_trip.chat.as_deref(), Some(chat));
    let command = options.bootstrap();
    let args: Vec<_> = command
        .as_std()
        .get_args()
        .map(|arg| arg.to_str().unwrap())
        .collect();
    assert!(args.ends_with(&[
        "-p",
        "2222",
        "-i",
        "a key",
        "-oClearAllForwardings=yes",
        "--",
        "sam@office",
        OPEN
    ]));
    assert!(
        !args
            .iter()
            .any(|arg| arg.contains(cwd) || arg.contains(chat))
    );
    assert!(args.contains(&"-T"));
    assert!(args.contains(&"-oBatchMode=yes"));
    assert!(args.contains(&"-oStrictHostKeyChecking=yes"));
    assert!(
        !args
            .iter()
            .any(|arg| arg.contains("StrictHostKeyChecking=no"))
    );
    assert!(OPEN.contains("__connect"));
}

#[test]
fn connect_accepts_aliases_and_rejects_injected_options() {
    for host in ["workstation", "user@host.local", "2001:db8::3", "devbox-1"] {
        assert!(parse(&[host]).selection().is_ok());
    }
    for host in [
        "-oProxyCommand=touch",
        "-F",
        "host another",
        "user@@host",
        "host\ncommand",
        "$(echo x)",
    ] {
        assert!(parse(&["--", host]).selection().is_err());
    }
    assert!(Arguments::try_parse_from(["quip", "connect", "-p", "0", "workstation"]).is_err());
    assert!(
        parse(&["host", "--dir", "/there", "--chat", "one", "two"])
            .selection()
            .is_err()
    );
    assert!(parse(&["host"]).selection().unwrap().chat.is_none());
    assert_eq!(
        parse(&["host", "one"]).selection().unwrap().chat.as_deref(),
        Some("one")
    );
    assert_eq!(
        parse(&["host", "./dir"])
            .selection()
            .unwrap()
            .dir
            .as_deref(),
        Some("./dir")
    );
    assert_eq!(
        parse(&["host", "--dir", "there", "two"])
            .selection()
            .unwrap()
            .chat
            .as_deref(),
        Some("two")
    );
}

#[test]
fn connect_forwards_only_valid_unix_socket_names_and_accepts_a_banner() {
    let endpoint = Endpoint {
        version: PROTOCOL_VERSION,
        socket: "/remote dir/daemon.sock".into(),
        session: Some(SessionId::new()),
    };
    let reply = format!(
        "login banner\n{RECORD}{}\n",
        serde_json::to_string(&endpoint).unwrap()
    );
    let decoded = parse_endpoint(reply.as_bytes()).unwrap();
    assert_eq!(decoded.session, endpoint.session);
    let options = parse(&["server"]);
    let command = options
        .forward(Path::new("/local/daemon.sock"), &decoded.socket)
        .unwrap();
    let args: Vec<_> = command
        .as_std()
        .get_args()
        .map(|arg| arg.to_str().unwrap())
        .collect();
    assert!(args.contains(&"/local/daemon.sock:/remote dir/daemon.sock"));
    assert!(!args.iter().any(|arg| arg.contains("__connect")));
    for name in [
        "/remote:sock",
        "other",
        "/remote\n.sock",
        "/some/%h",
        "127.0.0.1:8443",
    ] {
        assert!(socket_name(Path::new(name)).is_err());
    }
    assert!(parse_endpoint(b"banner without an endpoint\n").is_err());
}

fn chat(cwd: &Path) -> Session {
    let id = SessionId::new();
    Session {
        id,
        root_id: id,
        parent_id: None,
        copied_from: None,
        cwd: cwd.to_string_lossy().into_owned(),
        name: "work".into(),
        environment: None,
        active_branch: BranchId::new(),
        metadata_revision: 1,
        created_at: 10,
        updated_at: 10,
        archived: false,
        binding: None,
    }
}

#[tokio::test]
async fn connect_name_lookup_checks_all_pages_and_rejects_ambiguity() {
    for scoped in [true, false] {
        let (_root, paths) = fake_daemon::paths();
        let first = chat(Path::new("/elsewhere"));
        let mut second = chat(&paths.state.canonicalize().unwrap());
        second.updated_at = 5;
        let selected = second.id;
        let daemon = fake_daemon::serve(&paths, move |action| {
            let ClientAction::ListSessionPage { before, .. } = action else {
                panic!("unexpected mutation")
            };
            let page = match before {
                None => vec![first.clone()],
                Some(cursor) if cursor.id == first.id => vec![second.clone()],
                _ => vec![],
            };
            Ok(ServerResult::Sessions(page))
        });
        let mut client = Client::connect(&paths).await.unwrap();
        let mut selection = parse(&["host", "work"]).selection().unwrap();
        selection.dir = scoped.then(|| paths.state.display().to_string());
        let result = remote::resolve(&mut client, &paths, selection).await;
        if scoped {
            assert_eq!(result.unwrap(), Some(selected));
        } else {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("several remote chats")
            );
        }
        drop(client);
        assert!(daemon.await.unwrap().len() >= 2);
    }
}

#[tokio::test]
async fn connect_replaces_a_lost_forward_and_stops_on_close() {
    let root = tempfile::tempdir().unwrap();
    let record = root.path().join("attempts");
    // Stand in for the forwarding process. The first attempt exits and
    // the replacement waits on the private lifetime pipe.
    let mut command = Command::new("/bin/sh");
    command
        .kill_on_drop(true)
        .arg("-c")
        .arg(r#"echo attempt >> "$1"; test "$(wc -l < "$1")" -gt 1 || exit 1; exec cat >/dev/null"#)
        .arg("fixture")
        .arg(&record)
        .stdin(Stdio::piped());
    let initial = Forward::start(&mut command).unwrap();
    let (stop, stopped) = oneshot::channel();
    let child = tokio::spawn(supervise(command, initial, stopped));
    timeout(Duration::from_secs(8), async {
        loop {
            if std::fs::read_to_string(&record)
                .unwrap_or_default()
                .lines()
                .count()
                >= 2
            {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
        stop.send(()).unwrap();
        child.await.unwrap();
    })
    .await
    .unwrap();
    assert_eq!(std::fs::read_to_string(&record).unwrap().lines().count(), 2);
}
