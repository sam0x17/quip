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
fn upstream_service_commands_explain_local_replacements() {
    let (tx, _rx) = mpsc::channel(4);
    let mut app = attached();
    for (command, expected) in [
        (
            "/share",
            "Use /export to save this chat as a self-contained HTML page",
        ),
        ("/bug", "https://github.com/sam0x17/quip/issues"),
        (
            "/logout",
            "No stored credentials to remove. Quip doesn't hold provider logins. Sign out in \
             Claude Code (`claude auth logout`)",
        ),
    ] {
        app.command(command, &tx);
        assert!(app.status.is_empty(), "{command}: {}", app.status);
        let text = screen(&mut app, 200, 40);
        assert!(text.contains(expected), "{command}: {text}");
        assert!(!text.contains("unavailable in this build"), "{command}");
    }
    app.command("/settings", &tx);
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

/// Settings whose agent permissions the test changes.
struct Saved(std::sync::Mutex<quip_types::AgentPermissions>);

impl crate::settings::Source for Saved {
    fn open(&self, _paths: &RuntimePaths) -> Result<crate::settings::Snapshot, String> {
        Err("unused".into())
    }

    fn agent_permissions(&self, _paths: &RuntimePaths) -> Option<quip_types::AgentPermissions> {
        Some(*self.0.lock().unwrap())
    }
}

/// `/agents list` reads the agent permissions in settings each time it
/// lists, so the rows show what the children can use then. Other `/agents`
/// commands do not read them.
#[test]
fn agent_list_reads_the_settings_each_time_it_lists() {
    use quip_types::AgentPermissions;
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = attached();
    app.paths = Some(RuntimePaths::new("/sessions", "/config").unwrap());
    let saved = std::sync::Arc::new(Saved(std::sync::Mutex::new(AgentPermissions::RESEARCH)));
    app.settings_source = Some(saved.clone());
    let mut sent = |app: &mut App, command| {
        app.command(command, &tx);
        match rx.try_recv() {
            Ok(crate::network::Action::AgentActivity { ceiling, .. }) => ceiling,
            _ => panic!("expected agent activity for {command}"),
        }
    };
    assert_eq!(
        sent(&mut app, "/agents list"),
        Some(AgentPermissions::RESEARCH)
    );
    *saved.0.lock().unwrap() = AgentPermissions::FULL;
    assert_eq!(sent(&mut app, "/agents"), Some(AgentPermissions::FULL));
    assert_eq!(sent(&mut app, "/agents inbox"), None);
    app.settings_source = None;
    assert_eq!(sent(&mut app, "/agents list"), None);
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
