//! What the terminal can show: inline images, OSC 8 hyperlinks and 24-bit
//! color. Quip recognizes the terminal from its environment, then applies the
//! `QUIP_*` environment overrides, then the `[ui.terminal]` settings, each over
//! the one before. The client reads its own environment here, which is the
//! user's terminal.

use quip_types::{ImageProtocolPreference, TerminalPreferences};
use std::{
    collections::BTreeMap,
    io,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// `1` turns OSC 8 hyperlinks on and `0` off, over detection.
pub(crate) const HYPERLINKS_VAR: &str = "QUIP_HYPERLINKS";
/// `1` turns 24-bit color on and `0` off, over detection.
pub(crate) const TRUE_COLOR_VAR: &str = "QUIP_TRUE_COLOR";
/// `kitty` or `iterm2` names the inline image protocol, and `none` or `0`
/// turns images off, over detection.
pub(crate) const IMAGE_PROTOCOL_VAR: &str = "QUIP_IMAGE_PROTOCOL";

/// How long tmux has to report its client's features.
const TMUX_FEATURES_TIMEOUT: Duration = Duration::from_millis(250);

/// The variables detection reads.
const VARIABLES: [&str; 18] = [
    "TERM",
    "TERM_PROGRAM",
    "TERMINAL_EMULATOR",
    "COLORTERM",
    "TMUX",
    "STY",
    "ORCA_IMAGE_PROTOCOL",
    "KITTY_WINDOW_ID",
    "GHOSTTY_RESOURCES_DIR",
    "WEZTERM_PANE",
    "WARP_SESSION_ID",
    "WARP_TERMINAL_SESSION_UUID",
    "ITERM_SESSION_ID",
    "WT_SESSION",
    "ALACRITTY_WINDOW_ID",
    HYPERLINKS_VAR,
    TRUE_COLOR_VAR,
    IMAGE_PROTOCOL_VAR,
];

/// An inline image protocol.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ImageProtocol {
    /// The kitty graphics protocol.
    Kitty,
    /// iTerm2's inline images.
    Iterm2,
}

impl ImageProtocol {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Kitty => "kitty",
            Self::Iterm2 => "iterm2",
        }
    }
}

/// What the terminal can show. The default is what an unknown terminal gets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct TerminalCapabilities {
    /// The inline image protocol, if any.
    pub(crate) images: Option<ImageProtocol>,
    /// 24-bit color. Without it colors are drawn from the 256-color palette.
    pub(crate) true_color: bool,
    /// OSC 8 hyperlinks.
    pub(crate) hyperlinks: bool,
}

impl TerminalCapabilities {
    const fn new(images: Option<ImageProtocol>, true_color: bool, hyperlinks: bool) -> Self {
        Self {
            images,
            true_color,
            hyperlinks,
        }
    }

    /// The protocol's name, or `none`.
    pub(crate) fn images_name(self) -> &'static str {
        self.images.map_or("none", ImageProtocol::name)
    }
}

/// The variables detection reads, as the terminal had them when Quip
/// started. A value that is not UTF-8 is read lossily.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Environment(BTreeMap<&'static str, String>);

impl Environment {
    /// This process's environment.
    pub(crate) fn current() -> Self {
        Self(
            VARIABLES
                .into_iter()
                .filter_map(|name| {
                    let value = std::env::var_os(name)?;
                    Some((name, value.to_string_lossy().into_owned()))
                })
                .collect(),
        )
    }

    /// Only the variables given, by name.
    #[cfg(test)]
    pub(crate) fn of(pairs: &[(&'static str, &str)]) -> Self {
        Self(
            pairs
                .iter()
                .map(|(name, value)| (*name, (*value).to_owned()))
                .collect(),
        )
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }

    /// Whether the variable is set and not empty.
    fn present(&self, name: &str) -> bool {
        self.get(name).is_some_and(|value| !value.is_empty())
    }

    /// Some fonts leave gaps between rows of Braille or draw half circles
    /// shorter than the adjacent blocks. Choose glyphs on the client, even
    /// when the chat is remote. An inherited iTerm session can outlive it.
    fn solid_glyphs(&self) -> bool {
        if self.lower("TERM").contains("ghostty") || self.present("GHOSTTY_RESOURCES_DIR") {
            return false;
        }
        match self.lower("TERM_PROGRAM").as_str() {
            "apple_terminal" | "iterm.app" | "iterm2" => true,
            "" => self.present("ITERM_SESSION_ID"),
            _ => false,
        }
    }

    /// OSC 22 names for a pointing hand on direct terminal connections.
    /// Multiplexers may inherit the outer terminal's environment.
    pub(crate) fn hand_cursor(&self) -> Option<&'static str> {
        let term = self.lower("TERM");
        if self.present("TMUX")
            || self.present("STY")
            || term.starts_with("tmux")
            || term.starts_with("screen")
        {
            return None;
        }
        match self.lower("TERM_PROGRAM").as_str() {
            "iterm.app" => Some("hand2"),
            "kitty" | "ghostty" => Some("pointer"),
            "" if matches!(term.as_str(), "xterm-kitty" | "xterm-ghostty")
                || self.present("KITTY_WINDOW_ID")
                || self.present("GHOSTTY_RESOURCES_DIR") =>
            {
                Some("pointer")
            }
            "" if self.present("ITERM_SESSION_ID") => Some("hand2"),
            _ => None,
        }
    }

    /// The value in lower case, or empty when unset.
    fn lower(&self, name: &str) -> String {
        self.get(name).map(str::to_lowercase).unwrap_or_default()
    }
}

/// What the terminal's environment alone says. `tmux_hyperlinks` is asked
/// only inside tmux, which forwards OSC 8 links only when its client has the
/// feature.
fn from_environment(
    environment: &Environment,
    tmux_hyperlinks: impl FnOnce() -> bool,
) -> TerminalCapabilities {
    use ImageProtocol::{Iterm2, Kitty};
    let caps = TerminalCapabilities::new;
    let program = environment.lower("TERM_PROGRAM");
    let emulator = environment.lower("TERMINAL_EMULATOR");
    let term = environment.lower("TERM");
    let colorterm = environment.lower("COLORTERM");
    let true_color_hint =
        matches!(colorterm.as_str(), "truecolor" | "24bit") || term.ends_with("-direct");
    // Images are unreliable inside tmux, and links pass only when tmux says
    // it forwards them.
    if environment.present("TMUX") || term.starts_with("tmux") {
        return caps(None, true_color_hint, tmux_hyperlinks());
    }
    // screen forwards no links, and draws 24-bit color only with its
    // `truecolor` option, which an inherited COLORTERM cannot tell.
    if term.starts_with("screen") {
        return caps(None, term.ends_with("-direct"), false);
    }
    // Checked before the outer terminal's variables, which can leak into its
    // panes.
    if program == "herdr" {
        return caps(Some(Kitty), true_color_hint, true);
    }
    if program == "rex" {
        return caps(Some(Kitty), true, true);
    }
    // Orca advertises kitty images only through its own variable.
    if program == "orca" && environment.get("ORCA_IMAGE_PROTOCOL") == Some("kitty") {
        return caps(Some(Kitty), true, true);
    }
    if environment.present("KITTY_WINDOW_ID") || program == "kitty" {
        return caps(Some(Kitty), true, true);
    }
    if program == "ghostty"
        || term.contains("ghostty")
        || environment.present("GHOSTTY_RESOURCES_DIR")
    {
        return caps(Some(Kitty), true, true);
    }
    if environment.present("WEZTERM_PANE") || program == "wezterm" {
        return caps(Some(Kitty), true, true);
    }
    if program == "warpterminal"
        || environment.present("WARP_SESSION_ID")
        || environment.present("WARP_TERMINAL_SESSION_UUID")
    {
        return caps(Some(Kitty), true, true);
    }
    if environment.present("ITERM_SESSION_ID") || program == "iterm.app" {
        return caps(Some(Iterm2), true, true);
    }
    if environment.present("WT_SESSION") {
        return caps(None, true, true);
    }
    // Alacritty sets no TERM_PROGRAM: TERM names it when its terminfo entry
    // is installed, and ALACRITTY_WINDOW_ID is set on Unix and macOS.
    let alacritty = program == "alacritty"
        || term.starts_with("alacritty")
        || environment.present("ALACRITTY_WINDOW_ID");
    if alacritty || program == "vscode" || program == "zed" {
        return caps(None, true, true);
    }
    if emulator == "jetbrains-jediterm" {
        return caps(None, true, false);
    }
    // An unknown terminal may swallow OSC 8 and with it the link's target, so
    // links stay off unless the terminal is known to draw them.
    caps(None, true_color_hint, false)
}

/// `1` or `0`; anything else leaves detection alone.
fn flag(value: Option<&str>) -> Option<bool> {
    match value {
        Some("1") => Some(true),
        Some("0") => Some(false),
        _ => None,
    }
}

/// Detection, then the `QUIP_*` environment overrides. An override of
/// hyperlinks means tmux is not asked.
pub(crate) fn detect(
    environment: &Environment,
    tmux_hyperlinks: impl FnOnce() -> bool,
) -> TerminalCapabilities {
    let hyperlinks = flag(environment.get(HYPERLINKS_VAR));
    let mut capabilities =
        from_environment(environment, || hyperlinks.unwrap_or_else(tmux_hyperlinks));
    match environment
        .get(IMAGE_PROTOCOL_VAR)
        .map(str::to_lowercase)
        .as_deref()
    {
        Some("kitty") => capabilities.images = Some(ImageProtocol::Kitty),
        Some("iterm2") => capabilities.images = Some(ImageProtocol::Iterm2),
        Some("none" | "0") => capabilities.images = None,
        _ => {}
    }
    if let Some(true_color) = flag(environment.get(TRUE_COLOR_VAR)) {
        capabilities.true_color = true_color;
    }
    if let Some(hyperlinks) = hyperlinks {
        capabilities.hyperlinks = hyperlinks;
    }
    capabilities
}

/// Detection and its environment overrides, then each `[ui.terminal]` value
/// other than `auto` over them, so a protocol named there applies even
/// inside tmux or screen. tmux is asked for its features, with
/// `tmux_features`, only when nothing overrides hyperlinks.
pub(crate) fn resolve(
    environment: &Environment,
    preferences: &TerminalPreferences,
    tmux_features: impl FnOnce() -> Option<String>,
) -> TerminalCapabilities {
    let hyperlinks = preferences.hyperlinks.value();
    let mut capabilities = detect(environment, || {
        hyperlinks.unwrap_or_else(|| forwards_hyperlinks(tmux_features().as_deref()))
    });
    match preferences.images {
        ImageProtocolPreference::Auto => {}
        ImageProtocolPreference::Kitty => capabilities.images = Some(ImageProtocol::Kitty),
        ImageProtocolPreference::Iterm2 => capabilities.images = Some(ImageProtocol::Iterm2),
        ImageProtocolPreference::Off => capabilities.images = None,
    }
    if let Some(true_color) = preferences.true_color.value() {
        capabilities.true_color = true_color;
    }
    if let Some(hyperlinks) = hyperlinks {
        capabilities.hyperlinks = hyperlinks;
    }
    capabilities
}

/// Whether tmux's `client_termfeatures` list holds `hyperlinks`. No answer
/// means no.
fn forwards_hyperlinks(features: Option<&str>) -> bool {
    features.is_some_and(|features| {
        features
            .split(',')
            .any(|feature| feature.trim() == "hyperlinks")
    })
}

/// Resolves the capabilities again when the settings change, with the
/// environment read once. Inside tmux only links depend on tmux's answer, so
/// it is asked when links are first needed rather than before the first
/// frame, and at most once.
pub(crate) struct Detector {
    environment: Environment,
    pub(crate) solid_glyphs: bool,
    /// tmux's answer, once it has been asked.
    tmux_features: Option<Option<String>>,
    ask_tmux: fn() -> Option<String>,
}

impl Detector {
    pub(crate) fn new(environment: Environment, ask_tmux: fn() -> Option<String>) -> Self {
        Self {
            solid_glyphs: environment.solid_glyphs(),
            environment,
            tmux_features: None,
            ask_tmux,
        }
    }

    /// This process's environment and its tmux.
    pub(crate) fn current() -> Self {
        Self::new(Environment::current(), tmux_client_features)
    }

    /// What the terminal can show with `preferences`, without asking tmux.
    /// Until [`Self::hyperlinks`] has asked it, links inside tmux are off
    /// unless an override turns them on.
    pub(crate) fn resolve(&self, preferences: &TerminalPreferences) -> TerminalCapabilities {
        resolve(&self.environment, preferences, || {
            self.tmux_features.clone().flatten()
        })
    }

    /// Whether the terminal shows links with `preferences`. Inside tmux the
    /// first call that needs its answer asks it, for at most 250 ms.
    pub(crate) fn hyperlinks(&mut self, preferences: &TerminalPreferences) -> bool {
        let Self {
            environment,
            tmux_features,
            ask_tmux,
            ..
        } = self;
        resolve(environment, preferences, || {
            tmux_features.get_or_insert_with(*ask_tmux).clone()
        })
        .hyperlinks
    }
}

/// The features of the tmux client this terminal runs in.
fn tmux_client_features() -> Option<String> {
    tmux_display("#{client_termfeatures}", TMUX_FEATURES_TIMEOUT)
}

/// What `tmux display-message -p FORMAT` prints, run without a shell, or
/// `None` when tmux fails or takes longer than `timeout`.
pub(crate) fn tmux_display(format: &str, timeout: Duration) -> Option<String> {
    let mut child = Command::new("tmux")
        .args(["display-message", "-p", format])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut output = String::new();
    io::Read::read_to_string(&mut child.stdout.take()?, &mut output).ok()?;
    Some(output)
}

#[cfg(test)]
mod tests;
