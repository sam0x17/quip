use super::super::tests::attached;
use super::*;
use quip_runtime::RuntimePaths;
use ratatui::{Terminal, backend::TestBackend};
use tokio::sync::mpsc;

fn screen(app: &mut App, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| {
            (0..width)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn pi_service_commands_explain_local_replacements() {
    let (tx, _rx) = mpsc::channel(4);
    let mut app = attached();
    for (command, expected) in [
        (
            "/share",
            "Use /export to save this chat as a self-contained HTML page",
        ),
        ("/bug", "https://github.com/sam0x17/quip/issues"),
        ("/login", "Quip doesn't sign in to providers."),
        ("/logout", "Sign out in Claude Code (`claude auth logout`)"),
    ] {
        app.command(command, &tx);
        assert!(app.status.is_empty(), "{command}: {}", app.status);
        let text = screen(&mut app, 200, 40);
        assert!(text.contains(expected), "{command}: {text}");
        assert!(!text.contains("unavailable in this build"), "{command}");
    }
    app.command("/pi-settings", &tx);
    assert_eq!(app.status, "Global settings are unavailable.");
}

struct Installed;

impl crate::settings::Source for Installed {
    fn open(&self, _paths: &RuntimePaths) -> Result<crate::settings::Snapshot, String> {
        Err("unused".into())
    }

    fn source_revision(&self, _paths: &RuntimePaths) -> Option<String> {
        Some("0123456789abcdef0123456789abcdef01234567".into())
    }
}

#[test]
fn changelog_reports_the_version_revision_and_commit_history() {
    let (tx, _rx) = mpsc::channel(4);
    let mut app = attached();
    app.command("/changelog", &tx);
    let text = screen(&mut app, 200, 40);
    assert!(
        text.contains(&format!("Quip {}", env!("CARGO_PKG_VERSION"))),
        "{text}"
    );
    assert!(text.contains("Source revision: unavailable"), "{text}");
    assert!(
        text.contains("https://github.com/sam0x17/quip/commits/main"),
        "{text}"
    );

    let mut app = attached();
    app.paths = Some(RuntimePaths::new("/sessions", "/config").unwrap());
    app.settings_source = Some(std::sync::Arc::new(Installed));
    app.command("/changelog", &tx);
    let text = screen(&mut app, 200, 40);
    assert!(
        text.contains("Source revision: 0123456789abcdef0123456789abcdef01234567"),
        "{text}"
    );
}

#[test]
fn login_names_each_provider_by_labels_then_where_credentials_come_from() {
    use quip_types::{CredentialSlot, ExternalProviderId, ProviderState, ProviderStatus};
    let app = attached();
    assert_eq!(
        login(None),
        "Claude: open a chat to see its status\nCodex: open a chat to see its status\nQuip \
         doesn't sign in to providers. It uses what Claude Code and Codex are configured with; see `quip provider show`."
    );
    let mut state = crate::app::tests::model_state(&app);
    assert!(login(Some(&state)).starts_with("Claude: not enabled\nCodex: not enabled\n"));
    state.providers = vec![ProviderStatus {
        provider_id: ExternalProviderId::Claude,
        state: ProviderState::Ready,
        code: String::new(),
        guidance: String::new(),
        credentials: vec![CredentialSlot {
            header: "authorization".into(),
            source: "ANTHROPIC_AUTH_TOKEN".into(),
            layer: "user settings env".into(),
        }],
        endpoint: "llm-gateway.example.com".into(),
    }];
    assert_eq!(
        login(Some(&state)),
        "Claude: ready (Bearer token from ANTHROPIC_AUTH_TOKEN, user settings env) via \
         llm-gateway.example.com\nCodex: not enabled\nQuip doesn't sign in to providers. It uses \
         what Claude Code and Codex are configured with; see `quip provider show`."
    );
    state.providers[0].state = ProviderState::Unavailable;
    state.providers[0].guidance = "Quip found no Claude credential it can use.".into();
    assert!(
        login(Some(&state))
            .starts_with("Claude: unavailable. Quip found no Claude credential it can use.\n")
    );
    // Codex gets its own line: a gateway's bearer, a local provider
    // without a credential, or why it is unusable.
    state.providers.push(ProviderStatus {
        provider_id: ExternalProviderId::Codex,
        state: ProviderState::Ready,
        code: String::new(),
        guidance: String::new(),
        credentials: vec![CredentialSlot {
            header: "authorization".into(),
            source: "experimental_bearer_token".into(),
            layer: "~/.codex/config.toml".into(),
        }],
        endpoint: "127.0.0.1".into(),
    });
    let text = login(Some(&state));
    assert!(
        text.contains(
            "\nCodex: ready (Bearer token from experimental_bearer_token, ~/.codex/config.toml) \
             via 127.0.0.1\n"
        ),
        "{text}"
    );
    state.providers[1].credentials.clear();
    state.providers[1].endpoint = "localhost".into();
    assert!(
        login(Some(&state)).contains("\nCodex: ready (no credential) via localhost\n"),
        "{}",
        login(Some(&state))
    );
    state.providers[1].state = ProviderState::Unavailable;
    state.providers[1].guidance = "Codex is signed in with ChatGPT.".into();
    assert!(
        login(Some(&state)).contains("\nCodex: unavailable. Codex is signed in with ChatGPT.\n"),
        "{}",
        login(Some(&state))
    );
}
