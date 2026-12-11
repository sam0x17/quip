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
