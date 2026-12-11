//! Pi's theme controller (`theme-controller.js`): the one place that installs the terminal's
//! styles. It resolves the theme setting against the terminal's appearance, falls back to the
//! `system` theme with Pi's notice, previews a highlighted theme, and follows the terminal's
//! color reports.

use super::{
    Appearance,
    registry::{Found, Registry, SYSTEM},
    setting,
};
use crate::palette::{self, ActiveStyles, Reports};

pub(crate) struct ThemeController {
    registry: Registry,
    /// The saved `[appearance] theme`.
    setting: Option<String>,
    /// `--use-theme`, cleared when a theme the user chose is saved.
    run_override: Option<String>,
    /// The setting highlighted in the settings panel's Theme submenu.
    preview: Option<String>,
    /// The theme the setting resolved to, or `system` after a fallback. A preview Pi cannot
    /// resolve keeps it.
    active: String,
    /// The terminal's color reports so far.
    reports: Reports,
    truecolor: bool,
    /// `COLORFGBG`, which decides the terminal's appearance until it reports its background.
    colorfgbg: Option<String>,
}

impl Default for ThemeController {
    fn default() -> Self {
        Self::new(Registry::default(), None, None, None)
    }
}

impl ThemeController {
    pub(crate) fn new(
        registry: Registry,
        setting: Option<String>,
        run_override: Option<String>,
        colorfgbg: Option<String>,
    ) -> Self {
        Self {
            registry,
            setting,
            run_override,
            preview: None,
            active: SYSTEM.to_owned(),
            reports: Reports::default(),
            truecolor: false,
            colorfgbg,
        }
    }

    pub(crate) fn registry(&self) -> &Registry {
        &self.registry
    }

    /// The theme installed for the setting, without a preview.
    // Only tests read it so far.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn active(&self) -> &str {
        &self.active
    }

    /// The terminal's color reports so far, from which a re-query starts.
    // `/reload` re-queries the terminal from these.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn reports(&self) -> &Reports {
        &self.reports
    }

    /// This run's `--use-theme`, until a theme the user chose is saved.
    pub(crate) fn run_override(&self) -> Option<&str> {
        self.run_override.as_deref()
    }

    /// The saved theme setting the terminal applies: the one it started with, or the last one
    /// chosen and saved in the settings panel. A hand edit of the file since then is not here.
    pub(crate) fn setting(&self) -> Option<&str> {
        self.setting.as_deref()
    }

    /// The setting the settings panel previews, if any.
    pub(crate) fn previewing(&self) -> Option<&str> {
        self.preview.as_deref()
    }

    /// Pi's `getTerminalTheme`: the reported background's appearance, else `COLORFGBG`'s, else
    /// dark.
    pub(crate) fn terminal_appearance(&self) -> Appearance {
        palette::detect_appearance(&self.reports, self.colorfgbg.as_deref())
    }

    /// Whether the terminal renders 24-bit color. Takes effect at the next install.
    pub(crate) fn set_truecolor(&mut self, truecolor: bool) {
        self.truecolor = truecolor;
    }

    /// Pi's `applyFromSettings`: install the theme that `--use-theme`, else the saved setting,
    /// names for the terminal's appearance, or `system` without either. When a setting names a
    /// theme that cannot load, install `system` and return Pi's notice.
    pub(crate) fn apply(&mut self) -> Option<String> {
        self.refresh(true)
    }

    /// Pi's `applyTerminalColors`: re-resolve with the terminal's new reports, so a `light/dark`
    /// pair can switch sides and `system` is solved again. It never returns a notice.
    pub(crate) fn on_reports(&mut self, reports: Reports) {
        self.reports = reports;
        self.refresh(false);
    }

    /// Pi's `preview`: show a setting highlighted in the Theme submenu, resolved as a setting is.
    /// A setting Pi cannot resolve shows the active theme, and one that cannot load shows
    /// `system`, without a notice. `None` ends the preview.
    pub(crate) fn preview(&mut self, setting: Option<String>) {
        self.preview = setting;
        self.refresh(false);
    }

    /// A theme chosen in the settings panel's Theme submenu and saved, even the saved one:
    /// Pi's `onThemeChange` calls `setThemeSetting`, which ends `--use-theme`, and the preview
    /// ends. The panel calls this only for a chosen theme, so a save of other settings keeps
    /// the theme and `--use-theme` as they are, as Pi keeps them.
    pub(crate) fn save(&mut self, setting: Option<String>) -> Option<String> {
        self.run_override = None;
        self.setting = setting;
        self.preview = None;
        self.apply()
    }

    fn refresh(&mut self, notify: bool) -> Option<String> {
        let appearance = self.terminal_appearance();
        let selected = self.run_override.as_deref().or(self.setting.as_deref());
        let wanted = selected
            .and_then(|selected| setting::resolve(selected, appearance))
            .unwrap_or(SYSTEM);
        let notice = match self.registry.find(wanted) {
            Ok(_) => {
                self.active = wanted.to_owned();
                None
            }
            Err(reason) => {
                let notice = (notify && selected.is_some()).then(|| {
                    format!(
                        "Failed to load theme \"{wanted}\": {reason}\nFell back to the system theme."
                    )
                });
                self.active = SYSTEM.to_owned();
                notice
            }
        };
        let shown = match &self.preview {
            Some(preview) => setting::resolve(preview, appearance).unwrap_or(&self.active),
            None => &self.active,
        };
        let styles = match self.registry.find(shown).unwrap_or(Found::System) {
            Found::System => ActiveStyles::system(&self.reports, self.truecolor),
            Found::Theme(theme) => ActiveStyles::theme(
                theme.style_table(self.truecolor),
                &self.reports,
                self.truecolor,
            ),
        };
        palette::install(styles);
        notice
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        palette::{fixtures, logo, role, with_styles},
        theme::{
            BUILTINS,
            registry::{self, Sources},
            tokens,
        },
    };
    use ratatui::style::Color;
    use std::{fs, path::PathBuf};

    /// A registry with custom themes `mint` (accent `#00ff88`) and `rose` (`#ff0088`), both
    /// copies of Pi's dark theme, and a broken `cracked.json` in the config theme directory.
    fn registry() -> (tempfile::TempDir, Registry) {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("config/themes");
        fs::create_dir_all(&dir).unwrap();
        for (name, accent) in [("mint", "#00ff88"), ("rose", "#ff0088")] {
            let mut document: serde_json::Value = serde_json::from_str(BUILTINS[0].1).unwrap();
            document["name"] = name.into();
            document["colors"]["accent"] = accent.into();
            fs::write(dir.join(format!("{name}.json")), document.to_string()).unwrap();
        }
        fs::write(dir.join("cracked.json"), "{}").unwrap();
        let registry = registry::build(&Sources {
            config: &root.path().join("config"),
            pi_agent_dir: None,
            home: None,
            cwd: root.path(),
            settings: &[],
            cli: &[] as &[PathBuf],
            no_themes: false,
        });
        (root, registry)
    }

    fn make(
        setting: Option<&str>,
        run_override: Option<&str>,
    ) -> (tempfile::TempDir, ThemeController) {
        let (root, registry) = registry();
        let mut controller = ThemeController::new(
            registry,
            setting.map(str::to_owned),
            run_override.map(str::to_owned),
            None,
        );
        controller.set_truecolor(true);
        (root, controller)
    }

    fn accent() -> Option<Color> {
        role("accent").fg
    }

    const MINT: Option<Color> = Some(Color::Rgb(0x00, 0xff, 0x88));
    const ROSE: Option<Color> = Some(Color::Rgb(0xff, 0x00, 0x88));

    /// A built-in theme's accent in truecolor.
    fn builtin_accent(name: &str) -> Option<Color> {
        let theme = crate::theme::builtin(name).unwrap();
        Some(theme.color(tokens::find("accent").unwrap()).terminal(true))
    }

    /// The system theme's accent before the terminal reports its colors.
    fn fallback_accent() -> Option<Color> {
        with_styles(ActiveStyles::system(&Reports::default(), true), accent)
    }

    #[test]
    fn a_file_theme_applies_with_no_terminal_reply() {
        let (_root, mut controller) = make(Some("mint"), None);
        assert_eq!(controller.apply(), None);
        assert_eq!(controller.active(), "mint");
        assert_eq!(accent(), MINT);
        // Without a setting, the system theme's ANSI fallback shows until the terminal reports.
        let (_root, mut controller) = make(None, None);
        assert_eq!(controller.apply(), None);
        assert_eq!(controller.active(), "system");
        assert_eq!(accent(), fallback_accent());
    }

    #[test]
    fn pairs_resolve_by_the_terminal_s_appearance() {
        let (_root, mut controller) = make(Some("light/dark"), None);
        // Unknown appearance is dark.
        controller.apply();
        assert_eq!(controller.active(), "dark");
        assert_eq!(accent(), builtin_accent("dark"));
        controller.on_reports(fixtures::light());
        assert_eq!(controller.active(), "light");
        assert_eq!(accent(), builtin_accent("light"));
        controller.on_reports(fixtures::dark());
        assert_eq!(controller.active(), "dark");
        // A single name ignores the appearance.
        let (_root, mut controller) = make(Some("rose"), None);
        controller.on_reports(fixtures::light());
        assert_eq!(controller.active(), "rose");
        assert_eq!(accent(), ROSE);
        // COLORFGBG decides until a background is reported.
        let (_root, registry) = registry();
        let mut controller = ThemeController::new(
            registry,
            Some("mint / rose".into()),
            None,
            Some("0;15".into()),
        );
        controller.apply();
        assert_eq!(controller.active(), "mint");
        controller.on_reports(fixtures::dark());
        assert_eq!(controller.active(), "rose");
    }

    #[test]
    fn an_unusable_setting_means_system_without_a_notice() {
        for setting in ["a/b/c", "/dark", "light/ "] {
            let (_root, mut controller) = make(Some(setting), None);
            assert_eq!(controller.apply(), None, "{setting}");
            assert_eq!(controller.active(), "system", "{setting}");
        }
    }

    #[test]
    fn a_theme_that_cannot_load_falls_back_with_pi_s_notice_only_when_set() {
        let (_root, mut controller) = make(Some("absent"), None);
        assert_eq!(
            controller.apply().as_deref(),
            Some(
                "Failed to load theme \"absent\": Theme not found: absent\n\
                 Fell back to the system theme."
            )
        );
        assert_eq!(controller.active(), "system");
        assert_eq!(accent(), fallback_accent());
        // Reports re-resolve silently.
        controller.on_reports(fixtures::dark());
        assert_eq!(controller.active(), "system");
        // A broken file in a theme directory gives its validation error, labelled by name.
        let (_root, mut controller) = make(None, Some("cracked"));
        let notice = controller.apply().unwrap();
        assert!(
            notice.starts_with("Failed to load theme \"cracked\": Invalid theme \"cracked\":\n"),
            "{notice}"
        );
        assert!(
            notice.ends_with("\nFell back to the system theme."),
            "{notice}"
        );
        // A pair reports the side it resolved to.
        let (_root, mut controller) = make(Some("absent-light/mint"), None);
        assert_eq!(controller.apply(), None);
        controller.on_reports(fixtures::light());
        assert_eq!(controller.active(), "system");
        assert!(
            controller
                .apply()
                .unwrap()
                .starts_with("Failed to load theme \"absent-light\"")
        );
    }

    #[test]
    fn preview_beats_the_run_override_which_beats_the_setting() {
        let (_root, mut controller) = make(Some("mint"), Some("rose"));
        controller.apply();
        assert_eq!(controller.active(), "rose");
        assert_eq!(accent(), ROSE);
        controller.preview(Some("light".into()));
        assert_eq!(accent(), builtin_accent("light"));
        assert_eq!(controller.active(), "rose");
        // A preview Pi cannot resolve shows the active theme; one that cannot load shows
        // system, and neither reports.
        controller.preview(Some("a/b/c".into()));
        assert_eq!(accent(), ROSE);
        controller.preview(Some("absent".into()));
        assert_eq!(accent(), fallback_accent());
        // A pair preview follows the terminal.
        controller.preview(Some("light/mint".into()));
        assert_eq!(accent(), MINT);
        controller.on_reports(fixtures::light());
        assert_eq!(accent(), builtin_accent("light"));
        controller.preview(None);
        assert_eq!(accent(), ROSE);
    }

    #[test]
    fn saving_a_chosen_theme_ends_the_run_override() {
        let (_root, mut controller) = make(Some("mint"), Some("rose"));
        controller.apply();
        // Saving ends the preview and `--use-theme`.
        controller.preview(Some("dark".into()));
        assert_eq!(controller.save(Some("light".into())), None);
        assert_eq!(controller.previewing(), None);
        assert_eq!(controller.run_override(), None);
        assert_eq!(controller.active(), "light");
        assert_eq!(accent(), builtin_accent("light"));
        // Choosing the saved theme again ends it too, as Pi's submenu does.
        let (_root, mut controller) = make(Some("mint"), Some("rose"));
        controller.apply();
        assert_eq!(accent(), ROSE);
        assert_eq!(controller.save(Some("mint".into())), None);
        assert_eq!(controller.active(), "mint");
        assert_eq!(accent(), MINT);
        // `system` is no setting, and a chosen theme that cannot load reports.
        assert_eq!(controller.save(None), None);
        assert_eq!(controller.active(), "system");
        assert!(controller.save(Some("absent".into())).is_some());
    }

    #[test]
    fn the_logo_keeps_its_colors_under_every_theme() {
        let (_root, mut controller) = make(Some("mint"), None);
        controller.on_reports(fixtures::dark());
        let dark_logo = logo();
        for setting in ["light", "dark", "rose", "system"] {
            controller.save(Some(setting.into()));
            assert_eq!(logo(), dark_logo, "{setting}");
        }
        assert_eq!(dark_logo[0].fg, Some(Color::Rgb(0xa1, 0x78, 0xff)));
    }
}
