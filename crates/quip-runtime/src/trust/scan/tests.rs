use super::*;
use crate::trust::PathRef;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, os::unix::fs::symlink};
use tempfile::TempDir;

const SCRIPT: &str = "#!/bin/sh\nexit 0\n";

struct Fixture {
    _directory: TempDir,
    /// The canonical temporary directory.
    top: PathBuf,
    /// A Git project and the chat's working directory.
    root: PathBuf,
    home: PathBuf,
    config: PathBuf,
    /// An absolute `PATH` directory outside the project.
    bin: PathBuf,
    environment: Vec<(OsString, OsString)>,
    cache: IdentityCache,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let top = discovery_root(directory.path()).unwrap();
        let root = top.join("repo");
        let home = top.join("home");
        let config = top.join("config");
        let bin = top.join("bin");
        for path in [&root.join(".git"), &home, &config, &bin] {
            fs::create_dir_all(path).unwrap();
        }
        let environment = vec![
            ("HOME".into(), home.clone().into()),
            ("PATH".into(), bin.clone().into()),
            ("TOKEN".into(), "secret".into()),
            ("PWD".into(), "/elsewhere".into()),
        ];
        Self {
            _directory: directory,
            top,
            root,
            home,
            config,
            bin,
            environment,
            cache: IdentityCache::new(),
        }
    }

    fn set(&mut self, name: &str, value: Option<&OsStr>) {
        self.environment.retain(|(key, _)| key != name);
        if let Some(value) = value {
            self.environment.push((name.into(), value.into()));
        }
    }

    fn scan_at(&self, cwd: &Path) -> ProjectScan {
        scan_directory(
            &ScanInput {
                cwd,
                environment: &self.environment,
                config_dir: &self.config,
            },
            &self.cache,
        )
        .unwrap()
    }

    fn scan(&self) -> ProjectScan {
        self.scan_at(&self.root)
    }

    fn mcp(&self, file: impl AsRef<Path>, servers: Value) {
        write(
            &self.root.join(file),
            &serde_json::to_string(&json!({ "mcpServers": servers })).unwrap(),
        );
    }
}

fn write(path: &Path, text: &str) -> PathBuf {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    path.to_path_buf()
}

fn executable(path: &Path, text: &str) -> PathBuf {
    write(path, text);
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    path.to_path_buf()
}

fn resolved<'a>(scan: &'a ProjectScan, id: &str) -> &'a ResolvedEntry {
    let entry = scan
        .entry(id)
        .unwrap_or_else(|| panic!("no {id} in {scan:#?}"));
    entry
        .resolved()
        .unwrap_or_else(|| panic!("{id} is invalid: {entry:#?}"))
}

fn reason<'a>(scan: &'a ProjectScan, id: &str) -> &'a str {
    match &scan.entry(id).unwrap_or_else(|| panic!("no {id}")).state {
        EntryState::Invalid { reason } => reason,
        EntryState::Valid(resolved) => panic!("{id} is valid: {resolved:#?}"),
    }
}

/// The parts of a stdio endpoint, with the environment as a map.
fn stdio(
    resolved: &ResolvedEntry,
) -> (
    &Path,
    &[OsString],
    &Path,
    BTreeMap<String, OsString>,
    &[LaunchFile],
) {
    match &resolved.launch {
        ProjectLaunch::Mcp(McpEndpoint::Stdio {
            executable,
            args,
            cwd,
            environment,
            verify,
        }) => (
            executable,
            args,
            cwd,
            environment
                .iter()
                .map(|(key, value)| (key.to_string_lossy().into_owned(), value.clone()))
                .collect(),
            verify,
        ),
        other => panic!("not a stdio launch: {other:?}"),
    }
}

fn sha256(text: &str) -> String {
    Sha256::digest(text)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[test]
fn a_stdio_server_resolves_its_executable_and_referenced_files() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    executable(&root.join("server.sh"), SCRIPT);
    write(&root.join("data/notes.json"), "{}");
    fixture.mcp(
        ".quip/mcp.json",
        json!({ "notes": {
            "command": "./server.sh",
            "args": ["--stdio", "./data/notes.json", "--flag=1", "missing.js", "data", "my notes"],
            "env": { "TOKEN": "${TOKEN}", "MODE": "fast" },
        }}),
    );
    let scan = fixture.scan();
    assert_eq!(scan.discovery_root, *root);
    assert_eq!(scan.project_base, *root);
    assert!(scan.diagnostics.is_empty(), "{:?}", scan.diagnostics);
    assert!(!scan.truncated);
    let entry = scan.entry("mcp/notes").unwrap();
    assert_eq!(
        (
            entry.kind,
            entry.name.as_str(),
            entry.source.as_str(),
            entry.summary.as_str()
        ),
        (
            ResourceKind::McpStdio,
            "notes",
            ".quip/mcp.json",
            "./server.sh --stdio ./data/notes.json --flag=1 missing.js data \"my notes\""
        )
    );
    let resolved = resolved(&scan, "mcp/notes");
    // A command with a `/` is not looked up in `PATH`.
    assert_eq!(resolved.bare_command, None);
    assert_eq!(
        resolved.executable,
        Some(FileRef {
            launch: PathRef::Project("server.sh".into()),
            path: PathRef::Project("server.sh".into()),
            sha256: sha256(SCRIPT),
            size: SCRIPT.len() as u64,
        })
    );
    assert_eq!(
        resolved.referenced,
        [FileRef {
            launch: PathRef::Project("data/notes.json".into()),
            path: PathRef::Project("data/notes.json".into()),
            sha256: sha256("{}"),
            size: 2,
        }]
    );
    assert_eq!(
        resolved.executable_digest.as_deref(),
        Some(identity::digest(resolved.executable.as_ref().unwrap()).as_str())
    );
    assert_eq!(
        resolved.referenced_digest,
        identity::digest(&resolved.referenced)
    );

    let (executable, args, cwd, environment, verify) = stdio(resolved);
    assert_eq!(executable, root.join("server.sh"));
    assert_eq!(
        args,
        [
            "--stdio",
            "./data/notes.json",
            "--flag=1",
            "missing.js",
            "data",
            "my notes"
        ]
        .map(OsString::from)
    );
    assert_eq!(cwd, root);
    assert_eq!(environment["TOKEN"], "secret");
    assert_eq!(environment["MODE"], "fast");
    assert_eq!(environment["PWD"], root.as_os_str());
    assert_eq!(environment["HOME"], fixture.home.as_os_str());
    assert_eq!(
        verify
            .iter()
            .map(|file| file.path.clone())
            .collect::<Vec<_>>(),
        [root.join("server.sh"), root.join("data/notes.json")]
    );
    // The host accepts the launch: the first file is the executable and the
    // other is an argument joined to the working directory.
    let ProjectLaunch::Mcp(endpoint) = &resolved.launch else {
        panic!("not an MCP launch");
    };
    McpSession::new("notes".into(), endpoint.clone()).unwrap();
    // The environment never reaches debug output.
    assert!(!format!("{resolved:?}").contains("secret"));

    assert_eq!(
        scan.manifest().collect::<Vec<_>>(),
        [("mcp/notes", resolved.entry_digest.as_str())]
    );
    assert_eq!(
        scan.manifest_digest,
        identity::manifest_digest([("mcp/notes", resolved.entry_digest.as_str())].into_iter())
    );
}

/// `target` relative to the test process's working directory, which a
/// relative `PATH` entry is resolved against.
fn relative_to_cwd(target: &Path) -> PathBuf {
    let cwd = fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
    let levels = cwd
        .components()
        .filter(|component| matches!(component, Component::Normal(_)))
        .count();
    let mut relative: PathBuf = std::iter::repeat_n("..", levels).collect();
    relative.push(target.strip_prefix("/").unwrap());
    relative
}

#[test]
fn only_absolute_path_entries_are_searched() {
    let entries = |path: &str| {
        absolute_entries(OsStr::new(path))
            .map(|directory| directory.to_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        entries(":.:relative:/usr/bin::../up:./bin:/opt/b/./c:"),
        ["/usr/bin", "/opt/b/./c"]
    );
    assert!(entries("").is_empty());
    assert!(entries(".:..:bin").is_empty());
}

#[test]
fn a_bare_command_is_found_only_in_absolute_path_entries() {
    let mut fixture = Fixture::new();
    let root = fixture.root.clone();
    executable(&root.join("tools/tool"), SCRIPT);
    let system = executable(&fixture.bin.join("tool"), "#!/bin/sh\nexit 1\n");
    fixture.mcp(".quip/mcp.json", json!({ "t": { "command": "tool" } }));
    // A relative entry that leads from this process's working directory to
    // the project's own `tool`, which a search of it would find.
    let relative = relative_to_cwd(&root.join("tools"));
    assert!(relative.is_relative() && executable_file(&relative.join("tool")));
    let path = format!(":.:{}:{}", relative.display(), fixture.bin.display());
    fixture.set("PATH", Some(OsStr::new(&path)));
    let scan = fixture.scan();
    let found = resolved(&scan, "mcp/t");
    assert_eq!(stdio(found).0, system);
    assert_eq!(found.bare_command.as_deref(), Some("tool"));
    assert_eq!(
        found.executable.as_ref().unwrap().path,
        PathRef::Absolute(system.to_str().unwrap().into())
    );

    let path = format!(":.:{}", relative.display());
    fixture.set("PATH", Some(OsStr::new(&path)));
    assert_eq!(
        reason(&fixture.scan(), "mcp/t"),
        "command tool was not found in this chat's PATH"
    );

    // A candidate without an execute bit is passed over, as execvp does.
    let first = fixture.top.join("first");
    write(&first.join("tool"), SCRIPT);
    let path = format!("{}:{}", first.display(), fixture.bin.display());
    fixture.set("PATH", Some(OsStr::new(&path)));
    assert_eq!(stdio(resolved(&fixture.scan(), "mcp/t")).0, system);

    fixture.set("PATH", None);
    assert_eq!(
        reason(&fixture.scan(), "mcp/t"),
        "captured environment has no PATH"
    );
}

#[test]
fn working_directories_and_home_paths_resolve_as_the_reference_resolves_them() {
    let mut fixture = Fixture::new();
    let root = fixture.root.clone();
    let home = fixture.home.clone();
    executable(&root.join("tools/run.sh"), SCRIPT);
    executable(&home.join("bin/tool"), SCRIPT);
    fs::create_dir_all(home.join("work")).unwrap();
    write(&home.join("conf.json"), "{}");
    fixture.mcp(
        ".quip/mcp.json",
        json!({
            "relative": { "command": "./run.sh", "cwd": "tools" },
            "dotted": { "command": "./tools/run.sh", "cwd": "tools/.." },
            "home": { "command": "~/bin/tool", "cwd": "~/work", "args": ["~/conf.json", "~"] },
            "missing": { "command": "./run.sh", "cwd": "missing" },
            "notexec": { "command": "./tools" },
        }),
    );
    fixture.mcp(
        compat_path(COMPAT_MCP),
        json!({ "gone": { "command": "./run.sh", "cwd": Path::new(compat::PROJECT_DIR).join("gone") } }),
    );
    let scan = fixture.scan();
    let (executable, _, cwd, environment, _) = stdio(resolved(&scan, "mcp/relative"));
    assert_eq!(
        (executable, cwd),
        (
            root.join("tools/run.sh").as_path(),
            root.join("tools").as_path()
        )
    );
    assert_eq!(environment["PWD"], root.join("tools").as_os_str());
    assert_eq!(stdio(resolved(&scan, "mcp/dotted")).2, root);

    let home_entry = resolved(&scan, "mcp/home");
    let (executable, args, cwd, _, verify) = stdio(home_entry);
    assert_eq!(executable, home.join("bin/tool"));
    assert_eq!(cwd, home.join("work"));
    assert_eq!(
        args,
        [
            home.join("conf.json").into_os_string(),
            home.clone().into_os_string()
        ]
    );
    // The home directory is outside the project, so its files are not hashed.
    assert_eq!(verify.len(), 1);
    assert!(home_entry.referenced.is_empty());
    assert_eq!(
        home_entry.executable.as_ref().unwrap().launch,
        PathRef::Absolute(home.join("bin/tool").to_str().unwrap().into())
    );

    assert_eq!(
        reason(&scan, "mcp/missing"),
        format!(
            "working directory {} is not a directory",
            root.join("missing").display()
        )
    );
    assert_eq!(
        reason(&scan, "mcp/notexec"),
        "command ./tools is not an executable file"
    );
    // A directory in the legacy project directory shows by its label.
    assert_eq!(
        reason(&scan, "mcp/gone"),
        "working directory legacy project directory/gone is not a directory"
    );

    fixture.set("HOME", None);
    assert_eq!(
        reason(&fixture.scan(), "mcp/home"),
        "captured environment has no HOME"
    );
}

#[test]
fn the_project_base_is_the_nearest_folder_with_a_git_entry() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    let sub = root.join("sub");
    executable(&sub.join("server.sh"), SCRIPT);
    write(
        &sub.join(".quip/mcp.json"),
        r#"{"mcpServers": {"s": {"command": "./server.sh"}}}"#,
    );
    let scan = fixture.scan_at(&sub);
    assert_eq!(
        (scan.discovery_root.as_path(), scan.project_base.as_path()),
        (sub.as_path(), root.as_path())
    );
    assert_eq!(
        resolved(&scan, "mcp/s").executable.as_ref().unwrap().path,
        PathRef::Project("sub/server.sh".into())
    );

    // A worktree checkout has a `.git` file.
    let worktree = fixture.top.join("worktree");
    write(&worktree.join(".git"), "gitdir: /elsewhere\n");
    fs::create_dir_all(worktree.join("a/b")).unwrap();
    assert_eq!(project_base(&worktree.join("a/b")), worktree);
    // Without one, the discovery root is the base.
    let plain = fixture.top.join("plain");
    fs::create_dir_all(&plain).unwrap();
    assert_eq!(project_base(&plain), plain);
}

#[test]
fn identical_files_in_another_checkout_have_identical_digests() {
    let fixture = Fixture::new();
    let copies = [fixture.root.clone(), fixture.top.join("worktrees/child")];
    let digests: Vec<_> = copies
        .iter()
        .map(|checkout| {
            fs::create_dir_all(checkout.join(".git")).unwrap();
            executable(&checkout.join("sub/server.sh"), SCRIPT);
            write(&checkout.join("sub/lib.js"), "module.exports = 1;\n");
            write(
                &checkout.join("sub/.quip/mcp.json"),
                r#"{"mcpServers": {"s": {"command": "./server.sh", "args": ["lib.js"]}}}"#,
            );
            let scan = fixture.scan_at(&checkout.join("sub"));
            let resolved = resolved(&scan, "mcp/s");
            assert_eq!(resolved.referenced.len(), 1);
            (resolved.entry_digest.clone(), scan.manifest_digest.clone())
        })
        .collect();
    assert_eq!(digests[0], digests[1]);
}

#[test]
fn referenced_files_are_those_inside_the_project_base() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    executable(&root.join("server.sh"), SCRIPT);
    write(&root.join("a.js"), "a");
    let outside = write(&fixture.top.join("outside/b.js"), "b");
    symlink(&outside, root.join("link-out.js")).unwrap();
    symlink(root.join("a.js"), fixture.top.join("outside/link-in.js")).unwrap();
    let link_in = fixture.top.join("outside/link-in.js");
    fixture.mcp(
        ".quip/mcp.json",
        json!({ "s": {
            "command": "./server.sh",
            "args": ["./a.js", outside, "link-out.js", "a.js", link_in, "."],
        }}),
    );
    let scan = fixture.scan();
    let resolved = resolved(&scan, "mcp/s");
    assert_eq!(
        resolved
            .referenced
            .iter()
            .map(|file| (file.launch.clone(), file.path.clone()))
            .collect::<Vec<_>>(),
        [
            (
                PathRef::Project("a.js".into()),
                PathRef::Project("a.js".into())
            ),
            (
                PathRef::Absolute(link_in.to_str().unwrap().into()),
                PathRef::Project("a.js".into())
            ),
        ],
        "a.js once, and a link from outside that leads inside"
    );

    let args: Vec<_> = (0..9)
        .map(|index| {
            write(&root.join(format!("f{index}")), "x");
            format!("f{index}")
        })
        .collect();
    fixture.mcp(
        ".quip/mcp.json",
        json!({ "s": { "command": "./server.sh", "args": args } }),
    );
    assert_eq!(
        reason(&fixture.scan(), "mcp/s"),
        "arguments name more than 8 project files"
    );
}

#[test]
fn environment_templates_are_hashed_as_written() {
    let mut fixture = Fixture::new();
    executable(&fixture.root.join("server.sh"), SCRIPT);
    fixture.mcp(
        ".quip/mcp.json",
        json!({ "s": { "command": "./server.sh", "env": { "AUTH": "Bearer ${TOKEN}" } } }),
    );
    let first = fixture.scan();
    fixture.set("TOKEN", Some(OsStr::new("rotated")));
    let second = fixture.scan();
    let (a, b) = (resolved(&first, "mcp/s"), resolved(&second, "mcp/s"));
    assert_eq!(a.definition_digest, b.definition_digest);
    assert_eq!(a.entry_digest, b.entry_digest);
    assert_eq!(stdio(a).3["AUTH"], "Bearer secret");
    assert_eq!(stdio(b).3["AUTH"], "Bearer rotated");

    fixture.mcp(
        ".quip/mcp.json",
        json!({ "s": { "command": "./server.sh", "env": { "AUTH": "Token ${TOKEN}" } } }),
    );
    assert_ne!(
        resolved(&fixture.scan(), "mcp/s").definition_digest,
        a.definition_digest
    );

    fixture.mcp(
        ".quip/mcp.json",
        json!({ "s": { "command": "./server.sh", "env": { "AUTH": "${MISSING}" } } }),
    );
    assert_eq!(
        reason(&fixture.scan(), "mcp/s"),
        "environment variable MISSING is not set in this chat's environment"
    );
}

#[test]
fn each_digest_follows_its_own_part() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    executable(&root.join("server.sh"), SCRIPT);
    write(&root.join("lib.js"), "1");
    let definition = |args: &[&str]| json!({ "s": { "command": "./server.sh", "args": args } });
    fixture.mcp(".quip/mcp.json", definition(&["lib.js"]));
    let base = resolved(&fixture.scan(), "mcp/s").clone();

    executable(&root.join("server.sh"), "#!/bin/sh\nexit 2\n");
    let scan = fixture.scan();
    let changed = resolved(&scan, "mcp/s");
    assert_eq!(changed.definition_digest, base.definition_digest);
    assert_eq!(changed.referenced_digest, base.referenced_digest);
    assert_ne!(changed.executable_digest, base.executable_digest);
    assert_ne!(changed.entry_digest, base.entry_digest);
    executable(&root.join("server.sh"), SCRIPT);

    write(&root.join("lib.js"), "2");
    let scan = fixture.scan();
    let changed = resolved(&scan, "mcp/s");
    assert_eq!(changed.executable_digest, base.executable_digest);
    assert_ne!(changed.referenced_digest, base.referenced_digest);
    assert_ne!(changed.entry_digest, base.entry_digest);
    write(&root.join("lib.js"), "1");

    fixture.mcp(".quip/mcp.json", definition(&["lib.js", "--verbose"]));
    let scan = fixture.scan();
    let changed = resolved(&scan, "mcp/s");
    assert_ne!(changed.definition_digest, base.definition_digest);
    assert_eq!(changed.executable_digest, base.executable_digest);
    assert_ne!(changed.entry_digest, base.entry_digest);

    // Fields outside the definition leave every digest alone.
    fixture.mcp(
        ".quip/mcp.json",
        json!({ "s": { "command": "./server.sh", "args": ["lib.js"], "description": "d", "timeout": 60, "enabled": true } }),
    );
    let scan = fixture.scan();
    assert_eq!(resolved(&scan, "mcp/s").entry_digest, base.entry_digest);
}

#[test]
fn a_quip_server_hides_a_legacy_server_of_the_same_name() {
    let fixture = Fixture::new();
    executable(&fixture.root.join("server.sh"), SCRIPT);
    fixture.mcp(
        ".quip/mcp.json",
        json!({ "notes": { "command": "./server.sh", "args": ["quip"] }, "off": { "command": "x", "enabled": false } }),
    );
    fixture.mcp(
        compat_path(COMPAT_MCP),
        json!({
            "notes": { "command": "./server.sh", "args": ["legacy"] },
            "off": { "command": "./server.sh" },
            "other": { "url": "https://example.com/mcp" },
        }),
    );
    let scan = fixture.scan();
    assert_eq!(
        scan.entries
            .iter()
            .map(|entry| (entry.id.as_str(), entry.source.as_str()))
            .collect::<Vec<_>>(),
        [
            ("mcp/notes", ".quip/mcp.json"),
            ("mcp/other", "legacy project directory/mcp.json")
        ]
    );
    assert_eq!(
        stdio(resolved(&scan, "mcp/notes")).1,
        [OsString::from("quip")]
    );
    assert_eq!(
        scan.diagnostics,
        [
            "legacy project directory/mcp.json: server \"notes\" is hidden by .quip/mcp.json",
            "legacy project directory/mcp.json: server \"off\" is hidden by .quip/mcp.json",
        ]
    );
}

#[test]
fn quips_own_configuration_directory_is_not_a_project_folder() {
    let mut fixture = Fixture::new();
    // The chat runs in the home directory, whose `.quip` is the
    // configuration directory.
    let home = fixture.home.clone();
    fixture.config = home.join(".quip");
    executable(&home.join("server.sh"), SCRIPT);
    for file in [PathBuf::from(".quip/mcp.json"), compat_path(COMPAT_MCP)] {
        write(
            &home.join(file),
            r#"{"mcpServers": {"s": {"command": "./server.sh"}}}"#,
        );
    }
    let scan = fixture.scan_at(&home);
    assert_eq!(
        scan.entries
            .iter()
            .map(|entry| entry.source.as_str())
            .collect::<Vec<_>>(),
        [compat_shown(COMPAT_MCP)],
        "the compatible agent directory is a folder below the legacy project directory in the \
         home directory, so the home directory's legacy mcp.json is a project file"
    );
    // A configuration directory elsewhere leaves the folder's own `.quip`.
    fixture.config = fixture.top.join("config");
    assert_eq!(fixture.scan_at(&home).entries[0].source, ".quip/mcp.json");
}

#[test]
fn legacy_project_files_quip_does_not_use_are_reported() {
    let fixture = Fixture::new();
    write(&fixture.root.join(compat_path(COMPAT_SETTINGS)), "{}");
    write(
        &fixture
            .root
            .join(compat_path(COMPAT_EXTENSIONS))
            .join("tool.ts"),
        "export {}",
    );
    let scan = fixture.scan();
    assert!(scan.entries.is_empty());
    assert_eq!(
        scan.diagnostics,
        [
            "legacy project directory/settings.json: legacy project settings are not used",
            "legacy project directory/extensions: TypeScript extensions are not supported",
        ]
    );
}

#[test]
fn an_executable_too_large_to_hash_is_invalid() {
    let fixture = Fixture::new();
    let path = fixture.root.join("huge");
    let file = fs::File::create(&path).unwrap();
    file.set_len(MAX_EXECUTABLE_BYTES + 1).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    fixture.mcp(".quip/mcp.json", json!({ "s": { "command": "./huge" } }));
    assert_eq!(
        reason(&fixture.scan(), "mcp/s"),
        format!("{} is too large to verify", path.display())
    );
}

#[test]
fn http_servers_have_no_executable_and_no_credentials() {
    let fixture = Fixture::new();
    fixture.mcp(
        ".quip/mcp.json",
        json!({
            "docs": { "url": "https://example.com/mcp" },
            "auth": { "url": "https://example.com/mcp", "headers": { "Authorization": "Bearer ${TOKEN}" } },
            "Bad.Name": { "url": "https://example.com/mcp" },
        }),
    );
    let scan = fixture.scan();
    let docs = scan.entry("mcp/docs").unwrap();
    assert_eq!(
        (docs.kind, docs.summary.as_str()),
        (ResourceKind::McpHttp, "https://example.com/mcp")
    );
    let resolved = docs.resolved().unwrap();
    assert!(resolved.executable.is_none() && resolved.executable_digest.is_none());
    assert!(resolved.referenced.is_empty());
    assert!(matches!(
        &resolved.launch,
        ProjectLaunch::Mcp(McpEndpoint::Http { url, bearer_token: None }) if url == "https://example.com/mcp"
    ));
    assert_eq!(
        reason(&scan, "mcp/auth"),
        "define authenticated servers in ~/.quip/settings.toml"
    );
    assert_eq!(scan.entry("mcp/auth").unwrap().kind, ResourceKind::McpHttp);
    assert_eq!(reason(&scan, "mcp/Bad.Name"), mcp_config::NAME_REASON);
    assert_eq!(
        scan.manifest().map(|(id, _)| id).collect::<Vec<_>>(),
        ["mcp/docs"],
        "invalid entries are not in the manifest"
    );
}

#[test]
fn an_http_summary_hides_what_the_url_carries_as_the_mcp_manager_does() {
    let fixture = Fixture::new();
    let shown = |url: &str| {
        crate::mcp::view::target(&crate::settings::McpServerSettings::StreamableHttp {
            enabled: true,
            url: url.into(),
            auth: None,
            connection_scope: Default::default(),
        })
    };
    // The MCP client refuses userinfo, so this entry can never start, but
    // its summary is still displayed.
    let userinfo = "https://user:secret@host.example/mcp?token=abc";
    let keyed = "https://host.example/mcp?token=abc&mode=x";
    fixture.mcp(
        ".quip/mcp.json",
        json!({ "userinfo": { "url": userinfo }, "keyed": { "url": keyed } }),
    );
    let scan = fixture.scan();
    let entry = scan.entry("mcp/userinfo").unwrap();
    assert_eq!(entry.summary, "https://host.example/mcp?token=…");
    assert_eq!(entry.summary, shown(userinfo));
    assert!(entry.resolved().is_none());
    let entry = scan.entry("mcp/keyed").unwrap();
    assert_eq!(entry.summary, "https://host.example/mcp?token=…&mode=…");
    assert_eq!(entry.summary, shown(keyed));

    // The server is reached at the URL as written, and a decision binds to
    // it, so a changed key changes the entry although its summary does not.
    let resolved = entry.resolved().unwrap();
    assert!(matches!(
        &resolved.launch,
        ProjectLaunch::Mcp(McpEndpoint::Http { url, .. }) if url == keyed
    ));
    let digest = resolved.entry_digest.clone();
    fixture.mcp(
        ".quip/mcp.json",
        json!({ "keyed": { "url": keyed.replace("abc", "abd") } }),
    );
    let scan = fixture.scan();
    let entry = scan.entry("mcp/keyed").unwrap();
    assert_eq!(entry.summary, "https://host.example/mcp?token=…&mode=…");
    assert_ne!(entry.resolved().unwrap().entry_digest, digest);
}

#[test]
fn unreadable_and_malformed_files_give_diagnostics() {
    let fixture = Fixture::new();
    write(&fixture.root.join(".quip/mcp.json"), "{\"mcpServers\": ");
    fs::create_dir_all(fixture.root.join(compat_path(COMPAT_MCP))).unwrap();
    let scan = fixture.scan();
    assert!(scan.entries.is_empty());
    assert_eq!(
        scan.diagnostics,
        [
            ".quip/mcp.json: invalid JSON at line 1 column 15".to_owned(),
            "legacy project directory/mcp.json: is not a regular file".to_owned(),
        ]
    );
    assert_eq!(
        scan.manifest_digest,
        identity::manifest_digest(std::iter::empty())
    );

    write(
        &fixture.root.join(".quip/mcp.json"),
        &" ".repeat(256 * 1024 + 1),
    );
    fs::remove_dir(fixture.root.join(compat_path(COMPAT_MCP))).unwrap();
    write(
        &fixture.root.join(compat_path(COMPAT_MCP)),
        r#"{"mcpServers": {"o": {}, "e": {"command": "\u001b[31m"}}}"#,
    );
    let scan = fixture.scan();
    assert_eq!(
        scan.diagnostics,
        [
            ".quip/mcp.json: exceeds 256 KiB".to_owned(),
            "legacy project directory/mcp.json: server \"o\": project overrides of global servers are not supported; the global server is unchanged".to_owned(),
        ]
    );
    // A summary is display-safe.
    assert_eq!(scan.entry("mcp/e").unwrap().summary, "\u{fffd}[31m");
}

#[test]
fn a_quip_or_legacy_directory_that_is_a_file_holds_nothing_and_is_not_reported() {
    let fixture = Fixture::new();
    write(&fixture.root.join(".quip"), "a file");
    write(&fixture.root.join(compat::PROJECT_DIR), "a file");
    let scan = fixture.scan();
    assert!(scan.entries.is_empty(), "{:?}", scan.entries);
    assert!(scan.diagnostics.is_empty(), "{:?}", scan.diagnostics);

    // A link to a file is the same, as is a `.quip` that leads to one.
    fs::remove_file(fixture.root.join(".quip")).unwrap();
    let file = write(&fixture.top.join("file"), "");
    symlink(&file, fixture.root.join(".quip")).unwrap();
    let scan = fixture.scan();
    assert!(scan.diagnostics.is_empty(), "{:?}", scan.diagnostics);

    // Inside a real `.quip`, an `extensions` that is not a directory is
    // still reported.
    fs::remove_file(fixture.root.join(".quip")).unwrap();
    fs::create_dir(fixture.root.join(".quip")).unwrap();
    symlink(&file, fixture.root.join(".quip/extensions")).unwrap();
    assert_eq!(
        fixture.scan().diagnostics,
        [".quip/extensions: is not a directory"]
    );
}

#[test]
fn a_working_directory_that_cannot_be_opened_is_an_error() {
    let fixture = Fixture::new();
    let scan = |cwd: &Path| {
        scan_directory(
            &ScanInput {
                cwd,
                environment: &fixture.environment,
                config_dir: &fixture.config,
            },
            &fixture.cache,
        )
        .map(|_| ())
    };
    assert_eq!(scan(Path::new("relative")), Err(ScanError::Relative));
    assert_eq!(
        scan(&fixture.top.join("missing")),
        Err(ScanError::Unreadable(io::ErrorKind::NotFound))
    );
    let file = write(&fixture.top.join("file"), "");
    assert!(matches!(scan(&file), Err(ScanError::Unreadable(_))));
}

#[test]
fn the_discovery_root_is_canonical() {
    let fixture = Fixture::new();
    let link = fixture.top.join("link");
    symlink(&fixture.root, &link).unwrap();
    assert_eq!(discovery_root(&link).unwrap(), fixture.root);
    assert_eq!(
        discovery_root(&fixture.root.join("../repo/./")).unwrap(),
        fixture.root
    );
    // On a case-insensitive volume, the on-disk case names the folder.
    let project = fixture.top.join("Project");
    fs::create_dir(&project).unwrap();
    let other_case = fixture.top.join("project");
    if fs::metadata(&other_case).is_ok() {
        assert_eq!(discovery_root(&other_case).unwrap(), project);
    }
}

fn extension(fixture: &Fixture, name: &str) -> PathBuf {
    executable(&fixture.root.join(".quip/extensions").join(name), SCRIPT)
}

#[test]
fn executables_in_the_extensions_directory_are_extensions() {
    let fixture = Fixture::new();
    let root = &fixture.root;
    let lint = extension(&fixture, "lint");
    let outside = executable(&fixture.top.join("tools/fmt"), "#!/bin/sh\nexit 3\n");
    symlink(&outside, root.join(".quip/extensions/fmt")).unwrap();
    extension(&fixture, ".hidden");
    extension(&fixture, "My_Tool");
    extension(&fixture, "-dash");
    write(&root.join(".quip/extensions/README.md"), "not executable");
    fs::create_dir_all(root.join(".quip/extensions/support")).unwrap();
    symlink(root.join("missing"), root.join(".quip/extensions/broken")).unwrap();
    let scan = fixture.scan();
    assert!(scan.diagnostics.is_empty(), "{:?}", scan.diagnostics);
    assert_eq!(
        scan.entries
            .iter()
            .map(|entry| (entry.id.as_str(), entry.resolved().is_some()))
            .collect::<Vec<_>>(),
        [
            ("extension/-dash", false),
            ("extension/My_Tool", false),
            ("extension/fmt", true),
            ("extension/lint", true),
        ]
    );
    let reason_text = "extension file names use 1 to 32 lowercase letters, digits, or hyphens and start with a letter or digit";
    assert_eq!(reason(&scan, "extension/My_Tool"), reason_text);
    assert_eq!(reason(&scan, "extension/-dash"), reason_text);

    let entry = scan.entry("extension/lint").unwrap();
    assert_eq!(
        (
            entry.kind,
            entry.name.as_str(),
            entry.source.as_str(),
            entry.summary.as_str()
        ),
        (
            ResourceKind::Extension,
            "lint",
            ".quip/extensions/lint",
            ".quip/extensions/lint"
        )
    );
    let lint_entry = entry.resolved().unwrap();
    assert_eq!(
        lint_entry.executable,
        Some(FileRef {
            launch: PathRef::Project(".quip/extensions/lint".into()),
            path: PathRef::Project(".quip/extensions/lint".into()),
            sha256: sha256(SCRIPT),
            size: SCRIPT.len() as u64,
        })
    );
    assert!(lint_entry.referenced.is_empty());
    assert!(matches!(
        &lint_entry.launch,
        ProjectLaunch::Extension(file) if file.path == lint && file.identity.path == lint
    ));
    // A symlinked extension starts by its own path and is verified against
    // the file it leads to.
    let fmt = resolved(&scan, "extension/fmt");
    assert_eq!(
        fmt.executable
            .as_ref()
            .map(|file| (&file.launch, &file.path)),
        Some((
            &PathRef::Project(".quip/extensions/fmt".into()),
            &PathRef::Absolute(outside.to_str().unwrap().into())
        ))
    );
    assert_eq!(
        scan.manifest().map(|(id, _)| id).collect::<Vec<_>>(),
        ["extension/fmt", "extension/lint"]
    );
}

#[test]
fn names_that_hold_control_characters_are_shown_escaped() {
    let fixture = Fixture::new();
    extension(&fixture, "a\u{1b}[2Jb");
    write(
        &fixture.root.join(".quip/mcp.json"),
        r#"{"mcpServers": {"a\u001b[2Jb": {"command": "x"}, "c\\u{1b}": {"command": "x"}}}"#,
    );
    let scan = fixture.scan();
    assert!(scan.diagnostics.is_empty(), "{:?}", scan.diagnostics);
    let shown: Vec<_> = scan
        .entries
        .iter()
        .map(|entry| {
            (
                entry.id.as_str(),
                entry.name.as_str(),
                entry.source.as_str(),
                entry.summary.as_str(),
            )
        })
        .collect();
    assert_eq!(
        shown,
        [
            (
                "extension/a\\u{1b}[2Jb",
                "a\\u{1b}[2Jb",
                ".quip/extensions/a\\u{1b}[2Jb",
                ".quip/extensions/a\\u{1b}[2Jb",
            ),
            ("mcp/a\\u{1b}[2Jb", "a\\u{1b}[2Jb", ".quip/mcp.json", ""),
            // A backslash is escaped too, so no name reads as another.
            ("mcp/c\\\\u{1b}", "c\\\\u{1b}", ".quip/mcp.json", ""),
        ]
    );
    for entry in &scan.entries {
        assert!(entry.resolved().is_none(), "{entry:?}");
        for text in [&entry.id, &entry.name, &entry.source, &entry.summary] {
            assert!(!text.chars().any(char::is_control), "{text:?}");
        }
    }
}

#[test]
fn an_extension_digest_follows_its_executable_and_not_its_checkout() {
    let fixture = Fixture::new();
    let path = extension(&fixture, "lint");
    let before = resolved(&fixture.scan(), "extension/lint").clone();
    executable(&path, "#!/bin/sh\nexit 9\n");
    let scan = fixture.scan();
    let after = resolved(&scan, "extension/lint");
    assert_eq!(after.definition_digest, before.definition_digest);
    assert_ne!(after.entry_digest, before.entry_digest);

    let checkout = fixture.top.join("worktrees/child");
    fs::create_dir_all(checkout.join(".git")).unwrap();
    executable(
        &checkout.join(".quip/extensions/lint"),
        "#!/bin/sh\nexit 9\n",
    );
    assert_eq!(
        resolved(&fixture.scan_at(&checkout), "extension/lint").entry_digest,
        after.entry_digest
    );
}

#[test]
fn an_extensions_directory_has_limits() {
    let fixture = Fixture::new();
    let directory = fixture.root.join(".quip/extensions");
    for index in 0..MAX_EXTENSIONS {
        extension(&fixture, &format!("e{index:02}"));
    }
    executable(&fixture.root.join("server.sh"), SCRIPT);
    fixture.mcp(
        ".quip/mcp.json",
        json!({ "s": { "command": "./server.sh" } }),
    );
    let scan = fixture.scan();
    assert_eq!(scan.entries.len(), MAX_EXTENSIONS + 1);
    assert_eq!(scan.manifest().count(), MAX_EXTENSIONS + 1);

    extension(&fixture, "e32");
    let scan = fixture.scan();
    assert_eq!(
        scan.entries
            .iter()
            .map(|entry| entry.id.as_str())
            .collect::<Vec<_>>(),
        ["mcp/s"]
    );
    assert_eq!(
        scan.diagnostics,
        [".quip/extensions: holds more than 32 executables; no project extension is used"]
    );

    for index in 0..=MAX_EXTENSIONS {
        fs::remove_file(directory.join(format!("e{index:02}"))).unwrap();
    }
    extension(&fixture, "kept");
    for index in 0..MAX_DIRECTORY_ENTRIES {
        fs::File::create(directory.join(format!("plain{index}"))).unwrap();
    }
    assert_eq!(
        fixture.scan().diagnostics,
        [".quip/extensions: holds more than 4096 entries; no project extension is used"]
    );

    fs::remove_dir_all(&directory).unwrap();
    write(&directory, "a file");
    assert_eq!(
        fixture.scan().diagnostics,
        [".quip/extensions: is not a directory"]
    );

    let huge = fixture.root.join(".quip/huge");
    fs::remove_file(&directory).unwrap();
    fs::create_dir(&directory).unwrap();
    let file = fs::File::create(&huge).unwrap();
    file.set_len(MAX_EXECUTABLE_BYTES + 1).unwrap();
    fs::set_permissions(&huge, fs::Permissions::from_mode(0o755)).unwrap();
    symlink(&huge, directory.join("huge")).unwrap();
    assert_eq!(
        reason(&fixture.scan(), "extension/huge"),
        format!("{} is too large to verify", huge.display())
    );
}

#[test]
fn quips_configuration_directory_defines_no_extensions() {
    let mut fixture = Fixture::new();
    let home = fixture.home.clone();
    fixture.config = home.join(".quip");
    executable(&home.join(".quip/extensions/lint"), SCRIPT);
    assert!(fixture.scan_at(&home).entries.is_empty());
    fixture.config = fixture.top.join("config");
    assert_eq!(fixture.scan_at(&home).entries[0].id, "extension/lint");
}
