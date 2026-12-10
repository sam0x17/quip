//! Terminal palette discovery for the default Pi-compatible theme.

mod oklab;
mod system;

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::style::{Color, Modifier, Style};
use std::{
    io::{self, Write},
    sync::RwLock,
    time::{Duration, Instant},
};

pub(super) type Rgb = [u8; 3];
static STYLES: RwLock<Option<TerminalStyles>> = RwLock::new(None);

const INITIAL_WAIT: Duration = Duration::from_millis(100);
const REPLY_GAP: Duration = Duration::from_millis(40);
const MAX_REPLY: usize = 32;
const PREFIXES: [&str; 3] = ["4;", "10;", "11;"];

pub(crate) fn role(name: &str) -> Style {
    let Some(index) = system::index(name) else {
        return Style::default();
    };
    #[cfg(test)]
    if let Some(style) = TestPalette::read(|styles| {
        styles
            .theme
            .as_ref()
            .map_or_else(|| system::fallback(index), |theme| theme[index])
    }) {
        return style;
    }
    STYLES
        .read()
        .ok()
        .and_then(|styles| styles.as_ref()?.theme.as_ref().map(|theme| theme[index]))
        .unwrap_or_else(|| system::fallback(index))
}

#[derive(PartialEq, Eq)]
struct TerminalStyles {
    theme: Option<system::Styles>,
    logo: [Style; 2],
}

pub(crate) fn logo() -> [Style; 2] {
    #[cfg(test)]
    if let Some(logo) = TestPalette::read(|styles| styles.logo) {
        return logo;
    }
    STYLES
        .read()
        .ok()
        .and_then(|styles| styles.as_ref().map(|styles| styles.logo))
        .unwrap_or_else(|| logo_styles(None, false))
}

/// xterm's 16 colors, which the PTY harness's terminal reports.
#[cfg(test)]
const XTERM_COLORS: [u32; 16] = [
    0x000000, 0xcd0000, 0x00cd00, 0xcdcd00, 0x0000ee, 0xcd00cd, 0x00cdcd, 0xe5e5e5, 0x7f7f7f,
    0xff0000, 0x00ff00, 0xffff00, 0x5c5cff, 0xff00ff, 0x00ffff, 0xffffff,
];

/// A palette for screen tests. It is installed on the test's thread, ahead
/// of the global probed palette, so a screen never depends on a probe or on
/// which tests ran before it.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TestPalette {
    /// Solved from the color replies of the PTY harness's terminal: a dark
    /// background, xterm's 16 colors and truecolor.
    Dark,
    /// A terminal that answers no color query: Pi's ANSI fallback.
    Fallback,
}

#[cfg(test)]
thread_local! {
    static INSTALLED: std::cell::RefCell<Option<(TestPalette, TerminalStyles)>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
impl TestPalette {
    /// Install this palette on the current thread until the guard drops.
    pub(crate) fn install(self) -> InstalledPalette {
        let styles = match self {
            Self::Dark => {
                let rgb = |value: u32| Some([(value >> 16) as u8, (value >> 8) as u8, value as u8]);
                let reports = Reports {
                    foreground: rgb(0xe5e5e7),
                    background: rgb(0x101015),
                    palette: XTERM_COLORS.map(rgb),
                };
                TerminalStyles {
                    theme: Some(system::solve(&reports, true).expect("the dark palette solves")),
                    logo: logo_styles(reports.background, true),
                }
            }
            Self::Fallback => TerminalStyles {
                theme: None,
                logo: logo_styles(None, false),
            },
        };
        InstalledPalette {
            previous: INSTALLED.replace(Some((self, styles))),
        }
    }

    /// The palette installed on the current thread.
    pub(crate) fn installed() -> Option<Self> {
        INSTALLED.with_borrow(|installed| installed.as_ref().map(|(palette, _)| *palette))
    }

    fn read<T>(read: impl FnOnce(&TerminalStyles) -> T) -> Option<T> {
        INSTALLED.with_borrow(|installed| installed.as_ref().map(|(_, styles)| read(styles)))
    }
}

/// Restores the previously installed test palette when dropped.
#[cfg(test)]
#[must_use = "the palette is uninstalled when the guard drops"]
pub(crate) struct InstalledPalette {
    previous: Option<(TestPalette, TerminalStyles)>,
}

#[cfg(test)]
impl Drop for InstalledPalette {
    fn drop(&mut self) {
        INSTALLED.set(self.previous.take());
    }
}

fn logo_styles(background: Option<Rgb>, truecolor: bool) -> [Style; 2] {
    const DARK_TERMINAL: [Rgb; 2] = [[0xa1, 0x78, 0xff], [0x49, 0xa7, 0xff]];
    const LIGHT_TERMINAL: [Rgb; 2] = [[0x69, 0x37, 0xd4], [0x14, 0x67, 0xc2]];
    let colors = match background {
        Some(background) => {
            let contrast = |pair: [Rgb; 2]| {
                system::contrast(pair[0], background).min(system::contrast(pair[1], background))
            };
            if contrast(DARK_TERMINAL) >= contrast(LIGHT_TERMINAL) {
                DARK_TERMINAL
            } else {
                LIGHT_TERMINAL
            }
        }
        None => [[0x87, 0x5f, 0xff], [0x00, 0x87, 0xff]],
    };
    colors.map(|color| {
        Style::new()
            .fg(display_color(color, truecolor))
            .add_modifier(Modifier::BOLD)
    })
}

pub(crate) fn editor_border(thinking: &str) -> Style {
    role(match thinking {
        "minimal" => "thinkingMinimal",
        "low" => "thinkingLow",
        "medium" => "thinkingMedium",
        "high" => "thinkingHigh",
        "xhigh" => "thinkingXhigh",
        "max" => "thinkingMax",
        _ => "thinkingOff",
    })
}

#[derive(Default)]
pub(super) struct Reports {
    foreground: Option<Rgb>,
    background: Option<Rgb>,
    palette: [Option<Rgb>; 16],
}

impl Reports {
    fn accept(&mut self, payload: &str) -> Option<bool> {
        let (code, payload) = payload.split_once(';')?;
        let target = match code {
            "10" => &mut self.foreground,
            "11" => &mut self.background,
            "4" => {
                let (index, value) = payload.split_once(';')?;
                let target = self.palette.get_mut(index.parse::<usize>().ok()?)?;
                return replace_color(target, value);
            }
            _ => return None,
        };
        replace_color(target, payload)
    }

    fn complete(&self) -> bool {
        self.foreground.is_some()
            && self.background.is_some()
            && self.palette.iter().all(Option::is_some)
    }
}

fn replace_color(target: &mut Option<Rgb>, value: &str) -> Option<bool> {
    let color = Some(parse_color(value)?);
    let changed = *target != color;
    *target = color;
    Some(changed)
}

fn parse_color(response: &str) -> Option<Rgb> {
    if let Some(hex) = response.strip_prefix('#') {
        if !matches!(hex.len(), 6 | 12) || !hex.is_ascii() {
            return None;
        }
        let width = hex.len() / 3;
        return Some([
            parse_channel(&hex[..width])?,
            parse_channel(&hex[width..width * 2])?,
            parse_channel(&hex[width * 2..])?,
        ]);
    }
    let (mode, value) = response.split_once(':')?;
    if !mode.eq_ignore_ascii_case("rgb") && !mode.eq_ignore_ascii_case("rgba") {
        return None;
    }
    let mut channels = value.split('/');
    let value = [
        parse_channel(channels.next()?)?,
        parse_channel(channels.next()?)?,
        parse_channel(channels.next()?)?,
    ];
    if mode.eq_ignore_ascii_case("rgba") {
        parse_channel(channels.next()?)?;
    }
    channels.next().is_none().then_some(value)
}

fn parse_channel(channel: &str) -> Option<u8> {
    let digits = channel.len();
    if !(1..=4).contains(&digits) || !channel.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let channel = u32::from_str_radix(channel, 16).ok()?;
    let max = (1 << (4 * digits)) - 1;
    Some(((channel * 255 + max / 2) / max) as u8)
}

/// crossterm exposes OSC bytes as an Alt-] key followed by ordinary character
/// keys. Match complete color reports at this boundary to preserve ordering
/// with typing, paste and resize events without a competing stdin reader.
pub(crate) struct Probe {
    started: Instant,
    deadline: Option<Instant>,
    pending: Vec<Event>,
    payload: String,
    reports: Reports,
    changed: bool,
    complete: bool,
    truecolor: bool,
}

impl Probe {
    /// Run after entering raw mode so terminal replies arrive without line buffering.
    pub(crate) fn query() -> Self {
        let mut probe = Self::new(Instant::now(), supports_truecolor());
        if let Ok(mut styles) = STYLES.write() {
            *styles = Some(TerminalStyles {
                theme: None,
                logo: logo_styles(None, probe.truecolor),
            });
        }
        let stdout = io::stdout();
        let mut output = stdout.lock();
        let result = (|| {
            write!(output, "\x1b]10;?\x07\x1b]11;?\x07")?;
            for index in 0..16 {
                write!(output, "\x1b]4;{index};?\x07")?;
            }
            output.flush()
        })();
        probe.complete = result.is_err();
        probe
    }

    fn new(started: Instant, truecolor: bool) -> Self {
        Self {
            started,
            deadline: None,
            pending: Vec::new(),
            payload: String::new(),
            reports: Reports::default(),
            changed: false,
            complete: false,
            truecolor,
        }
    }

    /// Report whether a new palette was applied and forward every event outside
    /// a recognized, complete OSC report.
    pub(crate) fn filter(&mut self, event: Event, mut deliver: impl FnMut(Event)) -> bool {
        if self.complete {
            deliver(event);
            return false;
        }
        let now = Instant::now();
        let applied = self.tick_at(now, &mut deliver);
        if !self.pending.is_empty() {
            if matches_key(&event, 'g', KeyModifiers::CONTROL)
                || matches_key(&event, '\\', KeyModifiers::ALT)
            {
                if let Some(changed) = self.reports.accept(&self.payload) {
                    self.pending.clear();
                    self.payload.clear();
                    self.deadline = None;
                    self.changed |= changed;
                    self.complete = self.reports.complete();
                    return self.apply_if_ready(now) || applied;
                }
            } else if let Some(ch) = report_character(&event) {
                self.payload.push(ch);
                if self.payload.len() <= MAX_REPLY && is_report_prefix(&self.payload) {
                    self.pending.push(event);
                    self.deadline = Some(now + REPLY_GAP);
                    return applied;
                }
            }
            self.release(&mut deliver);
        }
        if matches_key(&event, ']', KeyModifiers::ALT) {
            self.pending.push(event);
            self.deadline = Some(now + REPLY_GAP);
        } else {
            deliver(event);
        }
        applied
    }

    pub(crate) fn needs_tick(&self) -> bool {
        self.deadline.is_some() || self.changed
    }

    pub(crate) fn tick(&mut self, mut deliver: impl FnMut(Event)) -> bool {
        self.tick_at(Instant::now(), &mut deliver)
    }

    fn tick_at(&mut self, now: Instant, deliver: &mut impl FnMut(Event)) -> bool {
        if self.deadline.is_some_and(|deadline| deadline <= now) {
            self.release(deliver);
        }
        self.apply_if_ready(now)
    }

    fn release(&mut self, deliver: &mut impl FnMut(Event)) {
        self.pending.drain(..).for_each(deliver);
        self.payload.clear();
        self.deadline = None;
    }

    fn apply_if_ready(&mut self, now: Instant) -> bool {
        if !self.changed || (!self.complete && now.duration_since(self.started) < INITIAL_WAIT) {
            return false;
        }
        self.changed = false;
        let styles = TerminalStyles {
            theme: system::solve(&self.reports, self.truecolor),
            logo: logo_styles(self.reports.background, self.truecolor),
        };
        if let Ok(mut current) = STYLES.write()
            && current.as_ref() != Some(&styles)
        {
            *current = Some(styles);
            return true;
        }
        false
    }
}

fn matches_key(event: &Event, character: char, modifiers: KeyModifiers) -> bool {
    matches!(
        event,
        Event::Key(KeyEvent { code: KeyCode::Char(ch), modifiers: actual, kind: KeyEventKind::Press, .. })
            if *ch == character && *actual == modifiers
    )
}

fn report_character(event: &Event) -> Option<char> {
    let Event::Key(KeyEvent {
        code: KeyCode::Char(ch),
        modifiers,
        kind: KeyEventKind::Press,
        ..
    }) = event
    else {
        return None;
    };
    (modifiers.difference(KeyModifiers::SHIFT).is_empty()
        && (ch.is_ascii_alphanumeric() || matches!(ch, ':' | '/' | ';' | '#')))
    .then_some(*ch)
}

fn is_report_prefix(payload: &str) -> bool {
    PREFIXES.iter().any(|prefix| {
        if prefix.starts_with(payload) {
            return true;
        }
        let Some(mut value) = payload.strip_prefix(prefix) else {
            return false;
        };
        if *prefix == "4;" {
            let Some((index, color)) = value.split_once(';') else {
                return value.len() <= 2 && value.bytes().all(|byte| byte.is_ascii_digit());
            };
            if index.parse::<u8>().map_or(true, |index| index > 15) {
                return false;
            }
            value = color;
        }
        let lowercase = value.to_ascii_lowercase();
        let value = lowercase.as_str();
        ["rgb:", "rgba:"].into_iter().any(|prefix| {
            prefix.starts_with(value)
                || value.strip_prefix(prefix).is_some_and(|channels| {
                    let count = if prefix == "rgb:" { 3 } else { 4 };
                    channels.split('/').enumerate().all(|(index, channel)| {
                        index < count
                            && channel.len() <= 4
                            && channel.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })
                })
        }) || value.strip_prefix('#').is_some_and(|value| {
            value.len() <= 12 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
    })
}

fn supports_truecolor() -> bool {
    let term = std::env::var("TERM")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let program = std::env::var("TERM_PROGRAM")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let colorterm = std::env::var("COLORTERM")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let direct = term.ends_with("-direct");
    let hint = direct || matches!(colorterm.as_str(), "truecolor" | "24bit");
    if std::env::var_os("TMUX").is_some() || term.starts_with("tmux") || program == "herdr" {
        return hint;
    }
    if term.starts_with("screen") {
        return direct;
    }
    hint || term.contains("ghostty")
        || term.starts_with("alacritty")
        || matches!(
            program.as_str(),
            "rex"
                | "kitty"
                | "ghostty"
                | "wezterm"
                | "warpterminal"
                | "iterm.app"
                | "alacritty"
                | "vscode"
                | "zed"
        )
        || (program == "orca"
            && std::env::var("ORCA_IMAGE_PROTOCOL").is_ok_and(|value| value == "kitty"))
        || std::env::var("TERMINAL_EMULATOR")
            .is_ok_and(|value| value.eq_ignore_ascii_case("jetbrains-jediterm"))
        || [
            "KITTY_WINDOW_ID",
            "GHOSTTY_RESOURCES_DIR",
            "WEZTERM_PANE",
            "WARP_SESSION_ID",
            "WARP_TERMINAL_SESSION_UUID",
            "ITERM_SESSION_ID",
            "WT_SESSION",
            "ALACRITTY_WINDOW_ID",
        ]
        .into_iter()
        .any(|name| std::env::var_os(name).is_some())
}

fn display_color(rgb: Rgb, truecolor: bool) -> Color {
    if truecolor {
        let [r, g, b] = rgb;
        return Color::Rgb(r, g, b);
    }
    const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];
    const GRAYS: [u8; 24] = [
        8, 18, 28, 38, 48, 58, 68, 78, 88, 98, 108, 118, 128, 138, 148, 158, 168, 178, 188, 198,
        208, 218, 228, 238,
    ];
    fn nearest(slots: &[u8], target: u8) -> usize {
        slots
            .iter()
            .enumerate()
            .min_by_key(|(_, value)| value.abs_diff(target))
            .map_or(0, |(index, _)| index)
    }
    let [ri, gi, bi] = rgb.map(|value| nearest(&CUBE, value));
    let closest_cube = [CUBE[ri], CUBE[gi], CUBE[bi]];
    let weights = [0.299, 0.587, 0.114];
    let luma: f64 = rgb
        .into_iter()
        .zip(weights)
        .map(|(value, weight)| f64::from(value) * weight)
        .sum();
    let gray_index = nearest(&GRAYS, luma.round() as u8);
    let min = rgb.into_iter().min().unwrap_or_default();
    let max = rgb.into_iter().max().unwrap_or_default();
    let distance = |candidate: Rgb| -> f64 {
        rgb.into_iter()
            .zip(candidate)
            .zip(weights)
            .map(|((value, candidate), weight)| {
                f64::from(value.abs_diff(candidate)).powi(2) * weight
            })
            .sum()
    };
    Color::Indexed(
        if max - min < 10 && distance([GRAYS[gray_index]; 3]) < distance(closest_cube) {
            232 + gray_index
        } else {
            16 + 36 * ri + 6 * gi + bi
        } as u8,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Modifier;

    fn assert_style(styles: &system::Styles, name: &str, fg: Option<Rgb>, bg: Option<Rgb>) {
        let style = styles[system::index(name).unwrap()];
        assert_eq!(style.fg, fg.map(|rgb| display_color(rgb, true)), "{name}");
        assert_eq!(style.bg, bg.map(|rgb| display_color(rgb, true)), "{name}");
    }

    #[test]
    fn fallback_colors_use_the_terminal_palette_and_dim_text() {
        assert_eq!(editor_border("high").fg, Some(Color::Indexed(5)));
        assert_eq!(role("userMessageBg").bg, None);
        assert_eq!(role("thinkingText").add_modifier, Modifier::DIM);
        assert_eq!(role("warning").fg, Some(Color::Indexed(3)));
    }

    #[test]
    fn colors_match_pi_system_theme_for_dark_light_and_relaxed_surfaces() {
        // These values come from Pi 1.8.0 generateSystemThemeColors.
        let palette = XTERM_COLORS.map(|value| parse_color(&format!("#{value:06x}")));
        let dark = Reports {
            foreground: Some([229, 229, 231]),
            background: Some([16, 16, 21]),
            palette,
        };
        let dark = system::solve(&dark, true).unwrap();
        assert_style(&dark, "accent", Some([228, 91, 226]), None);
        assert_style(&dark, "thinkingHigh", Some([213, 29, 212]), None);
        assert_style(&dark, "dim", Some([127; 3]), None);
        assert_style(&dark, "thinkingText", Some([150; 3]), None);
        assert_style(&dark, "toolOutput", Some([157; 3]), None);
        assert_style(&dark, "selectedBg", None, Some([25, 41, 76]));
        assert_style(&dark, "toolSuccessBg", None, Some([27, 49, 25]));
        assert_style(&dark, "userMessageText", None, None);

        let light = Reports {
            foreground: Some([32; 3]),
            background: Some([243; 3]),
            ..Reports::default()
        };
        let light = system::solve(&light, true).unwrap();
        assert_style(&light, "accent", Some([113, 87, 175]), None);
        assert_style(&light, "warning", Some([136, 99, 2]), None);
        assert_style(&light, "userMessageBg", None, Some([218, 228, 233]));
        assert_style(&light, "text", None, None);

        let midpoint = Reports {
            foreground: Some([137; 3]),
            background: Some([118; 3]),
            palette,
        };
        let midpoint = system::solve(&midpoint, true).unwrap();
        assert_style(&midpoint, "accent", Some([230, 197, 228]), None);
        assert_style(&midpoint, "toolPendingBg", None, Some([118; 3]));
        assert_style(&midpoint, "text", Some([255; 3]), None);
    }

    #[test]
    fn test_palettes_stay_on_their_thread_and_nest() {
        assert_eq!(TestPalette::installed(), None);
        let dark = TestPalette::Dark.install();
        assert_eq!(TestPalette::installed(), Some(TestPalette::Dark));
        assert_eq!(role("toolSuccessBg").bg, Some(Color::Rgb(27, 49, 25)));
        assert_eq!(logo()[0].fg, Some(Color::Rgb(0xa1, 0x78, 0xff)));
        std::thread::spawn(|| assert_eq!(TestPalette::installed(), None))
            .join()
            .unwrap();
        {
            let _fallback = TestPalette::Fallback.install();
            assert_eq!(role("toolSuccessBg").bg, None);
            assert_eq!(role("thinkingText").add_modifier, Modifier::DIM);
            assert_eq!(logo(), logo_styles(None, false));
        }
        assert_eq!(TestPalette::installed(), Some(TestPalette::Dark));
        drop(dark);
        assert_eq!(TestPalette::installed(), None);
    }

    #[test]
    fn incomplete_or_unrecognized_osc_keeps_real_keys_in_order() {
        let mut probe = Probe::new(Instant::now(), true);
        let mut delivered = Vec::new();
        let alt_bracket = Event::Key(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::ALT));
        let ordinary = |ch| Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        for event in [
            ordinary('a'),
            alt_bracket.clone(),
            ordinary('4'),
            ordinary(';'),
            ordinary('a'),
        ] {
            assert!(!probe.filter(event, |event| delivered.push(event)));
        }
        assert_eq!(
            delivered,
            [
                ordinary('a'),
                alt_bracket.clone(),
                ordinary('4'),
                ordinary(';'),
                ordinary('a')
            ]
        );
        probe.filter(alt_bracket.clone(), |event| delivered.push(event));
        assert!(!probe.tick_at(Instant::now() + REPLY_GAP, &mut |event| {
            delivered.push(event)
        }));
        assert_eq!(delivered.last(), Some(&alt_bracket));
    }

    #[test]
    fn color_reports_support_bel_and_st() {
        let started = Instant::now() + Duration::from_secs(60);
        let mut probe = Probe::new(started, true);
        let mut delivered = Vec::new();
        let replies = [
            ("10;rgb:ffff/0000/8888", 'g', KeyModifiers::CONTROL),
            ("11;#111122223333", '\\', KeyModifiers::ALT),
            ("4;15;rgba:0000/aaaa/ffff/ffff", 'g', KeyModifiers::CONTROL),
        ];
        for (payload, terminator, modifiers) in replies {
            let input = [Event::Key(KeyEvent::new(
                KeyCode::Char(']'),
                KeyModifiers::ALT,
            ))]
            .into_iter()
            .chain(
                payload
                    .chars()
                    .map(|ch| Event::Key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE))),
            )
            .chain([Event::Key(KeyEvent::new(
                KeyCode::Char(terminator),
                modifiers,
            ))]);
            for event in input {
                probe.filter(event, |event| delivered.push(event));
            }
        }
        assert!(delivered.is_empty());
        assert_eq!(probe.reports.foreground, Some([255, 0, 136]));
        assert_eq!(probe.reports.background, Some([17, 34, 51]));
        assert_eq!(probe.reports.palette[15], Some([0, 170, 255]));
    }
}
