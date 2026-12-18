//! The terminal preferences of `[ui]`, read from the settings snapshot when
//! the terminal starts.

use super::App;
use crate::{
    TerminalMode,
    editor::{Editor, EditorView},
    settings::Snapshot,
    terminal_caps::{Detector, TerminalCapabilities},
};
use quip_types::{QuietStartup, TerminalPreferences, UiPreferences};
use ratatui::text::{Line, Span};

/// The `[ui]` preferences this terminal follows.
#[derive(Default)]
pub(super) struct Preferences {
    /// The saved `[ui]` table, as this terminal last read it.
    pub(super) ui: UiPreferences,
    /// The header keeps the value read when the terminal started.
    pub(super) quiet_startup: QuietStartup,
    /// The listing follows the header until a successful `/reload` reads
    /// this setting. Editing it in `/settings` alone leaves both in place.
    pub(super) reloaded_quiet_startup: Option<QuietStartup>,
    /// Why the settings could not be read at startup. The status line shows
    /// it once a chat opens, since attaching replaces the status.
    pub(super) startup_error: Option<String>,
}

/// The layout a terminal starts in: the command line's choice, then the
/// saved `[ui].tui_mode`, then fullscreen. Unreadable settings leave the
/// default.
pub(super) fn startup_layout(
    requested: Option<TerminalMode>,
    snapshot: Option<&Result<Snapshot, String>>,
) -> TerminalMode {
    requested.unwrap_or_else(|| match snapshot {
        Some(Ok(snapshot)) => snapshot.preferences.ui.tui_mode.into(),
        Some(Err(_)) | None => TerminalMode::Fullscreen,
    })
}

/// The editor's columns at a terminal width, as the upstream `Editor.render` lays
/// them out: `[ui].editor_padding_x` blank columns on each side, at most
/// half the width less one. Without padding, the last column is kept for
/// the cursor; with padding, the cursor may stand in the right padding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct EditorColumns {
    pub(super) padding: u16,
    /// The text and completion menu between the padding.
    pub(super) content: u16,
    /// Where the text wraps.
    pub(super) layout: u16,
}

impl EditorColumns {
    fn new(width: u16, padding: u8) -> Self {
        let padding = u16::from(padding).min(width.saturating_sub(1) / 2);
        let content = width.saturating_sub(padding * 2).max(1);
        let layout = if padding == 0 {
            content.saturating_sub(1).max(1)
        } else {
            content
        };
        Self {
            padding,
            content,
            layout,
        }
    }

    /// The draft's rows between the padding. As upstream does, a cursor at the end
    /// of a full row stands in the right padding or the reserved column,
    /// unless the terminal is too narrow for either.
    pub(super) fn view(self, editor: &Editor, height: u16) -> EditorView {
        if self.cursor_column() {
            editor.display_with_cursor_column(self.layout, height)
        } else {
            editor.display(self.layout, height)
        }
    }

    /// Whether a column after the wrap width holds a cursor at the end of a full row.
    pub(super) fn cursor_column(self) -> bool {
        self.padding > 0 || self.layout < self.content
    }

    /// `line` after the left padding, which keeps the line's own style off
    /// the padding.
    pub(super) fn indent(self, line: Line<'static>) -> Line<'static> {
        if self.padding == 0 {
            return line;
        }
        let style = line.style;
        let mut spans = vec![Span::raw(" ".repeat(usize::from(self.padding)))];
        spans.extend(
            line.spans
                .into_iter()
                .map(|span| Span::styled(span.content, style.patch(span.style))),
        );
        Line::from(spans)
    }
}

/// How many completion rows show at once, `[ui].autocomplete_max_visible`,
/// clamped to 3 to 20 as the upstream editor clamps `autocompleteMaxVisible`. Page
/// keys move by it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MaxVisible(usize);

impl MaxVisible {
    pub(super) fn new(rows: u8) -> Self {
        Self(usize::from(rows.clamp(
            UiPreferences::MIN_AUTOCOMPLETE_MAX_VISIBLE,
            UiPreferences::MAX_AUTOCOMPLETE_MAX_VISIBLE,
        )))
    }

    pub(super) fn rows(self) -> usize {
        self.0
    }
}

impl Default for MaxVisible {
    fn default() -> Self {
        Self::new(UiPreferences::DEFAULT_AUTOCOMPLETE_MAX_VISIBLE)
    }
}

impl App {
    /// The editor's columns at `width` with the saved padding.
    pub(super) fn editor_columns(&self, width: u16) -> EditorColumns {
        EditorColumns::new(width, self.preferences.ui.editor_padding_x)
    }

    /// Applies the settings a terminal read when it started. Without them,
    /// every preference keeps its default and the status line says why.
    pub(super) fn apply_startup_settings(&mut self, snapshot: Result<Snapshot, String>) {
        match snapshot {
            Ok(snapshot) => {
                self.gpu_settings = snapshot.draft.gpus.is_some();
                self.apply_appearance(snapshot.draft.appearance);
                self.preferences.quiet_startup = snapshot.preferences.ui.quiet_startup;
                self.apply_ui(snapshot.preferences.ui);
            }
            Err(error) => {
                self.preferences.startup_error = Some(format!(
                    "Could not read settings: {}. Terminal preferences use their defaults.",
                    crate::transcript::safe_text(&error)
                ));
            }
        }
    }

    /// Applies a `[ui]` table. The tree filter, the double-Escape action and
    /// copy on select are read when they are used, the editor padding at
    /// each frame, and the skill switch when the slash menu next opens. A changed
    /// `[ui.terminal]` resolves what the terminal can show again, and a
    /// change of 24-bit color draws the theme again.
    pub(super) fn apply_ui(&mut self, ui: UiPreferences) {
        if self.reload_ui(ui) {
            self.apply_theme();
        }
    }

    /// Applies a saved `[ui]` table as `/reload` does, after the reference
    /// agent's reload, which reads its settings again and applies the editor
    /// padding, the menu's rows, copy on select and the terminal overrides,
    /// rebuilds the slash menu with its skill switch and reads the
    /// double-Escape action and the tree filter when they are next used.
    /// The layout and the header stay in place. Only `/reload` also applies
    /// `quiet_startup` to the resource listing. Returns whether 24-bit color
    /// changed. `/reload` installs the theme next, while [`App::apply_ui`]
    /// draws the change at once.
    pub(super) fn reload_ui(&mut self, ui: UiPreferences) -> bool {
        let terminal = ui.terminal;
        self.preferences.ui = UiPreferences {
            terminal: self.preferences.ui.terminal,
            ..ui
        };
        self.input.menu.max_visible = MaxVisible::new(ui.autocomplete_max_visible);
        self.input.menu.skill_commands = ui.skill_commands;
        self.apply_terminal_preferences(terminal)
    }

    /// Detects what the terminal can show, with the `[ui.terminal]` read at
    /// startup, and keeps `detector` to resolve it again when that changes.
    /// The theme installed next uses its 24-bit color.
    pub(super) fn detect_terminal(&mut self, detector: Detector) {
        self.detector = Some(detector);
        self.resolve_capabilities();
    }

    /// Applies a `[ui.terminal]` table. Returns whether 24-bit color changed,
    /// which the theme takes the next time it is installed.
    pub(super) fn apply_terminal_preferences(&mut self, terminal: TerminalPreferences) -> bool {
        if terminal == self.preferences.ui.terminal {
            return false;
        }
        self.preferences.ui.terminal = terminal;
        let true_color = self.capabilities.true_color;
        self.resolve_capabilities();
        self.capabilities.true_color != true_color
    }

    /// Resolves what the terminal can show without asking tmux, which only
    /// links need.
    fn resolve_capabilities(&mut self) {
        if let Some(detector) = &self.detector {
            self.capabilities = detector.resolve(&self.preferences.ui.terminal);
            self.theme.set_truecolor(self.capabilities.true_color);
        }
    }

    /// What the terminal can show, with links settled: inside tmux, the
    /// first call that needs its answer asks whether it forwards them.
    pub(super) fn capabilities(&mut self) -> TerminalCapabilities {
        if let Some(detector) = &mut self.detector {
            self.capabilities.hyperlinks = detector.hyperlinks(&self.preferences.ui.terminal);
        }
        self.capabilities
    }

    /// The status line takes a startup settings error once a chat opens.
    pub(super) fn show_startup_error(&mut self) {
        if let Some(error) = self.preferences.startup_error.take() {
            self.status = error;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{Draft, Preferences as Saved, SaveFuture, Session};
    use quip_types::TuiMode;
    use std::sync::Arc;

    struct Refusing;

    impl Session for Refusing {
        fn validate(&self, _: &Draft) -> Result<(), String> {
            Ok(())
        }

        fn save(self: Arc<Self>, _: Option<Draft>) -> SaveFuture {
            Box::pin(async { Err("unused".into()) })
        }
    }

    fn snapshot(ui: UiPreferences) -> Result<Snapshot, String> {
        Ok(Snapshot {
            draft: Draft::default(),
            models: Vec::new(),
            max_instances: None,
            instance_report: None,
            memory: None,
            hardware_probe: None,
            session: Arc::new(Refusing),
            preferences: Saved {
                ui,
                ..Saved::default()
            },
            overview: Default::default(),
            theme_paths: Vec::new(),
        })
    }

    #[test]
    fn the_flag_wins_then_the_saved_mode_then_fullscreen() {
        let regular = snapshot(UiPreferences {
            tui_mode: TuiMode::Regular,
            ..UiPreferences::default()
        });
        assert_eq!(startup_layout(None, Some(&regular)), TerminalMode::Regular);
        assert_eq!(
            startup_layout(Some(TerminalMode::Fullscreen), Some(&regular)),
            TerminalMode::Fullscreen
        );
        let fullscreen = snapshot(UiPreferences::default());
        assert_eq!(
            startup_layout(Some(TerminalMode::Regular), Some(&fullscreen)),
            TerminalMode::Regular
        );
        assert_eq!(
            startup_layout(None, Some(&fullscreen)),
            TerminalMode::Fullscreen
        );
        let unreadable = Err("invalid settings: unknown fields or invalid field types".into());
        assert_eq!(
            startup_layout(None, Some(&unreadable)),
            TerminalMode::Fullscreen
        );
        assert_eq!(startup_layout(None, None), TerminalMode::Fullscreen);
    }

    #[test]
    fn unreadable_settings_keep_the_defaults_and_show_why_once_a_chat_opens() {
        let mut app = App::default();
        app.apply_startup_settings(Err("invalid settings: \u{1b}[31mbad".into()));
        assert_eq!(app.preferences.ui, UiPreferences::default());
        assert_eq!(
            app.thinking,
            !quip_types::Appearance::default().hide_thinking
        );
        // Attaching replaces the status, so the error waits for the first
        // chat to open, and only that chat shows it.
        let template = super::super::tests::attached();
        let attach = |app: &mut App| {
            app.update(super::super::Update::Attached {
                ephemeral: false,
                session: Box::new(template.session.clone().unwrap()),
                branch: template.branch.clone().unwrap(),
                nodes: Vec::new(),
                run: None,
                summaries: Vec::new(),
                names: Default::default(),
            });
        };
        attach(&mut app);
        assert_eq!(
            app.status,
            "Could not read settings: invalid settings: bad. Terminal preferences use their \
             defaults."
        );
        attach(&mut app);
        assert_eq!(
            app.status,
            "Attached. /quit detaches. /pause pauses active work."
        );
    }

    #[test]
    fn editor_columns_follow_upstream_padding_rules() {
        let columns = |width, padding| {
            let EditorColumns {
                padding,
                content,
                layout,
            } = EditorColumns::new(width, padding);
            (padding, content, layout)
        };
        // Without padding the last column holds the cursor, as before.
        assert_eq!(columns(80, 0), (0, 80, 79));
        assert_eq!(columns(80, 3), (3, 74, 74));
        // Padding takes at most half the width less one column.
        assert_eq!(columns(5, 3), (2, 1, 1));
        assert_eq!(columns(4, 3), (1, 2, 2));
        assert_eq!(columns(1, 3), (0, 1, 1));
        assert_eq!(columns(0, 0), (0, 1, 1));

        // The cursor ends a full row in the padding or the reserved column,
        // and wraps when the terminal has room for neither.
        let mut editor = Editor::new();
        editor.set_text("xy").unwrap();
        assert_eq!(EditorColumns::new(3, 0).view(&editor, 3).cursor, (2, 0));
        assert_eq!(EditorColumns::new(6, 2).view(&editor, 3).cursor, (2, 0));
        editor.set_text("x").unwrap();
        for width in [0, 1] {
            let view = EditorColumns::new(width, 0).view(&editor, 3);
            assert_eq!(view.lines, ["x", ""]);
            assert_eq!(view.cursor, (0, 1));
        }
    }

    #[test]
    fn the_menu_size_is_clamped_as_upstream_clamps_it() {
        assert_eq!(MaxVisible::default().rows(), 5);
        assert_eq!(MaxVisible::new(1).rows(), 3);
        assert_eq!(MaxVisible::new(3).rows(), 3);
        assert_eq!(MaxVisible::new(20).rows(), 20);
        assert_eq!(MaxVisible::new(99).rows(), 20);
    }

    /// A chat drawn with the built-in `dark` theme, whose terminal is
    /// recognized from `environment`, with tmux never asked.
    fn chat_in(environment: &[(&'static str, &str)]) -> (tempfile::TempDir, App) {
        chat_asking(environment, || panic!("tmux is asked only inside tmux"))
    }

    /// A chat drawn with the built-in `dark` theme, whose terminal is
    /// recognized from `environment` and whose tmux answers with `ask_tmux`.
    fn chat_asking(
        environment: &[(&'static str, &str)],
        ask_tmux: fn() -> Option<String>,
    ) -> (tempfile::TempDir, App) {
        use crate::{
            terminal_caps::Environment,
            theme::{
                controller::ThemeController,
                registry::{self, Sources},
            },
        };
        let root = tempfile::tempdir().unwrap();
        let registry = registry::build(&Sources {
            config: &root.path().join("config"),
            agent_dir: None,
            home: None,
            cwd: root.path(),
            settings: &[],
            cli: &[] as &[std::path::PathBuf],
            no_themes: false,
        });
        let mut app = super::super::tests::attached();
        app.theme = ThemeController::new(registry, Some("dark".into()), None, None);
        app.detect_terminal(Detector::new(Environment::of(environment), ask_tmux));
        app.apply_theme();
        (root, app)
    }

    fn accent() -> Option<ratatui::style::Color> {
        crate::palette::role("accent").fg
    }

    #[test]
    fn the_terminal_table_resolves_what_the_terminal_shows_again_when_it_changes() {
        use crate::terminal_caps::{ImageProtocol, TerminalCapabilities};
        use quip_types::{AutoBool, ImageProtocolPreference};
        use ratatui::style::Color;

        // Before detection runs a table is kept, and changes nothing drawn.
        let mut app = App::default();
        let links = TerminalPreferences {
            hyperlinks: AutoBool::On,
            ..TerminalPreferences::default()
        };
        app.apply_ui(UiPreferences {
            terminal: links,
            ..UiPreferences::default()
        });
        assert_eq!(app.preferences.ui.terminal, links);
        assert_eq!(app.capabilities, TerminalCapabilities::default());

        let (_root, mut app) = chat_in(&[("TERM_PROGRAM", "iTerm.app")]);
        assert_eq!(
            app.capabilities,
            TerminalCapabilities {
                images: Some(ImageProtocol::Iterm2),
                true_color: true,
                hyperlinks: true,
            }
        );
        let truecolor = accent();
        assert!(matches!(truecolor, Some(Color::Rgb(..))), "{truecolor:?}");

        // Turning 24-bit color off draws the theme from the 256-color palette
        // at once, and the other keys apply over detection.
        let ui = UiPreferences {
            editor_padding_x: 1,
            terminal: TerminalPreferences {
                images: ImageProtocolPreference::Off,
                hyperlinks: AutoBool::Off,
                true_color: AutoBool::Off,
                ..TerminalPreferences::default()
            },
            ..UiPreferences::default()
        };
        app.apply_ui(ui);
        assert_eq!(app.preferences.ui, ui);
        assert_eq!(app.capabilities, TerminalCapabilities::default());
        assert!(
            matches!(accent(), Some(Color::Indexed(_))),
            "{:?}",
            accent()
        );

        // A change elsewhere in `[ui]` leaves them, and `auto` detects again.
        app.apply_ui(UiPreferences {
            editor_padding_x: 2,
            ..ui
        });
        assert_eq!(app.capabilities, TerminalCapabilities::default());
        app.apply_ui(UiPreferences::default());
        assert!(app.capabilities.true_color && app.capabilities.hyperlinks);
        assert_eq!(accent(), truecolor);
    }

    static TMUX_ASKED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    fn tmux_forwarding_links() -> Option<String> {
        TMUX_ASKED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Some("256,RGB,hyperlinks\n".into())
    }

    #[test]
    fn inside_tmux_the_theme_is_drawn_without_asking_it_and_links_ask_it_once() {
        use quip_types::AutoBool;
        use ratatui::style::Color;
        use std::sync::atomic::Ordering;

        let inside = [("TMUX", "/tmp/tmux"), ("COLORTERM", "truecolor")];
        let (_root, mut app) = chat_asking(&inside, tmux_forwarding_links);
        assert!(app.capabilities.true_color);
        assert!(matches!(accent(), Some(Color::Rgb(..))), "{:?}", accent());
        // A changed table, as `/reload` and `/settings` apply it, resolves
        // again and draws the theme without asking tmux either.
        app.apply_ui(UiPreferences {
            terminal: TerminalPreferences {
                true_color: AutoBool::Off,
                ..TerminalPreferences::default()
            },
            ..UiPreferences::default()
        });
        assert!(!app.capabilities.true_color);
        assert_eq!(TMUX_ASKED.load(Ordering::SeqCst), 0);

        // Links ask tmux when they are first needed, and only then.
        assert!(app.capabilities().hyperlinks);
        assert!(app.capabilities().hyperlinks);
        assert_eq!(TMUX_ASKED.load(Ordering::SeqCst), 1);
        // Its answer holds when the table changes again.
        app.apply_ui(UiPreferences::default());
        assert!(app.capabilities.true_color && app.capabilities.hyperlinks);
        assert_eq!(TMUX_ASKED.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn the_startup_table_applies_before_the_first_theme() {
        let mut app = App::default();
        let ui = UiPreferences {
            terminal: TerminalPreferences {
                true_color: quip_types::AutoBool::On,
                ..TerminalPreferences::default()
            },
            ..UiPreferences::default()
        };
        app.apply_startup_settings(snapshot(ui));
        // An unknown terminal draws 24-bit color because the settings say so.
        app.detect_terminal(Detector::new(
            crate::terminal_caps::Environment::of(&[("TERM", "xterm-256color")]),
            || panic!("tmux is asked only inside tmux"),
        ));
        assert!(app.capabilities.true_color);
        assert!(!app.capabilities.hyperlinks);
        assert_eq!(app.capabilities.images, None);
    }

    #[test]
    fn saved_preferences_apply_at_startup() {
        let mut app = App::default();
        let ui = UiPreferences {
            quiet_startup: QuietStartup::Header,
            editor_padding_x: 2,
            autocomplete_max_visible: 3,
            skill_commands: false,
            ..UiPreferences::default()
        };
        app.apply_startup_settings(snapshot(ui));
        assert_eq!(app.preferences.ui, ui);
        assert_eq!(app.preferences.quiet_startup, QuietStartup::Header);
        assert!(app.preferences.startup_error.is_none());
        assert!(!app.input.menu.skill_commands);
        app.editor.set_text("/").unwrap();
        app.refresh_completion();
        let shown = app.completion_rows(100, Default::default(), Default::default());
        assert_eq!(shown.len(), 4);
        // A later `[ui]` table leaves the header as it started, and gives the
        // menu its skills back.
        app.apply_ui(UiPreferences::default());
        assert_eq!(app.preferences.quiet_startup, QuietStartup::Header);
        assert!(app.input.menu.skill_commands);
    }

    #[test]
    fn the_skill_switch_gates_the_menu_but_not_a_typed_skill_command() {
        let mut app = super::super::tests::attached();
        let id = app.session.as_ref().unwrap().id;
        app.update(super::super::Update::Resources {
            session_id: id,
            inventory: quip_types::ResourceInventory {
                skills: vec![quip_types::SkillInfo {
                    name: "fix-slop".into(),
                    description: "Strip tells".into(),
                    path: "/skills/fix-slop/SKILL.md".into(),
                    scope: quip_types::ResourceScope::User,
                    package: None,
                    model_invocable: true,
                }],
                ..Default::default()
            },
        });
        let menu = |app: &mut App| {
            app.editor.set_text("/skill:").unwrap();
            app.refresh_completion();
            app.completion_rows(100, Default::default(), Default::default())
                .len()
        };
        assert_eq!(menu(&mut app), 1);
        app.apply_ui(UiPreferences {
            skill_commands: false,
            ..UiPreferences::default()
        });
        assert_eq!(menu(&mut app), 0);

        // A typed command still goes to the daemon to expand.
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        app.editor.set_text("/skill:fix-slop now").unwrap();
        app.input.menu.close();
        app.key(
            crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Enter,
                crossterm::event::KeyModifiers::NONE,
            ),
            &tx,
        );
        assert!(
            matches!(
                rx.try_recv(),
                Ok(crate::network::Action::Submit { ref text, .. })
                    if text == "/skill:fix-slop now"
            ),
            "the typed command is submitted"
        );
    }
}
