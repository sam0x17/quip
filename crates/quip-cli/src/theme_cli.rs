//! `quip theme check`: theme files loaded by the terminal's own rules, with
//! the terminal's `[Theme conflicts]` text for their problems. Themes belong
//! to the terminal client, so this reads files and settings only and needs
//! no daemon.

use clap::Subcommand;
use quip_runtime::{
    RuntimePaths,
    settings::{Settings, SettingsError, SettingsStore},
};
use std::{
    io::{self, Write},
    path::PathBuf,
};

#[derive(Subcommand)]
pub enum ThemeAction {
    /// Load theme files as the terminal does and report their problems.
    #[command(
        long_about = "Load theme files as the terminal does when it starts, with the saved theme_paths and the themes directories, and report each problem with the text the terminal shows under [Theme conflicts]: a file that does not load, with why, or a name that another theme file also defines. Each theme that loads is named with its appearance and file.

Without PATH, every theme file the terminal loads is checked, and so is the saved theme setting. A theme named system is reported too, since the terminal never uses it.

Exit status: 0 without problems, 1 with any."
    )]
    Check {
        /// Theme files, or directories of them, to check. A relative path
        /// starts at the working directory and a leading ~ names the home
        /// directory.
        #[arg(value_name = "PATH")]
        paths: Vec<PathBuf>,
    },
}

/// The check found problems, which it printed; `main` exits 1.
#[derive(Debug)]
pub(crate) struct ProblemsFound;

impl std::fmt::Display for ProblemsFound {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("theme problems found")
    }
}

impl std::error::Error for ProblemsFound {}

pub fn run(paths: &RuntimePaths, action: ThemeAction) -> Result<(), Box<dyn std::error::Error>> {
    let ThemeAction::Check { paths: files } = action;
    // The terminal reads theme_paths and the theme setting from the saved
    // settings, and without a file uses neither.
    let (settings, unread) = match SettingsStore::open(&paths.config).and_then(|store| store.load())
    {
        Ok(snapshot) => (snapshot.settings, None),
        Err(SettingsError::Missing) => (Settings::default(), None),
        Err(error) => (Settings::default(), Some(error.to_string())),
    };
    let report = quip_tui::theme_files::check(&quip_tui::theme_files::CheckOptions {
        config: &paths.config,
        theme_paths: &settings.theme_paths,
        theme: settings.appearance.theme.as_deref(),
        settings_error: unread.as_deref(),
        files: &files,
    });
    let mut stdout = io::stdout().lock();
    for line in &report.lines {
        writeln!(stdout, "{line}")?;
    }
    stdout.flush()?;
    if report.problems > 0 {
        return Err(ProblemsFound.into());
    }
    Ok(())
}
