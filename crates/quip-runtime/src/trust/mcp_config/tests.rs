use super::*;
use serde_json::json;

fn parsed(file: Value) -> Parsed {
    parse(&serde_json::to_vec(&file).unwrap()).unwrap()
}

/// The definition of the only server in `{"mcpServers": {"s": entry}}`.
fn one(entry: Value) -> Definition {
    let mut parsed = parsed(json!({ "mcpServers": { "s": entry } }));
    assert_eq!(parsed.servers.len(), 1, "{parsed:?}");
    parsed.servers.remove(0).definition
}

fn invalid(entry: Value) -> String {
    match one(entry) {
        Definition::Invalid { reason, .. } => reason,
        other => panic!("expected an invalid entry, got {other:?}"),
    }
}

#[test]
fn shared_format_servers_are_read_and_sorted_by_name() {
    let parsed = parsed(json!({
        "$schema": "https://example.com/schemas/mcp.schema.json",
        "mcpServers": {
            "notes": {
                "command": "./server.sh",
                "args": ["--stdio"],
                "env": { "TOKEN": "${TOKEN}", "MODE": "fast" },
                "cwd": "tools",
                "description": "Notes",
                "timeout": 60,
                "unknownField": true
            },
            "Docs": { "type": "streamable-http", "url": "https://example.com/mcp" },
            "local": { "url": "http://127.0.0.1:8080/mcp", "type": "http" },
            "plain": { "type": "stdio", "command": "uvx" }
        }
    }));
    assert_eq!(
        parsed.servers,
        [
            Server {
                name: "Docs".into(),
                definition: Definition::Http {
                    url: "https://example.com/mcp".into()
                },
            },
            Server {
                name: "local".into(),
                definition: Definition::Http {
                    url: "http://127.0.0.1:8080/mcp".into()
                },
            },
            Server {
                name: "notes".into(),
                definition: Definition::Stdio(Stdio {
                    command: "./server.sh".into(),
                    args: vec!["--stdio".into()],
                    env: BTreeMap::from([
                        ("MODE".into(), "fast".into()),
                        ("TOKEN".into(), "${TOKEN}".into()),
                    ]),
                    cwd: Some("tools".into()),
                }),
            },
            Server {
                name: "plain".into(),
                definition: Definition::Stdio(Stdio {
                    command: "uvx".into(),
                    args: Vec::new(),
                    env: BTreeMap::new(),
                    cwd: None,
                }),
            },
        ]
    );
    assert!(parsed.notes.is_empty(), "{:?}", parsed.notes);
    // A URL wins over a command when no type picks one.
    assert!(matches!(
        one(json!({ "url": "https://example.com/mcp", "command": "x" })),
        Definition::Http { .. }
    ));
    assert!(matches!(
        one(json!({ "type": "stdio", "url": "https://example.com/mcp", "command": "x" })),
        Definition::Stdio(_)
    ));
}

#[test]
fn an_override_of_a_global_server_is_reported_and_has_no_effect() {
    let parsed = parsed(json!({
        "mcpServers": { "internal-tools": { "enabled": false }, "other": {} }
    }));
    assert!(parsed.servers.is_empty());
    assert_eq!(
        parsed.notes,
        [
            "server \"internal-tools\": project overrides of global servers are not supported; the global server is unchanged",
            "server \"other\": project overrides of global servers are not supported; the global server is unchanged",
        ]
    );
}

#[test]
fn credentials_sse_and_command_values_make_an_entry_invalid() {
    let credentials = "define authenticated servers in ~/.quip/settings.toml";
    for field in ["headers", "auth", "oauth"] {
        let mut entry = json!({ "url": "https://example.com/mcp" });
        entry[field] = json!({ "Authorization": "Bearer ${TOKEN}" });
        assert_eq!(invalid(entry), credentials, "{field}");
    }
    assert_eq!(
        invalid(json!({ "command": "x", "headers": {} })),
        credentials
    );
    assert_eq!(
        invalid(json!({ "type": "sse", "url": "https://example.com/sse" })),
        "legacy SSE transport is not supported; use the streamable HTTP URL"
    );
    assert_eq!(
        invalid(json!({ "type": "websocket", "url": "https://example.com/" })),
        "type must be \"stdio\", \"http\", or \"streamable-http\""
    );
    assert_eq!(
        invalid(json!({ "type": 1, "command": "x" })),
        "type must be \"stdio\", \"http\", or \"streamable-http\""
    );
    assert_eq!(
        invalid(json!({ "command": "x", "env": { "TOKEN": "!gh auth token" } })),
        "command-valued settings are not supported"
    );
    assert_eq!(
        invalid(json!({ "type": "http", "command": "x" })),
        "needs either \"command\" (stdio) or \"url\" (streamable HTTP)"
    );
    // The kind follows the URL, so a broken HTTP entry reads as one.
    assert!(matches!(
        one(json!({ "url": "https://example.com/", "oauth": {} })),
        Definition::Invalid {
            kind: ResourceKind::McpHttp,
            ..
        }
    ));
    assert!(matches!(
        one(json!({ "command": "x", "args": "nope" })),
        Definition::Invalid {
            kind: ResourceKind::McpStdio,
            ..
        }
    ));
}

#[test]
fn field_types_are_checked_as_the_reference_checks_them() {
    for (entry, reason) in [
        (json!("x"), "must be an object"),
        (
            json!({ "command": "x", "enabled": "yes" }),
            "enabled must be a boolean",
        ),
        (
            json!({ "command": "x", "description": 1 }),
            "description must be a string",
        ),
        (
            json!({ "command": "x", "timeout": 0 }),
            "timeout must be a positive number of seconds",
        ),
        (
            json!({ "command": "x", "timeout": "60" }),
            "timeout must be a positive number of seconds",
        ),
        (
            json!({ "command": "x", "protocol": "2025-06-18" }),
            "protocol must be \"auto\" or \"2026-07-28\"",
        ),
        (
            json!({ "command": "x", "args": [1] }),
            "args must be an array of strings",
        ),
        (
            json!({ "command": "x", "env": { "A": 1 } }),
            "env must map names to strings",
        ),
        (json!({ "command": "x", "cwd": 1 }), "cwd must be a string"),
        (json!({ "command": "" }), "command must not be empty"),
        (
            json!({ "command": "x", "env": { "A=B": "1" } }),
            "env names must be non-empty and must not contain \"=\"",
        ),
        (
            json!({ "command": "x", "args": ["a\u{0}b"] }),
            "values must not contain NUL",
        ),
        (
            json!({ "url": "ftp://example.com/" }),
            "url must be an http or https URL",
        ),
        (
            json!({ "url": "not a url" }),
            "url must be an http or https URL",
        ),
        (
            json!({ "url": "http://example.com/mcp" }),
            "url must use https unless it names a loopback address",
        ),
    ] {
        assert_eq!(invalid(entry.clone()), reason, "{entry}");
    }
    for url in [
        "http://localhost:3000/mcp",
        "http://LOCALHOST/mcp",
        "http://127.0.0.2/mcp",
        "http://[::1]:8080/mcp",
        "https://example.com/mcp",
    ] {
        assert!(
            matches!(one(json!({ "url": url })), Definition::Http { .. }),
            "{url}"
        );
    }
}

#[test]
fn a_disabled_entry_is_left_out_only_when_it_is_otherwise_valid() {
    assert_eq!(
        one(json!({ "command": "x", "enabled": false })),
        Definition::Disabled
    );
    assert_eq!(
        one(json!({ "url": "https://example.com/", "enabled": false })),
        Definition::Disabled
    );
    assert!(matches!(
        one(json!({ "command": "x", "enabled": true })),
        Definition::Stdio(_)
    ));
    // A disabled entry is validated like any other and its mistakes reported.
    for (entry, reason) in [
        (
            json!({ "command": "x", "enabled": false, "timeout": -1 }),
            "timeout must be a positive number of seconds",
        ),
        (
            json!({ "command": "x", "enabled": false, "args": "nope" }),
            "args must be an array of strings",
        ),
        (
            json!({ "url": "https://example.com/", "headers": {}, "enabled": false }),
            "define authenticated servers in ~/.quip/settings.toml",
        ),
        (
            json!({ "command": "x", "enabled": false, "env": { "T": "!cmd" } }),
            "command-valued settings are not supported",
        ),
    ] {
        assert_eq!(invalid(entry.clone()), reason, "{entry}");
    }
    // The name is checked before anything else.
    let parsed = parsed(json!({ "mcpServers": {
        "bad name": { "command": "x", "enabled": false },
    }}));
    assert_eq!(
        parsed.servers,
        [Server {
            name: "bad name".into(),
            definition: Definition::Invalid {
                kind: ResourceKind::McpStdio,
                reason: NAME_REASON.into(),
            },
        }]
    );
    // Notes are for entries in use.
    let notes =
        parse(br#"{"mcpServers": {"s": {"command": "x", "enabled": false, "timeout": 5}}}"#)
            .unwrap()
            .notes;
    assert!(notes.is_empty(), "{notes:?}");
}

#[test]
fn checks_run_in_the_reference_order_before_quips_own() {
    for (entry, reason) in [
        // The shared fields, in the reference order.
        (
            json!({ "command": "x", "enabled": 1, "protocol": "x", "timeout": 0 }),
            "enabled must be a boolean",
        ),
        (
            json!({ "command": "x", "protocol": "x", "description": 1 }),
            "protocol must be \"auto\" or \"2026-07-28\"",
        ),
        (
            json!({ "command": "x", "description": 1, "timeout": 0 }),
            "description must be a string",
        ),
        // SSE before credentials and before the transport's fields.
        (
            json!({ "type": "sse", "url": "ftp://x", "headers": {} }),
            "legacy SSE transport is not supported; use the streamable HTTP URL",
        ),
        // The shared fields before SSE.
        (
            json!({ "type": "sse", "url": "https://x", "timeout": 0 }),
            "timeout must be a positive number of seconds",
        ),
        // The reference URL check before credentials and Quip's HTTPS rule.
        (
            json!({ "url": "ftp://example.com/", "headers": {} }),
            "url must be an http or https URL",
        ),
        (
            json!({ "url": "http://example.com/", "oauth": {} }),
            "url must use https unless it names a loopback address",
        ),
        // The reference stdio checks before Quip's.
        (
            json!({ "command": "", "args": [1], "headers": {} }),
            "args must be an array of strings",
        ),
        (
            json!({ "command": "x", "env": { "T": "!cmd" }, "auth": {} }),
            "command-valued settings are not supported",
        ),
        // An unknown type before the transport's fields.
        (
            json!({ "type": "ws", "command": "x", "args": [1] }),
            "type must be \"stdio\", \"http\", or \"streamable-http\"",
        ),
    ] {
        assert_eq!(invalid(entry.clone()), reason, "{entry}");
    }
    // The name comes before the shape of the entry.
    let parsed = parsed(json!({ "mcpServers": { "bad name": "x", "good": "x" } }));
    let reasons: Vec<_> = parsed
        .servers
        .iter()
        .map(|server| match &server.definition {
            Definition::Invalid { reason, .. } => reason.as_str(),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(reasons, [NAME_REASON, "must be an object"]);
}

#[test]
fn server_names_follow_the_mcp_tool_namespace() {
    let names = |names: &[&str]| {
        let servers: Map<String, Value> = names
            .iter()
            .map(|name| (name.to_string(), json!({ "command": "x" })))
            .collect();
        parsed(json!({ "mcpServers": servers }))
            .servers
            .into_iter()
            .map(|server| {
                (
                    server.name,
                    matches!(server.definition, Definition::Stdio(_)),
                )
            })
            .collect::<BTreeMap<_, _>>()
    };
    let checked = names(&[
        "Notes",
        "my-server_2",
        &"a".repeat(32),
        &"a".repeat(33),
        "a__b",
        "trailing_",
        "LightPanda",
        "dotted.name",
        "",
    ]);
    assert_eq!(
        checked,
        BTreeMap::from([
            (String::new(), false),
            ("LightPanda".into(), false),
            ("Notes".into(), true),
            ("a".repeat(32), true),
            ("a".repeat(33), false),
            ("a__b".into(), false),
            ("dotted.name".into(), false),
            ("my-server_2".into(), true),
            ("trailing_".into(), false),
        ])
    );
    assert_eq!(invalid_named("a__b"), NAME_REASON);

    fn invalid_named(name: &str) -> String {
        let parsed = parsed(json!({ "mcpServers": { name: { "command": "x" } } }));
        match &parsed.servers[0].definition {
            Definition::Invalid { reason, .. } => reason.clone(),
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn unused_fields_get_one_note_each() {
    let parsed = parsed(json!({
        "mcpServers": {
            "a": { "command": "x", "timeout": 30 },
            "b": { "command": "x", "exposure": "direct", "toolExposure": {}, "protocol": "2026-07-28" },
            "c": { "command": "x", "exposure": "codemode", "protocol": "auto", "timeout": 60 },
        }
    }));
    assert_eq!(
        parsed.notes,
        [
            "server \"a\": timeout is not configurable; Quip uses 60 s",
            "server \"b\": exposure, toolExposure and protocol are not used; Quip offers MCP tools to the model directly",
            "server \"c\": exposure is not used; Quip offers MCP tools to the model directly",
        ]
    );
    assert_eq!(parsed.servers.len(), 3);
}

#[test]
fn field_and_file_limits_are_enforced() {
    let limit = "fields exceed their limits (128 items, 4096 bytes per value)";
    assert_eq!(
        invalid(json!({ "command": "x", "args": vec!["a"; 129] })),
        limit
    );
    assert!(matches!(
        one(json!({ "command": "x", "args": vec!["a"; 128] })),
        Definition::Stdio(_)
    ));
    assert_eq!(
        invalid(json!({ "command": "x", "args": ["a".repeat(4097)] })),
        limit
    );
    assert_eq!(invalid(json!({ "command": "x".repeat(4097) })), limit);
    assert_eq!(
        invalid(json!({ "command": "x", "cwd": "a".repeat(4097) })),
        limit
    );
    let env: Map<String, Value> = (0..129)
        .map(|index| (format!("V{index}"), json!("1")))
        .collect();
    assert_eq!(invalid(json!({ "command": "x", "env": env })), limit);
    assert_eq!(
        invalid(json!({ "url": format!("https://example.com/{}", "a".repeat(4096)) })),
        "url exceeds 4096 bytes"
    );

    let servers: Map<String, Value> = (0..17)
        .map(|index| (format!("s{index}"), json!({ "command": "x" })))
        .collect();
    assert_eq!(
        parse(&serde_json::to_vec(&json!({ "mcpServers": servers })).unwrap()),
        Err("defines more than 16 MCP servers".into())
    );
    let servers: Map<String, Value> = (0..16)
        .map(|index| (format!("s{index}"), json!({ "command": "x" })))
        .collect();
    assert_eq!(parsed(json!({ "mcpServers": servers })).servers.len(), 16);

    let long = "n".repeat(129);
    let parsed =
        parsed(json!({ "mcpServers": { long: { "command": "x" }, "ok": { "command": "x" } } }));
    assert_eq!(parsed.servers.len(), 1);
    assert_eq!(
        parsed.notes,
        ["1 server name(s) longer than 128 bytes were skipped"]
    );
}

#[test]
fn malformed_files_give_an_error_and_never_panic() {
    assert_eq!(
        parse(b"{\n  \"mcpServers\": {,}\n}"),
        Err("invalid JSON at line 2 column 18".into())
    );
    assert_eq!(parse(b""), Err("invalid JSON at line 1 column 0".into()));
    assert_eq!(
        parse(b"\xff"),
        Err("invalid JSON at line 1 column 1".into())
    );
    assert_eq!(parse(b"[]"), Err("must be a JSON object".into()));
    assert_eq!(
        parse(br#"{"mcpServers": []}"#),
        Err("mcpServers must be an object".into())
    );
    assert_eq!(parse(b"{}"), Ok(Parsed::default()));
    // Deeply nested input stays within serde_json's recursion limit.
    let deep = format!("{}{}", "[".repeat(10_000), "]".repeat(10_000));
    assert!(parse(deep.as_bytes()).is_err());
}

#[test]
fn one_leading_byte_order_mark_is_dropped() {
    let file = br#"{"mcpServers": {"s": {"command": "x"}}}"#;
    let marked = [b"\xEF\xBB\xBF".as_slice(), file].concat();
    assert_eq!(parse(&marked), parse(file));
    assert_eq!(parse(&marked).unwrap().servers.len(), 1);
    // `JSON.parse` refuses a second mark, which is not JSON whitespace.
    let twice = [b"\xEF\xBB\xBF\xEF\xBB\xBF".as_slice(), file].concat();
    assert_eq!(parse(&twice), Err("invalid JSON at line 1 column 1".into()));
    // A mark anywhere else is not dropped.
    assert_eq!(
        parse(b" \xEF\xBB\xBF{}"),
        Err("invalid JSON at line 1 column 2".into())
    );
}

#[test]
fn templates_expand_as_the_reference_expands_them() {
    let environment = [
        ("TOKEN", "secret"),
        ("HOME", "/home/me"),
        ("EMPTY", ""),
        ("_A1", "x"),
    ];
    let lookup = |name: &str| {
        environment
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| OsStr::new(value))
    };
    let expand = |value: &str| expand(value, lookup).map(|value| value.into_string().unwrap());
    assert_eq!(expand("Bearer ${TOKEN}"), Ok("Bearer secret".into()));
    assert_eq!(expand("$TOKEN-$_A1!"), Ok("secret-x!".into()));
    assert_eq!(
        expand("${HOME}/bin:$HOME"),
        Ok("/home/me/bin:/home/me".into())
    );
    assert_eq!(expand("cost $$5 $!x"), Ok("cost $5 !x".into()));
    assert_eq!(
        expand("${not-a-name} ${1X}"),
        Ok("${not-a-name} ${1X}".into())
    );
    assert_eq!(expand("${TOKEN"), Ok("${TOKEN".into()));
    assert_eq!(expand("$ $1 $-"), Ok("$ $1 $-".into()));
    assert_eq!(expand("trailing $"), Ok("trailing $".into()));
    assert_eq!(expand("plain"), Ok("plain".into()));
    assert_eq!(expand("é$TOKENé"), Ok("ésecreté".into()));
    assert_eq!(expand("${MISSING}"), Err("MISSING".into()));
    assert_eq!(expand("a $MISSING b"), Err("MISSING".into()));
    // An empty variable counts as unset.
    assert_eq!(expand("${EMPTY}"), Err("EMPTY".into()));
}

#[test]
fn a_leading_tilde_names_the_home_directory() {
    let home = Some(Path::new("/home/me"));
    assert_eq!(expand_home("~", home), Some("/home/me".into()));
    assert_eq!(
        expand_home("~/bin/tool", home),
        Some("/home/me/bin/tool".into())
    );
    assert_eq!(expand_home("~other/x", home), Some("~other/x".into()));
    assert_eq!(expand_home("./~/x", home), Some("./~/x".into()));
    assert_eq!(expand_home("~/x", None), None);
    assert_eq!(expand_home("plain", None), Some("plain".into()));
}
