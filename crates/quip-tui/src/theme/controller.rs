//! The upstream theme controller (`theme-controller.js`): the one place that installs the terminal's
//! styles. It resolves the theme setting against the terminal's appearance, falls back to the
//! `system` theme with the upstream notice, previews a highlighted theme, follows the terminal's color
//! reports, and, as the upstream theme watcher does, shows the edits to the file of the custom theme on
//! screen as they are saved.

use super::{
    Appearance,
    file::{self, ResolvedTheme},
    registry::{Found, Registry, SYSTEM},
    setting,
};
use crate::palette::{self, ActiveStyles, Reports};
use std::{
    path::PathBuf,
    time::{Duration, SystemTime},
};

/// How often the theme watch looks at the shown theme's file. A change is read once it has
/// held for one look, as the upstream watcher waits 100 ms for writes to stop.
pub(crate) const WATCH_INTERVAL: Duration = Duration::from_millis(250);

pub(crate) struct ThemeController {
    registry: Registry,
    /// The saved `[appearance] theme`.
    setting: Option<String>,
    /// `--use-theme`, cleared when a theme the user chose is saved.
    run_override: Option<String>,
    /// The setting highlighted in the settings panel's Theme submenu.
    preview: Option<String>,
    /// The theme the setting resolved to, or `system` after a fallback. A preview upstream cannot
    /// resolve keeps it.
    active: String,
    /// The terminal's color reports so far.
    reports: Reports,
    truecolor: bool,
    /// `COLORFGBG`, which decides the terminal's appearance until it reports its background.
    colorfgbg: Option<String>,
    /// The upstream theme watcher, while a custom theme is shown.
    watch: Option<Watch>,
}

/// The upstream theme watcher (`startThemeWatcher`): the file of the custom theme shown, in a theme
/// directory, read again once a change to it settles.
struct Watch {
    /// The theme shown, whose file this is.
    name: String,
    state: WatchState,
}

enum WatchState {
    /// The next look takes the first of these files that exists, `<config>/themes/<name>.json`
    /// before the compatible agent directory's, as upstream watches only a file that exists.
    Finding(Vec<PathBuf>),
    /// Watching `path`, as the last look saw it and as it was last read.
    Watching {
        path: PathBuf,
        seen: Option<Stamp>,
        read: Option<Stamp>,
    },
}

/// What the theme watch compares between looks: a file's length, modification time and inode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
    inode: u64,
}

impl Stamp {
    /// The stamp of a regular file, symlinks followed, or `None` for anything else.
    pub(crate) fn of(metadata: &std::fs::Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        metadata.is_file().then(|| Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            inode: metadata.ino(),
        })
    }
}

/// A watched theme file to read again off the UI thread.
#[derive(Debug)]
pub(crate) struct Reread {
    name: String,
    path: PathBuf,
}

impl Reread {
    /// The upstream `loadThemeFromPath`, within Quip's file cap. It blocks.
    pub(crate) fn run(self) -> Reloaded {
        let theme = file::read(&self.path)
            .and_then(|bytes| file::parse(&self.path.to_string_lossy(), &bytes))
            .ok();
        Reloaded {
            name: self.name,
            path: self.path,
            theme,
        }
    }
}

/// A watched theme file read again: its theme, or `None` when it did not load.
pub(crate) struct Reloaded {
    name: String,
    path: PathBuf,
    theme: Option<ResolvedTheme>,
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
            watch: None,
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

    /// The upstream `getTerminalTheme`: the reported background's appearance, else `COLORFGBG`'s, else
    /// dark.
    pub(crate) fn terminal_appearance(&self) -> Appearance {
        palette::detect_appearance(&self.reports, self.colorfgbg.as_deref())
    }

    /// Whether the terminal renders 24-bit color. Takes effect at the next install.
    pub(crate) fn set_truecolor(&mut self, truecolor: bool) {
        self.truecolor = truecolor;
    }

    /// The upstream `applyFromSettings`: install the theme that `--use-theme`, else the saved setting,
    /// names for the terminal's appearance, or `system` without either. When a setting names a
    /// theme that cannot load, install `system` and return the upstream notice.
    pub(crate) fn apply(&mut self) -> Option<String> {
        self.refresh(true)
    }

    /// The upstream `applyTerminalColors`: re-resolve with the terminal's new reports, so a `light/dark`
    /// pair can switch sides and `system` is solved again. It never returns a notice.
    pub(crate) fn on_reports(&mut self, reports: Reports) {
        self.reports = reports;
        self.refresh(false);
    }

    /// The upstream `preview`: show a setting highlighted in the Theme submenu, resolved as a setting is.
    /// A setting upstream cannot resolve shows the active theme, and one that cannot load shows
    /// `system`, without a notice. `None` ends the preview.
    pub(crate) fn preview(&mut self, setting: Option<String>) {
        self.preview = setting;
        self.refresh(false);
    }

    /// A theme chosen in the settings panel's Theme submenu and saved, even the saved one:
    /// The upstream `onThemeChange` calls `setThemeSetting`, which ends `--use-theme`, and the preview
    /// ends. The panel calls this only for a chosen theme, so a save of other settings keeps
    /// the theme and `--use-theme` as they are, as upstream keeps them.
    pub(crate) fn save(&mut self, setting: Option<String>) -> Option<String> {
        self.run_override = None;
        self.setting = setting;
        self.preview = None;
        self.apply()
    }

    /// The upstream `/reload`: the theme files loaded again and, when the settings could be read, the
    /// saved setting read again (`Some(None)` for none). `--use-theme` stays, a preview ends,
    /// and the watch starts over on the reloaded files. Then [`Self::apply`], with its notice.
    pub(crate) fn reload(
        &mut self,
        registry: Registry,
        setting: Option<Option<String>>,
    ) -> Option<String> {
        self.registry = registry;
        if let Some(setting) = setting {
            self.setting = setting;
        }
        self.preview = None;
        self.watch = None;
        self.apply()
    }

    /// Whether the theme watch looks at a file at its next tick.
    pub(crate) fn watching(&self) -> bool {
        self.watch.is_some()
    }

    /// The files the theme watch looks at next, in order: the shown theme's file in each theme
    /// directory until one exists, then that file.
    pub(crate) fn watched_files(&self) -> Vec<PathBuf> {
        match self.watch.as_ref().map(|watch| &watch.state) {
            None => Vec::new(),
            Some(WatchState::Finding(files)) => files.clone(),
            Some(WatchState::Watching { path, .. }) => vec![path.clone()],
        }
    }

    /// One look of the theme watch, given the stamp of each of [`Self::watched_files`] in
    /// order. Returns the file to read again once a change has held for a look. A missing
    /// file keeps the theme shown, and the watch reads it again once it is back, as the upstream does.
    pub(crate) fn watch_tick(&mut self, stamps: &[Option<Stamp>]) -> Option<Reread> {
        let watch = self.watch.as_mut()?;
        match &mut watch.state {
            WatchState::Finding(files) => {
                let found = files
                    .iter()
                    .zip(stamps)
                    .find_map(|(path, stamp)| Some((path.clone(), (*stamp)?)));
                match found {
                    Some((path, stamp)) => {
                        watch.state = WatchState::Watching {
                            path,
                            seen: Some(stamp),
                            read: Some(stamp),
                        };
                    }
                    None => self.watch = None,
                }
                None
            }
            WatchState::Watching { path, seen, read } => {
                let now = stamps.first().copied().flatten();
                let settled = now.is_some() && now == *seen && now != *read;
                *seen = now;
                if !settled {
                    return None;
                }
                *read = now;
                Some(Reread {
                    name: watch.name.clone(),
                    path: path.clone(),
                })
            }
        }
    }

    /// A watched file read again. Its theme replaces the one its name selected and shows at
    /// once, as the upstream watcher does. A file that did not load, or one the watch has moved on
    /// from, keeps the theme shown. Returns whether the styles changed.
    pub(crate) fn reloaded(&mut self, reloaded: Reloaded) -> bool {
        let current = self.watch.as_ref().is_some_and(|watch| {
            watch.name == reloaded.name
                && matches!(&watch.state, WatchState::Watching { path, .. } if *path == reloaded.path)
        });
        let Some(theme) = reloaded.theme.filter(|_| current) else {
            return false;
        };
        self.registry.replace(&reloaded.name, theme);
        self.refresh(false);
        true
    }

    /// Arm the upstream watcher for the theme shown, or stop it. Upstream watches neither `system` nor a
    /// theme named `dark` or `light`, even a custom one, and keeps watching the theme it
    /// already watches.
    fn arm(&mut self, shown: Option<String>) {
        let Some(name) = shown.filter(|name| !matches!(name.as_str(), "dark" | "light" | SYSTEM))
        else {
            self.watch = None;
            return;
        };
        if self.watch.as_ref().is_some_and(|watch| watch.name == name) {
            return;
        }
        let files: Vec<PathBuf> = self
            .registry
            .directories()
            .iter()
            .map(|dir| dir.join(format!("{name}.json")))
            .collect();
        self.watch = (!files.is_empty()).then_some(Watch {
            name,
            state: WatchState::Finding(files),
        });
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
        let (styles, watched) = match self.registry.find(shown).unwrap_or(Found::System) {
            Found::System => (ActiveStyles::system(&self.reports, self.truecolor), None),
            Found::Theme(theme) => (
                ActiveStyles::theme(
                    theme.style_table(self.truecolor),
                    &self.reports,
                    self.truecolor,
                ),
                Some(shown.to_owned()),
            ),
        };
        palette::install(styles);
        self.arm(watched);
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
    /// copies of the upstream dark theme, and a broken `cracked.json` in the config theme directory.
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
            agent_dir: None,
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
    fn a_theme_that_cannot_load_falls_back_with_the_upstream_notice_only_when_set() {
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
        // A preview upstream cannot resolve shows the active theme; one that cannot load shows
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
        // Choosing the saved theme again ends it too, as the upstream submenu does.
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

    /// The registry `make` builds, read again from the same directories.
    fn rebuild(root: &tempfile::TempDir) -> Registry {
        registry::build(&Sources {
            config: &root.path().join("config"),
            agent_dir: None,
            home: None,
            cwd: root.path(),
            settings: &[],
            cli: &[] as &[PathBuf],
            no_themes: false,
        })
    }

    #[test]
    fn a_reload_takes_new_files_and_the_saved_setting_but_keeps_use_theme() {
        let (root, mut controller) = make(Some("mint"), Some("rose"));
        controller.apply();
        controller.preview(Some("light".into()));
        write_theme(&root, "rose", "#123456");
        assert_eq!(
            controller.reload(rebuild(&root), Some(Some("dark".into()))),
            None
        );
        assert_eq!(controller.setting(), Some("dark"));
        assert_eq!(controller.run_override(), Some("rose"));
        assert_eq!(controller.previewing(), None);
        assert_eq!(controller.active(), "rose");
        assert_eq!(accent(), Some(Color::Rgb(0x12, 0x34, 0x56)));
        // Settings that could not be read keep the setting; a saved theme that cannot load
        // reports once `--use-theme` has ended.
        controller.save(Some("absent".into()));
        assert!(controller.reload(rebuild(&root), None).is_some());
        assert_eq!(controller.setting(), Some("absent"));
        assert_eq!(controller.reload(rebuild(&root), Some(None)), None);
        assert_eq!(controller.active(), "system");
    }

    fn stamp(len: u64, second: u64, inode: u64) -> Option<Stamp> {
        Some(Stamp {
            len,
            modified: Some(std::time::UNIX_EPOCH + Duration::from_secs(second)),
            inode,
        })
    }

    /// Write `name`'s theme file in the config theme directory, with `accent`.
    fn write_theme(root: &tempfile::TempDir, name: &str, accent: &str) {
        let mut document: serde_json::Value = serde_json::from_str(BUILTINS[0].1).unwrap();
        document["name"] = name.into();
        document["colors"]["accent"] = accent.into();
        fs::write(
            root.path().join(format!("config/themes/{name}.json")),
            document.to_string(),
        )
        .unwrap();
    }

    #[test]
    fn the_watch_shows_a_saved_edit_once_it_settles_and_keeps_the_last_good_theme() {
        let (root, mut controller) = make(Some("mint"), None);
        controller.apply();
        assert_eq!(accent(), MINT);
        let path = root.path().join("config/themes/mint.json");
        assert!(controller.watching());
        assert_eq!(controller.watched_files(), std::slice::from_ref(&path));
        // The first look finds the file, and an unchanged file is not read.
        assert!(controller.watch_tick(&[stamp(1, 1, 7)]).is_none());
        assert_eq!(controller.watched_files(), std::slice::from_ref(&path));
        assert!(controller.watch_tick(&[stamp(1, 1, 7)]).is_none());

        // A change is read once it holds for a look.
        write_theme(&root, "mint", "#123456");
        assert!(controller.watch_tick(&[stamp(2, 2, 7)]).is_none());
        assert!(controller.watch_tick(&[stamp(3, 3, 7)]).is_none());
        let read = controller.watch_tick(&[stamp(3, 3, 7)]).expect("a change");
        assert!(controller.reloaded(read.run()));
        assert_eq!(accent(), Some(Color::Rgb(0x12, 0x34, 0x56)));
        assert_eq!(controller.active(), "mint");

        // An invalid file keeps the last good theme, and is not read again until it changes.
        fs::write(&path, "{").unwrap();
        controller.watch_tick(&[stamp(1, 4, 7)]);
        let read = controller.watch_tick(&[stamp(1, 4, 7)]).expect("a change");
        assert!(!controller.reloaded(read.run()));
        assert_eq!(accent(), Some(Color::Rgb(0x12, 0x34, 0x56)));
        assert!(controller.watch_tick(&[stamp(1, 4, 7)]).is_none());

        // A missing file keeps it too, and once back, as an editor's atomic save puts a new
        // file in its place, it is read again.
        assert!(controller.watch_tick(&[None]).is_none());
        assert!(controller.watch_tick(&[None]).is_none());
        assert!(controller.watching());
        write_theme(&root, "mint", "#00ff88");
        assert!(controller.watch_tick(&[stamp(9, 5, 8)]).is_none());
        let read = controller
            .watch_tick(&[stamp(9, 5, 8)])
            .expect("a new file");
        assert!(controller.reloaded(read.run()));
        assert_eq!(accent(), MINT);
    }

    #[test]
    fn the_watch_follows_the_theme_shown_and_drops_a_read_it_moved_on_from() {
        let (root, mut controller) = make(Some("mint"), None);
        controller.apply();
        controller.watch_tick(&[stamp(1, 1, 7)]);
        write_theme(&root, "mint", "#123456");
        controller.watch_tick(&[stamp(2, 2, 7)]);
        let read = controller.watch_tick(&[stamp(2, 2, 7)]).expect("a change");
        // Upstream watches neither the built-ins nor `system`.
        for setting in [Some("dark"), Some("light"), None] {
            controller.save(setting.map(str::to_owned));
            assert!(!controller.watching(), "{setting:?}");
        }
        assert!(!controller.reloaded(read.run()));
        assert_eq!(accent(), fallback_accent());
        // A preview is shown, so its file is watched, as the upstream `setTheme` starts the watcher.
        controller.preview(Some("rose".into()));
        assert_eq!(
            controller.watched_files(),
            [root.path().join("config/themes/rose.json")]
        );
        controller.preview(None);
        assert!(!controller.watching());
        // A theme whose file is in no theme directory is not watched.
        let mut document: serde_json::Value = serde_json::from_str(BUILTINS[0].1).unwrap();
        document["name"] = "elsewhere".into();
        let elsewhere = root.path().join("elsewhere.json");
        fs::write(&elsewhere, document.to_string()).unwrap();
        let registry = registry::build(&Sources {
            config: &root.path().join("config"),
            agent_dir: None,
            home: None,
            cwd: root.path(),
            settings: &[elsewhere],
            cli: &[] as &[PathBuf],
            no_themes: false,
        });
        let mut controller = ThemeController::new(registry, Some("elsewhere".into()), None, None);
        controller.apply();
        assert_eq!(controller.active(), "elsewhere");
        assert!(controller.watching());
        assert!(controller.watch_tick(&[None]).is_none());
        assert!(!controller.watching());
        // A custom `dark` is not watched either.
        write_theme(&root, "dark", "#123456");
        let mut controller = ThemeController::new(rebuild(&root), Some("dark".into()), None, None);
        controller.set_truecolor(true);
        controller.apply();
        assert_eq!(accent(), Some(Color::Rgb(0x12, 0x34, 0x56)));
        assert!(!controller.watching());
    }

    #[test]
    fn the_watch_prefers_the_config_directory_and_replaces_the_theme_wherever_it_loaded_from() {
        let root = tempfile::tempdir().unwrap();
        let agent = root.path().join("agent");
        fs::create_dir_all(agent.join("themes")).unwrap();
        fs::create_dir_all(root.path().join("config/themes")).unwrap();
        let mut document: serde_json::Value = serde_json::from_str(BUILTINS[0].1).unwrap();
        document["name"] = "mint".into();
        document["colors"]["accent"] = "#00ff88".into();
        // The theme loads from `theme_paths`, while both theme directories hold a file of its
        // name, as the upstream watcher looks in its own directory whatever the theme's source.
        let listed = root.path().join("listed.json");
        fs::write(&listed, document.to_string()).unwrap();
        fs::write(agent.join("themes/mint.json"), document.to_string()).unwrap();
        let registry = registry::build(&Sources {
            config: &root.path().join("config"),
            agent_dir: Some(&agent),
            home: None,
            cwd: root.path(),
            settings: &[listed],
            cli: &[] as &[PathBuf],
            no_themes: false,
        });
        let mut controller = ThemeController::new(registry, Some("mint".into()), None, None);
        controller.set_truecolor(true);
        controller.apply();
        let files = controller.watched_files();
        assert_eq!(
            files,
            [
                root.path().join("config/themes/mint.json"),
                agent.join("themes/mint.json")
            ]
        );
        // The config directory has no such file, so the agent directory's is watched.
        assert!(controller.watch_tick(&[None, stamp(1, 1, 7)]).is_none());
        assert_eq!(controller.watched_files(), [agent.join("themes/mint.json")]);
        document["colors"]["accent"] = "#123456".into();
        fs::write(agent.join("themes/mint.json"), document.to_string()).unwrap();
        controller.watch_tick(&[stamp(2, 2, 7)]);
        let read = controller.watch_tick(&[stamp(2, 2, 7)]).expect("a change");
        assert!(controller.reloaded(read.run()));
        assert_eq!(accent(), Some(Color::Rgb(0x12, 0x34, 0x56)));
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
