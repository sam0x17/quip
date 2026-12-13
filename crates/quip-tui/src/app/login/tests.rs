use super::*;
use crate::app::tests::{attached, key, model_state};
use crate::network::Update;
use crossterm::event::Event;
use quip_types::{CredentialSlot, ProviderCheckLine, ProviderField};

const WIDTH: u16 = 100;

fn slot(header: &str, source: &str, layer: &str) -> CredentialSlot {
    CredentialSlot {
        header: header.into(),
        source: source.into(),
        layer: layer.into(),
    }
}

fn status(
    provider_id: ExternalProviderId,
    state: ProviderState,
    code: &str,
    guidance: &str,
    credentials: Vec<CredentialSlot>,
) -> ProviderStatus {
    ProviderStatus {
        provider_id,
        state,
        code: code.into(),
        guidance: guidance.into(),
        credentials,
        endpoint: if state == ProviderState::Ready {
            "api.anthropic.com".into()
        } else {
            String::new()
        },
        transport: None,
    }
}

/// Claude ready with a key from the shell.
fn claude_env() -> ProviderStatus {
    status(
        ExternalProviderId::Claude,
        ProviderState::Ready,
        "",
        "",
        vec![slot("x-api-key", "ANTHROPIC_API_KEY", "environment")],
    )
}

/// Codex signed in with ChatGPT, which Quip can't use.
fn codex_chatgpt() -> ProviderStatus {
    status(
        ExternalProviderId::Codex,
        ProviderState::Unavailable,
        "codex.chatgpt",
        "Codex is signed in with ChatGPT. ChatGPT logins belong to Codex and can't be used by Quip.",
        Vec::new(),
    )
}

fn with_providers(app: &mut App, providers: Vec<ProviderStatus>) {
    let mut state = model_state(app);
    state.providers = providers;
    app.update(Update::ChatModels {
        session_id: state.session_id,
        state: Some(Box::new(state)),
        change: None,
        error: None,
    });
}

fn text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>()
        .trim_end()
        .to_owned()
}

fn dialog(app: &App) -> Vec<String> {
    app.login_rows(WIDTH)
        .expect("an open /login dialog")
        .0
        .iter()
        .map(text)
        .collect()
}

fn press(app: &mut App, code: KeyCode, actions: &mpsc::Sender<Action>) {
    assert!(!app.key(key(code, KeyModifiers::NONE), actions));
}

fn type_text(app: &mut App, text: &str, actions: &mpsc::Sender<Action>) {
    for character in text.chars() {
        press(app, KeyCode::Char(character), actions);
    }
}

fn rule() -> String {
    "─".repeat(usize::from(WIDTH))
}

fn check_action(messages: &mut mpsc::Receiver<Action>) -> (SessionId, ExternalProviderId) {
    match messages.try_recv() {
        Ok(Action::CheckProvider {
            session_id,
            provider,
        }) => (session_id, provider),
        Ok(_) => panic!("expected a provider check"),
        Err(error) => panic!("expected a provider check: {error}"),
    }
}

fn report(session_id: SessionId) -> ProviderCheckReport {
    let line = |name: &str, level, detail: &str| ProviderCheckLine {
        name: name.into(),
        level,
        detail: detail.into(),
    };
    ProviderCheckReport {
        session_id,
        provider: ExternalProviderId::Claude,
        provenance: vec![
            ProviderField {
                name: "endpoint".into(),
                value: "https://api.anthropic.com  (default)".into(),
            },
            ProviderField {
                name: "credential".into(),
                value: "API key  (ANTHROPIC_API_KEY, environment)".into(),
            },
        ],
        checks: vec![
            line(
                "providers.claude.cli",
                CheckLevel::Ok,
                "Claude Code 2.1.340 on PATH",
            ),
            line(
                "providers.claude.login",
                CheckLevel::Notice,
                "claude auth status reports authMethod none",
            ),
            line(
                "providers.claude.reachable",
                CheckLevel::Failed,
                "GET /v1/models 401",
            ),
        ],
        checked_at: 1,
    }
}

#[test]
fn the_selector_lists_providers_by_name_with_auth_tags_and_suffixes() {
    let (actions, mut messages) = mpsc::channel(8);
    let mut app = attached();
    // The daemon's order doesn't matter: the selector sorts providers by name.
    with_providers(&mut app, vec![codex_chatgpt(), claude_env()]);
    app.command("/login", &actions);
    assert!(messages.try_recv().is_err(), "the selector checks nothing");
    assert_eq!(
        dialog(&app),
        [
            rule().as_str(),
            "",
            " Select provider to configure:",
            "",
            ">",
            "",
            " → Claude [API key] ✓ env: ANTHROPIC_API_KEY",
            "   Codex [subscription] • ChatGPT login can't be used by Quip",
            "",
            rule().as_str(),
        ]
    );
    let (rows, cursor) = app.login_rows(WIDTH).unwrap();
    assert_eq!(cursor, Some((2, 4)), "the cursor sits in the search input");
    let title = &rows[2].spans[1];
    assert_eq!(
        title.style,
        role("accent").add_modifier(Modifier::BOLD),
        "the title is accent and bold"
    );
    let selected = &rows[6].spans;
    assert_eq!(selected[1].content, "→ ");
    assert_eq!(selected[1].style, role("accent"));
    assert_eq!(selected[2].style, role("accent"));
    assert_eq!(selected[3].content, " [API key]");
    assert_eq!(selected[3].style, role("muted"));
    assert_eq!(selected[4].style, role("success"));
    let unusable = &rows[7].spans;
    assert_eq!(unusable[2].style, role("text"));
    assert_eq!(unusable[4].content, " • ");
    assert_eq!(unusable[4].style, role("muted"));
    assert_eq!(unusable[5].style, role("error"));
    assert_eq!(app.status, "");
}

#[test]
fn suffixes_follow_how_each_provider_is_configured_and_tags_only_differing_types() {
    let (actions, _messages) = mpsc::channel(8);
    let mut app = attached();
    let settings_token = status(
        ExternalProviderId::Claude,
        ProviderState::Ready,
        "",
        "",
        vec![slot(
            "authorization",
            "ANTHROPIC_AUTH_TOKEN",
            "user settings env",
        )],
    );
    let codex_off = status(
        ExternalProviderId::Codex,
        ProviderState::Disabled,
        "codex.disabled",
        "Codex models are off in Quip's settings.",
        Vec::new(),
    );
    with_providers(&mut app, vec![settings_token.clone(), codex_off]);
    app.command("/login", &actions);
    // Both use a key or token, so the rows show no tags.
    assert_eq!(
        dialog(&app)[6..8],
        [" → Claude ✓ configured", "   Codex • off in settings"]
    );

    // Nothing to describe counts as the kind Quip can use.
    let codex_auto = status(
        ExternalProviderId::Codex,
        ProviderState::Disabled,
        "codex.home_missing",
        "",
        Vec::new(),
    );
    let both_env = status(
        ExternalProviderId::Claude,
        ProviderState::Ready,
        "",
        "",
        vec![
            slot("x-api-key", "ANTHROPIC_API_KEY", "environment"),
            slot("authorization", "ANTHROPIC_AUTH_TOKEN", "environment"),
        ],
    );
    with_providers(&mut app, vec![both_env, codex_auto.clone()]);
    assert_eq!(
        dialog(&app)[6..8],
        [
            " → Claude ✓ env: ANTHROPIC_API_KEY, ANTHROPIC_AUTH_TOKEN",
            "   Codex • not configured",
        ]
    );

    // A helper's key is an account credential, so the types differ.
    let helper = status(
        ExternalProviderId::Claude,
        ProviderState::Ready,
        "",
        "",
        vec![slot("x-api-key", "apiKeyHelper", "user settings")],
    );
    let local = status(
        ExternalProviderId::Codex,
        ProviderState::Ready,
        "",
        "",
        Vec::new(),
    );
    with_providers(&mut app, vec![helper, codex_auto]);
    assert_eq!(
        dialog(&app)[6..8],
        [
            " → Claude [account] ✓ configured",
            "   Codex [API key] • not configured",
        ]
    );
    with_providers(&mut app, vec![settings_token.clone(), local]);
    assert_eq!(
        dialog(&app)[6..8],
        [" → Claude ✓ configured", "   Codex ✓ configured"]
    );

    // A provider that needs Codex's own login, as the daemon lists a
    // ChatGPT login before a Recheck narrows it, is a subscription.
    let codex_login = status(
        ExternalProviderId::Codex,
        ProviderState::Disabled,
        "codex.needs_codex_login",
        "",
        Vec::new(),
    );
    with_providers(&mut app, vec![settings_token, codex_login]);
    assert_eq!(
        dialog(&app)[6..8],
        [
            " → Claude [API key] ✓ configured",
            "   Codex [subscription] • not configured",
        ]
    );
}

#[test]
fn the_selector_moves_without_wrapping_searches_and_closes_on_escape() {
    let (actions, mut messages) = mpsc::channel(8);
    let mut app = attached();
    with_providers(&mut app, vec![claude_env(), codex_chatgpt()]);
    app.command("/login", &actions);
    press(&mut app, KeyCode::Up, &actions);
    assert!(
        dialog(&app)[6].starts_with(" → Claude"),
        "Up stops at the top"
    );
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Down, &actions);
    assert!(
        dialog(&app)[7].starts_with(" → Codex"),
        "Down stops at the end"
    );
    press(&mut app, KeyCode::PageUp, &actions);
    assert!(dialog(&app)[6].starts_with(" → Claude"));
    press(&mut app, KeyCode::PageDown, &actions);
    assert!(dialog(&app)[7].starts_with(" → Codex"));

    // Typing searches, and a changed query selects the best match.
    press(&mut app, KeyCode::Up, &actions);
    type_text(&mut app, "cod", &actions);
    let rows = dialog(&app);
    assert_eq!(rows[4], "> cod");
    assert!(rows[6].starts_with(" → Codex"), "{rows:?}");
    assert_eq!(rows[7], "");
    assert!(app.editor.text().is_empty(), "keys stay in the dialog");
    type_text(&mut app, "zz", &actions);
    assert_eq!(dialog(&app)[6], "   No matching providers");
    press(&mut app, KeyCode::Down, &actions);
    for _ in 0..5 {
        press(&mut app, KeyCode::Backspace, &actions);
    }
    assert_eq!(dialog(&app)[4], ">");
    assert_eq!(dialog(&app).len(), 10);

    // Pasted text joins the query.
    app.event(Event::Paste("codex".into()), &actions);
    assert_eq!(dialog(&app)[4], "> codex");
    assert!(app.editor.text().is_empty());

    // Escape and Ctrl+C close without a word, and Ctrl+C doesn't quit.
    press(&mut app, KeyCode::Esc, &actions);
    assert!(app.login.dialog.is_none());
    assert_eq!(app.status, "");
    app.command("/login", &actions);
    assert!(!app.key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &actions));
    assert!(app.login.dialog.is_none());
    assert!(messages.try_recv().is_err());
}

#[test]
fn an_empty_or_long_list_says_so() {
    let (actions, _messages) = mpsc::channel(8);
    let mut app = attached();
    with_providers(&mut app, Vec::new());
    app.command("/login", &actions);
    assert_eq!(dialog(&app)[6], "   No providers available");
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.login.dialog.is_some(), "Enter on nothing stays open");

    // Ten rows show eight at a time with the position.
    let rows: Vec<_> = (0..10).map(|_| claude_env()).collect();
    with_providers(&mut app, rows);
    let rows = dialog(&app);
    assert_eq!(rows.len(), 4 + 2 + 8 + 1 + 2);
    assert_eq!(rows[14], "   (1/10)");
    press(&mut app, KeyCode::PageDown, &actions);
    assert_eq!(dialog(&app)[14], "   (9/10)");
    press(&mut app, KeyCode::PageDown, &actions);
    assert_eq!(dialog(&app)[14], "   (10/10)");
}

#[test]
fn enter_opens_the_panel_which_checks_once_and_recheck_runs_again() {
    let (actions, mut messages) = mpsc::channel(8);
    let mut app = attached();
    let session_id = app.session.as_ref().unwrap().id;
    with_providers(&mut app, vec![claude_env(), codex_chatgpt()]);
    app.command("/login", &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(
        check_action(&mut messages),
        (session_id, ExternalProviderId::Claude)
    );
    assert_eq!(
        dialog(&app),
        [
            rule().as_str(),
            " Claude setup",
            "",
            " Authentication is configured outside Quip, in Claude Code's settings and environment.",
            "",
            " status      ready: API key (ANTHROPIC_API_KEY, environment) via api.anthropic.com",
            "",
            " Checking...",
            "",
            " (enter to recheck, escape/ctrl+c to close)",
            rule().as_str(),
        ]
    );
    let (rows, cursor) = app.login_rows(WIDTH).unwrap();
    assert_eq!(cursor, None);
    let hint = &rows[9].spans;
    assert!(
        hint.iter()
            .any(|span| span.content.starts_with("enter") && span.style == role("dim")),
        "{hint:?}"
    );
    // Enter waits for the running check.
    press(&mut app, KeyCode::Enter, &actions);
    assert!(messages.try_recv().is_err());

    // The report replaces "Checking..." and the chat's models are reread.
    app.update(Update::ProviderCheck {
        session_id,
        provider: ExternalProviderId::Claude,
        result: Ok(Box::new(report(session_id))),
    });
    app.apply_login(&actions);
    assert!(matches!(
        messages.try_recv(),
        Ok(Action::ReadChatModels(id)) if id == session_id
    ));
    let rows = dialog(&app);
    assert_eq!(
        rows[5..14],
        [
            " status      ready: API key (ANTHROPIC_API_KEY, environment) via api.anthropic.com",
            " endpoint    https://api.anthropic.com  (default)",
            " credential  API key  (ANTHROPIC_API_KEY, environment)",
            "",
            " [ok] providers.claude.cli  Claude Code 2.1.340 on PATH",
            " [notice] providers.claude.login  claude auth status reports authMethod none",
            " [failed] providers.claude.reachable  GET /v1/models 401",
            "",
            " (enter to recheck, escape/ctrl+c to close)",
        ]
    );
    let (lines, _) = app.login_rows(WIDTH).unwrap();
    let styled = |label: &str| {
        lines
            .iter()
            .flat_map(|line| &line.spans)
            .find(|span| span.content == label)
            .map(|span| span.style)
    };
    assert_eq!(styled("[ok]"), Some(role("success")));
    assert_eq!(styled("[notice]"), Some(role("warning")));
    assert_eq!(styled("[failed]"), Some(role("error")));

    // Recheck keeps the last report while the next one runs.
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(
        check_action(&mut messages),
        (session_id, ExternalProviderId::Claude)
    );
    let rows = dialog(&app);
    assert_eq!(rows[12], " Checking...");
    assert!(rows.contains(&" endpoint    https://api.anthropic.com  (default)".to_owned()));
    app.update(Update::ProviderCheck {
        session_id,
        provider: ExternalProviderId::Claude,
        result: Err("the daemon cannot read this request; run `quip restart`".into()),
    });
    let rows = dialog(&app);
    assert!(
        rows.contains(
            &" Recheck failed: the daemon cannot read this request; run `quip restart`".to_owned()
        ),
        "{rows:?}"
    );
    assert!(rows.contains(&" [ok] providers.claude.cli  Claude Code 2.1.340 on PATH".to_owned()));
}

#[test]
fn an_off_providers_panel_checks_nothing_until_enter() {
    let (actions, mut messages) = mpsc::channel(8);
    let mut app = attached();
    let session_id = app.session.as_ref().unwrap().id;
    let claude_off = status(
        ExternalProviderId::Claude,
        ProviderState::Disabled,
        "claude.disabled",
        "Claude models are off in Quip's settings ([providers.claude] enabled = \"off\").",
        Vec::new(),
    );
    with_providers(&mut app, vec![claude_off, codex_chatgpt()]);
    app.command("/login", &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(
        messages.try_recv().is_err(),
        "opening an off provider's panel runs nothing"
    );
    let rows = dialog(&app);
    assert_eq!(
        rows[5..],
        [
            " status      off in settings ([providers.claude] enabled)",
            "",
            " Claude models are off in Quip's settings ([providers.claude] enabled = \"off\").",
            "",
            " Claude is off, so Quip has checked nothing. Enter checks it anyway: it runs `claude auth status`",
            " and any apiKeyHelper or ant command, and sends one free request to the endpoint.",
            "",
            " (enter to check anyway, escape/ctrl+c to close)",
            rule().as_str(),
        ]
    );
    // Reopening, or naming it, still runs nothing.
    press(&mut app, KeyCode::Esc, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    press(&mut app, KeyCode::Esc, &actions);
    press(&mut app, KeyCode::Esc, &actions);
    app.command("/login claude", &actions);
    assert_eq!(dialog(&app)[1], " Claude setup");
    assert!(messages.try_recv().is_err());

    // Enter is the request to check it.
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(
        check_action(&mut messages),
        (session_id, ExternalProviderId::Claude)
    );
    let rows = dialog(&app);
    assert!(rows.contains(&" Checking...".to_owned()), "{rows:?}");
    assert!(!rows.iter().any(|row| row.contains("checked nothing")));
    app.update(Update::ProviderCheck {
        session_id,
        provider: ExternalProviderId::Claude,
        result: Ok(Box::new(report(session_id))),
    });
    let rows = dialog(&app);
    assert!(rows.contains(&" [ok] providers.claude.cli  Claude Code 2.1.340 on PATH".to_owned()));
    assert!(rows.contains(&" (enter to check anyway, escape/ctrl+c to close)".to_owned()));
}

#[test]
fn closing_the_panel_returns_to_the_selector_and_reopening_reuses_the_last_check() {
    let (actions, mut messages) = mpsc::channel(8);
    let mut app = attached();
    let session_id = app.session.as_ref().unwrap().id;
    with_providers(&mut app, vec![claude_env(), codex_chatgpt()]);
    app.command("/login", &actions);
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(
        check_action(&mut messages),
        (session_id, ExternalProviderId::Codex)
    );
    let rows = dialog(&app);
    assert_eq!(rows[1], " Codex setup");
    assert_eq!(
        rows[3],
        " Authentication is configured outside Quip, in Codex's config.toml and environment."
    );
    assert_eq!(rows[5], " status      unavailable (codex.chatgpt)");
    // An unusable provider's guidance appears in full.
    assert!(rows.contains(
        &" Codex is signed in with ChatGPT. ChatGPT logins belong to Codex and can't be used by Quip."
            .to_owned()
    ));
    app.update(Update::ProviderCheck {
        session_id,
        provider: ExternalProviderId::Codex,
        result: Ok(Box::new(ProviderCheckReport {
            provider: ExternalProviderId::Codex,
            ..report(session_id)
        })),
    });
    app.apply_login(&actions);
    assert!(matches!(messages.try_recv(), Ok(Action::ReadChatModels(_))));

    // Escape goes back to the selector, from the top.
    press(&mut app, KeyCode::Esc, &actions);
    let rows = dialog(&app);
    assert_eq!(rows[2], " Select provider to configure:");
    assert!(rows[6].starts_with(" → Claude"));
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(
        messages.try_recv().is_err(),
        "the last check is shown again"
    );
    assert!(dialog(&app).iter().any(|row| row.starts_with(" [ok] ")));
    assert!(
        !app.key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &actions),
        "Ctrl+C closes the panel"
    );
    assert_eq!(dialog(&app)[2], " Select provider to configure:");
}

#[test]
fn a_provider_argument_opens_its_panel_or_starts_the_search() {
    let (actions, mut messages) = mpsc::channel(8);
    let mut app = attached();
    with_providers(&mut app, vec![claude_env(), codex_chatgpt()]);
    app.command("/login  Codex ", &actions);
    assert_eq!(check_action(&mut messages).1, ExternalProviderId::Codex);
    assert_eq!(dialog(&app)[1], " Codex setup");
    // Opened by name, it has no way back: Escape closes the dialog.
    press(&mut app, KeyCode::Esc, &actions);
    assert!(app.login.dialog.is_none());
    assert_eq!(app.status, "");

    app.command("/login CLAUDE", &actions);
    assert_eq!(check_action(&mut messages).1, ExternalProviderId::Claude);
    assert_eq!(dialog(&app)[1], " Claude setup");
    assert!(!app.key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &actions));
    assert!(app.login.dialog.is_none(), "Ctrl+C closes it too");

    // A search goes back to the selector searching for the argument.
    app.command("/login cod", &actions);
    assert!(messages.try_recv().is_err());
    let rows = dialog(&app);
    assert_eq!(rows[4], "> cod");
    assert!(rows[6].starts_with(" → Codex"));
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(dialog(&app)[1], " Codex setup");
    press(&mut app, KeyCode::Esc, &actions);
    let rows = dialog(&app);
    assert_eq!(rows[4], "> cod");
    assert!(rows[6].starts_with(" → Codex"));
    assert_eq!(rows[7], "");
}

#[test]
fn login_waits_for_the_chats_providers_and_reports_why_it_cannot_open() {
    let (actions, mut messages) = mpsc::channel(8);
    let mut app = App::default();
    app.command("/login", &actions);
    assert_eq!(app.status, "Open a chat to configure its providers.");
    assert!(messages.try_recv().is_err());

    let mut app = attached();
    let session_id = app.session.as_ref().unwrap().id;
    app.command("/login codex", &actions);
    assert!(matches!(
        messages.try_recv(),
        Ok(Action::ReadChatModels(id)) if id == session_id
    ));
    assert_eq!(app.status, "Loading chat providers...");
    assert!(app.login.dialog.is_none());
    with_providers(&mut app, vec![claude_env(), codex_chatgpt()]);
    app.apply_login(&actions);
    assert_eq!(dialog(&app)[1], " Codex setup");
    assert_eq!(check_action(&mut messages).1, ExternalProviderId::Codex);

    let mut app = attached();
    let session_id = app.session.as_ref().unwrap().id;
    app.command("/login", &actions);
    assert!(matches!(messages.try_recv(), Ok(Action::ReadChatModels(_))));
    app.update(Update::ChatModels {
        session_id,
        state: None,
        change: None,
        error: Some("Wait for the current chat command to finish.".into()),
    });
    app.apply_login(&actions);
    assert_eq!(app.status, "Wait for the current chat command to finish.");
    assert!(app.login.dialog.is_none());
    assert!(messages.try_recv().is_err());
}

#[test]
fn checks_belong_to_their_chat() {
    let (actions, mut messages) = mpsc::channel(8);
    let mut app = attached();
    with_providers(&mut app, vec![claude_env()]);
    app.command("/login claude", &actions);
    check_action(&mut messages);
    // A report for another chat is ignored, and asks for nothing.
    let other = SessionId::new();
    app.update(Update::ProviderCheck {
        session_id: other,
        provider: ExternalProviderId::Claude,
        result: Ok(Box::new(report(other))),
    });
    app.apply_login(&actions);
    assert!(messages.try_recv().is_err());
    assert!(dialog(&app).contains(&" Checking...".to_owned()));

    // Opening another chat closes the dialog and forgets the checks.
    let next = attached();
    let session = next.session.clone().unwrap();
    app.update(Update::Attached {
        ephemeral: false,
        session: Box::new(session.clone()),
        branch: next.branch.clone().unwrap(),
        nodes: Vec::new(),
        run: None,
        summaries: Vec::new(),
        names: Default::default(),
    });
    assert!(app.login.dialog.is_none());
    assert!(app.login.checks.is_empty());
}

#[test]
fn the_dialog_replaces_the_editor_on_screen() {
    use ratatui::{Terminal, backend::TestBackend};
    let (actions, _messages) = mpsc::channel(8);
    let mut app = attached();
    with_providers(&mut app, vec![claude_env(), codex_chatgpt()]);
    let _ = app.editor.set_text("draft under the dialog");
    app.command("/login", &actions);
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    let screen: Vec<String> = (0..24)
        .map(|y| {
            (0..80)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
                .trim_end()
                .to_owned()
        })
        .collect();
    let title = screen
        .iter()
        .position(|row| row == " Select provider to configure:")
        .unwrap_or_else(|| panic!("{screen:#?}"));
    assert_eq!(screen[title + 2], ">");
    assert!(screen[title + 4].starts_with(" → Claude [API key] ✓ env: ANTHROPIC_API_KEY"));
    assert!(
        !screen
            .iter()
            .any(|row| row.contains("draft under the dialog"))
    );
    assert!(!app.logo_visible, "the logo yields to the dialog");
}

#[test]
fn unusable_rows_say_what_is_wrong() {
    let (actions, _messages) = mpsc::channel(8);
    let mut app = attached();
    let unusable = |provider_id, code: &str, guidance: &str| {
        status(
            provider_id,
            ProviderState::Unavailable,
            code,
            guidance,
            Vec::new(),
        )
    };
    let rows = [
        (
            unusable(
                ExternalProviderId::Codex,
                "codex.missing_env_key",
                "The Codex provider gw reads its key from GW_KEY, which isn't set in this chat's \
                 environment. Set it.",
            ),
            "   Codex [API key] • provider's key variable isn't set",
        ),
        (
            unusable(
                ExternalProviderId::Codex,
                "codex.needs_codex_login",
                "The Codex provider openai uses your Codex login, which Quip can't use.",
            ),
            "   Codex [subscription] • Codex login can't be used by Quip",
        ),
        (
            unusable(
                ExternalProviderId::Codex,
                "codex.chatgpt_backend",
                "The Codex provider x points at the ChatGPT backend (chatgpt.com), which only \
                 Codex may use.",
            ),
            "   Codex [subscription] • provider points at the ChatGPT backend",
        ),
        // A code this version doesn't know gives its guidance's first
        // sentence, whole.
        (
            unusable(
                ExternalProviderId::Codex,
                "codex.newer_reason",
                "The Codex provider x needs something, which Quip lacks. Fix it.",
            ),
            "   Codex [API key] • The Codex provider x needs something, which Quip lacks",
        ),
    ];
    let claude = unusable(
        ExternalProviderId::Claude,
        "claude.ant_missing",
        "Claude Code uses an Anthropic profile (ANTHROPIC_PROFILE), but the `ant` CLI was not \
         found on PATH. Install it.",
    );
    for (codex, row) in rows {
        with_providers(&mut app, vec![claude.clone(), codex]);
        if app.login.dialog.is_none() {
            app.command("/login", &actions);
        }
        let dialog = dialog(&app);
        assert_eq!(dialog[6], " → Claude [account] • ant CLI not found");
        assert_eq!(dialog[7], row);
    }
}

#[test]
fn first_sentences_problems_and_variable_names_are_recognized() {
    assert_eq!(
        first_sentence("Codex is signed in with ChatGPT. ChatGPT logins belong to Codex."),
        "Codex is signed in with ChatGPT"
    );
    assert_eq!(
        first_sentence(
            "Claude Code keeps this API key in its own credential store, which Quip doesn't read."
        ),
        "Claude Code keeps this API key in its own credential store, which Quip doesn't read"
    );
    assert_eq!(
        first_sentence("Quip can't use Codex's configuration: ~/.codex/config.toml. Fix it."),
        "Quip can't use Codex's configuration: ~/.codex/config.toml"
    );
    assert_eq!(first_sentence("One sentence."), "One sentence");
    assert_eq!(
        problem("codex.chatgpt"),
        Some("ChatGPT login can't be used by Quip")
    );
    assert_eq!(problem("claude.disabled"), None);
    assert!(environment_variable("ANTHROPIC_API_KEY"));
    assert!(environment_variable("A1_B"));
    assert!(!environment_variable("apiKeyHelper"));
    assert!(!environment_variable("experimental_bearer_token"));
    assert!(!environment_variable("_KEY"));
    assert!(!environment_variable(""));
}

#[test]
fn a_codex_pipe_row_names_codexs_own_login_and_its_plan_usage() {
    let mut codex = status(
        ExternalProviderId::Codex,
        ProviderState::Ready,
        "",
        "",
        Vec::new(),
    );
    codex.endpoint = "Codex pipe".into();
    codex.transport = Some(quip_types::ProviderTransport {
        transport: "codex-pipe".into(),
        kind: "chatgpt".into(),
        login: "ChatGPT login (plus)".into(),
        plan_usage: Some(quip_types::PlanUsage {
            primary_percent: Some(12),
            secondary_percent: Some(40),
        }),
    });
    assert_eq!(
        status_phrase(&codex),
        "ready: ChatGPT login (plus) via Codex pipe, plan 12%/40%"
    );
    // Before Codex reports the plan's usage, the login alone.
    if let Some(transport) = codex.transport.as_mut() {
        transport.plan_usage = None;
    }
    assert_eq!(
        status_phrase(&codex),
        "ready: ChatGPT login (plus) via Codex pipe"
    );
}

/// A Claude model on the Claude-session transport names Claude Code's own
/// login and the plan's usage its steps reported (CT §11.3), as a Codex
/// pipe row does.
#[test]
fn a_claude_session_row_names_the_login_and_its_plan_usage() {
    let mut claude = status(
        ExternalProviderId::Claude,
        ProviderState::Ready,
        "",
        "",
        Vec::new(),
    );
    claude.endpoint = "Claude session".into();
    claude.transport = Some(quip_types::ProviderTransport {
        transport: "claude-session".into(),
        kind: "subscription".into(),
        login: "Claude subscription".into(),
        plan_usage: None,
    });
    assert_eq!(
        status_phrase(&claude),
        "ready: Claude subscription via Claude session"
    );
    if let Some(transport) = claude.transport.as_mut() {
        transport.plan_usage = Some(quip_types::PlanUsage {
            primary_percent: Some(62),
            secondary_percent: Some(40),
        });
    }
    assert_eq!(
        status_phrase(&claude),
        "ready: Claude subscription via Claude session, plan 62%/40%"
    );
}

/// The footer keeps its fixed fields: a Codex pipe model's plan usage shows
/// on `/model`'s detail line and in `/login`, never in the footer.
#[test]
fn the_plan_usage_of_a_codex_pipe_model_stays_out_of_the_footer() {
    let mut app = attached();
    let mut state = model_state(&app);
    state.models.push(quip_types::ChatModel {
        id: "codex/gpt-5.5".into(),
        name: "GPT-5.5".into(),
        provider: "Codex".into(),
        external: Some(quip_types::ExternalModelInfo {
            provider_id: ExternalProviderId::Codex,
            wire_model: "gpt-5.5".into(),
            api_window: 272_000,
            efforts: Vec::new(),
            default_effort: None,
            image_tier: None,
            billing: quip_types::Billing::Unknown,
            endpoint_label: "Codex pipe".into(),
            via: None,
            untested: false,
        }),
        ..Default::default()
    });
    let mut codex = status(
        ExternalProviderId::Codex,
        ProviderState::Ready,
        "",
        "",
        Vec::new(),
    );
    codex.transport = Some(quip_types::ProviderTransport {
        transport: "codex-pipe".into(),
        kind: "chatgpt".into(),
        login: "ChatGPT login".into(),
        plan_usage: Some(quip_types::PlanUsage {
            primary_percent: Some(12),
            secondary_percent: None,
        }),
    });
    state.providers = vec![codex];
    let footer = |app: &mut App| {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(WIDTH, 30)).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        (buffer.area.height - 3..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    app.update(Update::ChatModels {
        session_id: state.session_id,
        state: Some(Box::new(state.clone())),
        change: None,
        error: None,
    });
    let shown = footer(&mut app);
    assert!(!shown.contains("plan 12%"), "{shown}");
    state.display.model = "codex/gpt-5.5".into();
    app.update(Update::ChatModels {
        session_id: state.session_id,
        state: Some(Box::new(state)),
        change: None,
        error: None,
    });
    let shown = footer(&mut app);
    assert!(shown.contains("gpt-5.5"), "{shown}");
    assert!(!shown.contains("plan 12%"), "{shown}");
}

/// A provider whose status waits on a CLI query shows a muted short state,
/// never an error, and a gateway route reads as one phrase.
#[test]
fn a_checking_provider_is_a_short_state_and_a_gateway_route_one_phrase() {
    let (actions, _messages) = mpsc::channel(8);
    let mut app = attached();
    let checking = status(
        ExternalProviderId::Claude,
        ProviderState::Unavailable,
        "claude.checking_login",
        "Quip is still asking Claude Code which login it uses; its models are listed once it \
         answers.",
        Vec::new(),
    );
    let codex = status(
        ExternalProviderId::Codex,
        ProviderState::Disabled,
        "codex.checking_cli",
        "Quip is still asking `codex` for its version and models; they are listed once it \
         answers.",
        Vec::new(),
    );
    assert_eq!(status_phrase(&checking), "checking (claude.checking_login)");
    assert_eq!(status_phrase(&codex), "checking (codex.checking_cli)");
    let spans = suffix(&checking);
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].content, " • checking login…");
    assert_eq!(spans[0].style, role("muted"));
    assert_eq!(suffix(&codex)[0].content, " • checking the CLI…");
    with_providers(&mut app, vec![checking, codex]);
    app.command("/login", &actions);
    let dialog = dialog(&app);
    assert!(
        dialog
            .iter()
            .any(|line| line == " → Claude • checking login…"),
        "{dialog:?}"
    );

    let mut routed = status(
        ExternalProviderId::Claude,
        ProviderState::Ready,
        "",
        "",
        Vec::new(),
    );
    routed.endpoint = "gw.example".into();
    routed.transport = Some(quip_types::ProviderTransport {
        transport: "claude-session".into(),
        kind: "gateway_refused".into(),
        login: "claude CLI session (gateway refuses direct requests)".into(),
        plan_usage: None,
    });
    assert_eq!(
        status_phrase(&routed),
        "ready: claude CLI session (gateway refuses direct requests) via gw.example"
    );
}
