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
    let command = options.bootstrap(Path::new("/control"));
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
        "-oControlMaster=no",
        "-oProxyCommand=false",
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
fn connect_reattach_command_keeps_login_options_and_discards_the_original_selection() {
    assert_eq!(parse(&["dev"]).connect_command(), "quip connect dev");
    let key = "keys/worker's !{a,b} $(date)";
    let options = parse(&[
        "--new",
        "-p",
        "2222",
        "-i",
        key,
        "dev@[2001:db8::3]",
        "~/old",
        "old chat",
    ]);
    options.selection().unwrap();
    let command = options.connect_command();
    assert_eq!(
        command,
        r"quip connect -p 2222 -i 'keys/worker'\''s !{a,b} $(date)' 'dev@[2001:db8::3]'"
    );
    let current = SessionId::new().to_string();
    let words = shell_words::split(&format!("{command} {current}")).unwrap();
    let reopened = parse(&words[2..].iter().map(String::as_str).collect::<Vec<_>>());
    assert_eq!(reopened.port, options.port);
    assert_eq!(reopened.identity, options.identity);
    assert_eq!(reopened.host, options.host);
    let selection = reopened.selection().unwrap();
    assert_eq!(selection.chat, Some(current));
    assert!(!selection.new && selection.dir.is_none());
}

#[test]
fn connect_reattach_command_never_prints_an_unsafe_identity_path() {
    use std::os::unix::ffi::OsStringExt;
    let mut options = parse(&["dev"]);
    for path in [
        "key\n\u{1b}[2J".into(),
        PathBuf::from(std::ffi::OsString::from_vec(vec![0xff])),
    ] {
        options.identity = Some(path);
        let bytes = serde_json::to_vec(&options).unwrap();
        let restored: Options = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(restored.identity, options.identity);
        assert_eq!(
            options.connect_command(),
            "quip connect -i '<identity file>' dev"
        );
    }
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
        check_after: None,
    };
    let reply = format!(
        "login banner\n{RECORD}{}\n",
        serde_json::to_string(&endpoint).unwrap()
    );
    let decoded = parse_endpoint(reply.as_bytes()).unwrap();
    assert_eq!(decoded.session, endpoint.session);
    assert!(decoded.check_after.is_none());
    let advertised = format!(
        "login banner\nQUIP_UPDATE_CHECK_1 37000\n{RECORD}{}\n",
        serde_json::to_string(&endpoint).unwrap()
    );
    let decoded = parse_endpoint(advertised.as_bytes()).unwrap();
    assert_eq!(decoded.check_after, Some(Duration::from_secs(37)));
    assert_eq!(decoded.session, endpoint.session);
    let options = parse(&["server"]);
    let command = options
        .forward(
            Path::new("/control"),
            Path::new("/local/daemon.sock"),
            &decoded.socket,
        )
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
async fn connect_missing_remote_socket_explains_stopped_service_and_interrupted_update() {
    let (_root, paths) = fake_daemon::paths();
    let service = paths.config.join("service");
    std::fs::create_dir_all(&service).unwrap();
    std::fs::write(
        service.join("owner.json"),
        r#"{"current":{"installed":true,"enabled":false,"inhibited":true}}"#,
    )
    .unwrap();
    let Err(error) = Client::connect(&paths).await else {
        panic!("no daemon is listening")
    };
    let message = remote::connection_error(&paths, &error);
    assert!(message.contains("`quip daemon status` on the remote host"));
    assert!(message.contains("`quip daemon start`"));
    assert!(!message.contains("os error") && !message.contains("daemon.sock"));
    let refused = io::Error::from(io::ErrorKind::ConnectionRefused);
    assert_eq!(remote::connection_error(&paths, &refused.into()), message);

    std::fs::write(
        service.join("owner.json"),
        r#"{"pending":"committing_stop","current":{"installed":true,"enabled":false,"inhibited":true}}"#,
    )
    .unwrap();
    let update = service.join("update.json");
    std::fs::write(&update, r#"{"phase":"applying","restart":true}"#).unwrap();
    let message = remote::connection_error(&paths, &error);
    assert!(message.contains("`quip daemon status` on the remote host"));
    if cfg!(target_os = "linux") {
        assert!(message.contains("`committing_stop`"));
        assert!(message.contains("`quip daemon start`"));
        assert!(!message.contains("`quip update --wait`"));
    } else {
        assert!(message.contains("`quip update --wait`"));
        assert!(!message.contains("`quip daemon start`"));
    }

    std::fs::write(&update, r#"{"phase":{"drain":{"step":"published"}}}"#).unwrap();
    let message = remote::connection_error(&paths, &error);
    assert!(message.contains("`--activate-drained`"));
    assert!(!message.contains("`quip daemon start`"));
}

#[test]
fn connect_preserves_remote_socket_errors_other_than_absence() {
    let (_root, paths) = fake_daemon::paths();
    let error = quip_runtime::RuntimeError::ForeignPeer;
    let message = remote::connection_error(&paths, &error);
    assert!(message.contains(&error.to_string()));
    assert!(!message.contains("`quip daemon start`"));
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
    // the replacement waits on the private lifetime pipe. Once the test
    // sees the second attempt it can shut down and remove the directory,
    // so don't start a helper that might still be reading the file.
    let mut command = Command::new("/bin/sh");
    command
        .kill_on_drop(true)
        .arg("-c")
        .arg(
            r#"if test ! -e "$1"; then echo attempt > "$1"; exit 1; fi
echo attempt >> "$1"
echo QUIP_SSH_READY
exec cat >/dev/null"#,
        )
        .arg("fixture")
        .arg(&record)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    let initial = Forward::start(&mut command).unwrap();
    let (stop, stopped) = oneshot::channel();
    let (_request, requested) = mpsc::channel(1);
    let tunnel = Tunnel {
        quiet: command,
        interactive: Command::new("/bin/false"),
        install: Command::new("/bin/true"),
        control: root.path().join("control"),
        local: root.path().join("forward"),
    };
    let child = tokio::spawn(supervise(tunnel, initial, stopped, requested));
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

#[test]
fn bootstrap_never_submits_an_unknown_command_as_a_prompt() {
    use std::io::Write;

    let home = tempfile::tempdir().unwrap();
    let executable = home.path().join("quip");
    std::fs::write(
        &executable,
        r#"#!/bin/sh
if test "$1" = --help; then
    if read -r secret; then echo "unexpected stdin"; exit 1; fi
    echo "Use the daemon to connect to the model."
    if test "$SUPPORT" = yes; then echo "  connect  Open remote chat"; fi
    exit 0
fi
echo "invoked $1"
cat
"#,
    )
    .unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    for supported in [false, true] {
        // An unsupported CLI can exit before the parent gets to write.
        // Keep the selection readable from the start of the help check.
        let (input, mut writer) = std::io::pipe().unwrap();
        writer.write_all(b"selection\n").unwrap();
        drop(writer);
        let reply = std::process::Command::new("/bin/sh")
            .args(["-c", OPEN])
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", format!("{}:/usr/bin:/bin", home.path().display()))
            .env("SUPPORT", if supported { "yes" } else { "no" })
            .stdin(input)
            .output()
            .unwrap();
        if supported {
            assert!(reply.status.success());
            assert_eq!(reply.stdout, b"invoked __connect\nselection\n");
        } else {
            assert!(!reply.status.success());
            assert!(reply.stdout.is_empty());
            assert!(String::from_utf8_lossy(&reply.stderr).contains("Update Quip"));
        }
    }
}

#[test]
fn only_foreground_sign_in_can_prompt_and_all_channels_use_the_same_socket() {
    let options = parse(&["-i", "key file", "alice@remote"]);
    let control = Path::new("/private/master");
    for interactive in [true, false] {
        let command = options.login(control, interactive);
        let args: Vec<_> = command
            .as_std()
            .get_args()
            .map(|a| a.to_str().unwrap())
            .collect();
        assert!(args.starts_with(&["-S", "/private/master"]));
        for (key, value) in [
            ("SSH_ASKPASS_REQUIRE", "force"),
            ("SSH_ASKPASS", "/usr/bin/false"),
        ] {
            assert_eq!(
                command
                    .as_std()
                    .get_envs()
                    .any(|(name, setting)| name == key
                        && setting == Some(std::ffi::OsStr::new(value))),
                !interactive
            );
        }
        assert!(args.contains(&"-oControlMaster=yes"));
        assert!(args.contains(&"-oClearAllForwardings=yes"));
        assert_eq!(args.contains(&"-oBatchMode=no"), interactive);
        assert_eq!(args.contains(&"-oBatchMode=yes"), !interactive);
        assert_eq!(args.contains(&"-oStrictHostKeyChecking=yes"), !interactive);
        assert!(!args.iter().any(|s| s.contains("__connect")));
    }
    let command = options
        .forward(control, Path::new("/local"), Path::new("/remote"))
        .unwrap();
    let args: Vec<_> = command
        .as_std()
        .get_args()
        .map(|a| a.to_str().unwrap())
        .collect();
    assert!(
        args.windows(4)
            .any(|a| a == ["-S", "/private/master", "-O", "forward"])
    );
}

#[test]
fn upgrade_reopens_only_the_selected_id_even_after_connect_new() {
    let mut options = parse(&[
        "-p",
        "2212",
        "-i",
        "local key",
        "--new",
        "user@workstation",
        "./repo",
        "old-name",
    ]);
    let id = SessionId::new();
    options.bound_socket = Some("/remote/daemon.sock".into());
    options.resume(Some(id));
    let restored: Options = serde_json::from_slice(&serde_json::to_vec(&options).unwrap()).unwrap();
    let selection = restored.selection().unwrap();
    assert_eq!(restored.bound_socket, options.bound_socket);
    assert_eq!(selection.chat, Some(id.to_string()));
    assert!(!selection.new && selection.dir.is_none());
    assert_eq!(restored.host, "user@workstation");
    assert_eq!(restored.port.unwrap().get(), 2212);
    assert_eq!(restored.identity.as_deref(), Some(Path::new("local key")));
    assert!(selection.check_target(Some(SessionId::new())).is_err());
    assert!(selection.check_target(None).is_err());
    assert!(selection.check_target(Some(id)).is_ok());
    options.resume(None);
    let picker = options.selection().unwrap();
    assert!(picker.chat.is_none() && !picker.new && picker.dir.is_none());
    assert!(picker.check_target(Some(id)).is_err());
    assert!(picker.check_target(None).is_ok());
}

#[tokio::test]
async fn an_upgrade_retry_can_only_read_the_exact_remote_session() {
    let (_root, paths) = fake_daemon::paths();
    let target = chat(&paths.state);
    let id = target.id;
    let daemon = fake_daemon::serve(&paths, move |action| {
        assert!(matches!(action, ClientAction::GetSession { session_id } if *session_id == id));
        Ok(ServerResult::Session(target.clone()))
    });
    let mut options = parse(&["--new", "host", "./repo", "original"]);
    options.resume(Some(id));
    let mut client = Client::connect(&paths).await.unwrap();
    for _ in 0..2 {
        let selection = options.selection().unwrap();
        let answer = remote::resolve(&mut client, &paths, selection)
            .await
            .unwrap();
        assert_eq!(answer, Some(id));
    }
    drop(client);
    assert_eq!(daemon.await.unwrap().len(), 2);
}
