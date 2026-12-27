//! Terminal palette discovery and the styles every frame draws with.
//!
//! The terminal's color reports arrive through [`Probe`], which only collects them. The styles
//! drawn come from one writer, [`install`], so the active theme decides what a report changes.

pub(crate) mod oklab;
mod system;

use crate::theme::{Appearance, setting};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::style::{Color, Modifier, Style};
use std::{
    io::{self, Write},
    sync::Arc,
    time::{Duration, Instant},
};

pub(crate) type Rgb = [u8; 3];
/// One style per theme token, indexed by [`role_index`]. Slot 0 is unused.
pub(crate) type StyleTable = [Style; ROLE_COUNT];
pub(crate) const ROLE_COUNT: usize = system::ROLE_COUNT;

const INITIAL_WAIT: Duration = Duration::from_millis(100);
const REPLY_GAP: Duration = Duration::from_millis(40);
// A recognizable color can arrive in several reads over a slow link.
// Keep the short deadline for Alt+] and ambiguous prefixes.
const COLOR_GAP: Duration = Duration::from_millis(500);
const MAX_REPLY: usize = 32;
const PREFIXES: [&str; 3] = ["4;", "10;", "11;"];
/// One bit per color a probe asks for: foreground, background and the 16 palette colors.
const ALL_REPLIES: u32 = (1 << 18) - 1;

/// The styles of the active theme, and the logo's, which no theme changes.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ActiveStyles {
    /// A theme file's styles. When present, every role comes from it.
    table: Option<Arc<StyleTable>>,
    /// The system theme, once the terminal has reported its background.
    system: Option<system::Styles>,
    logo: [Style; 2],
}

impl ActiveStyles {
    /// The generated `system` theme for the terminal's reports. Before the terminal reports
    /// its background, each role uses its ANSI fallback.
    pub(crate) fn system(reports: &Reports, truecolor: bool) -> Self {
        Self {
            table: None,
            system: system::solve(reports, truecolor),
            logo: logo_styles(reports.background, truecolor),
        }
    }

    /// A theme file's styles. It needs no terminal reply; the logo still follows the reported
    /// background.
    pub(crate) fn theme(table: StyleTable, reports: &Reports, truecolor: bool) -> Self {
        Self {
            table: Some(Arc::new(table)),
            system: None,
            logo: logo_styles(reports.background, truecolor),
        }
    }

    fn role(&self, index: usize) -> Style {
        match (&self.table, &self.system) {
            (Some(table), _) => table[index],
            (None, Some(system)) => system[index],
            (None, None) => system::fallback(index),
        }
    }
}

/// The installed styles and the number of installs so far.
#[derive(Default)]
struct Slot {
    styles: Option<Arc<ActiveStyles>>,
    generation: u64,
}

impl Slot {
    fn install(&mut self, styles: Option<Arc<ActiveStyles>>) {
        self.styles = styles;
        self.generation += 1;
    }
}

// The client has one terminal, so one process-wide slot holds its styles. Unit tests each get
// their own slot on their own thread instead, so no test can see another test's styles.
#[cfg(not(test))]
static SLOT: std::sync::RwLock<Slot> = std::sync::RwLock::new(Slot {
    styles: None,
    generation: 0,
});

#[cfg(test)]
thread_local! {
    static SLOT: std::cell::RefCell<Slot> = std::cell::RefCell::default();
}

#[cfg(not(test))]
fn read_slot<R>(read: impl FnOnce(&Slot) -> R) -> R {
    read(
        &SLOT
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    )
}

#[cfg(not(test))]
fn write_slot(write: impl FnOnce(&mut Slot)) {
    write(
        &mut SLOT
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
}

#[cfg(test)]
fn read_slot<R>(read: impl FnOnce(&Slot) -> R) -> R {
    SLOT.with(|slot| read(&slot.borrow()))
}

#[cfg(test)]
fn write_slot(write: impl FnOnce(&mut Slot)) {
    SLOT.with(|slot| write(&mut slot.borrow_mut()));
}

/// Replace the styles every frame draws with. This is the only writer, and each call starts a
/// new [`generation`].
pub(crate) fn install(styles: ActiveStyles) {
    write_slot(|slot| slot.install(Some(Arc::new(styles))));
}

/// How many times styles have been installed. Rows cached under an older generation may hold
/// stale colors.
pub(crate) fn generation() -> u64 {
    read_slot(|slot| slot.generation)
}

/// Draw `draw` with `styles` installed on this test's thread, then restore the previous styles.
/// Each change starts a new generation, as [`install`] does.
#[cfg(test)]
pub(crate) fn with_styles<R>(styles: ActiveStyles, draw: impl FnOnce() -> R) -> R {
    struct Restore(Option<Option<Arc<ActiveStyles>>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(previous) = self.0.take() {
                write_slot(|slot| slot.install(previous));
            }
        }
    }
    let mut previous = None;
    write_slot(|slot| {
        previous = Some(slot.styles.take());
        slot.install(Some(Arc::new(styles)));
    });
    let _restore = Restore(previous);
    draw()
}

/// The style of a theme token: the active theme's, else the system theme's, else its ANSI
/// fallback.
pub(crate) fn role(name: &str) -> Style {
    let Some(index) = system::index(name) else {
        return Style::default();
    };
    read_slot(|slot| slot.styles.as_ref().map(|styles| styles.role(index)))
        .unwrap_or_else(|| system::fallback(index))
}

/// A theme file supplies its own syntax colors, even before terminal replies arrive.
pub(crate) fn uses_system_theme() -> bool {
    read_slot(|slot| {
        slot.styles
            .as_ref()
            .is_none_or(|styles| styles.table.is_none())
    })
}

/// The slot of a theme token in a [`StyleTable`].
pub(crate) fn role_index(name: &str) -> Option<usize> {
    system::index(name)
}

pub(crate) fn logo() -> [Style; 2] {
    read_slot(|slot| slot.styles.as_ref().map(|styles| styles.logo))
        .unwrap_or_else(|| logo_styles(None, false))
}

/// A palette for screen tests. It is installed in the test thread's slot, so
/// a screen never depends on a probe or on which tests ran before it.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TestPalette {
    /// Solved from the color replies of the PTY harness's terminal: a dark
    /// background, xterm's 16 colors and truecolor.
    Dark,
    /// A terminal that answers no color query: the ANSI fallback.
    Fallback,
}

#[cfg(test)]
thread_local! {
    static TEST_PALETTE: std::cell::Cell<Option<TestPalette>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
impl TestPalette {
    /// Install this palette on the current thread until the guard drops. Like
    /// [`install`], it starts a new [`generation`].
    pub(crate) fn install(self) -> InstalledPalette {
        self.install_styles(self.styles())
    }

    /// [`install`](Self::install), with the `name` role's style replaced by `style`.
    pub(crate) fn install_with(self, name: &str, style: Style) -> InstalledPalette {
        let styles = self.styles();
        let mut table: StyleTable = std::array::from_fn(|index| styles.role(index));
        table[role_index(name).expect("a known role")] = style;
        self.install_styles(ActiveStyles {
            table: Some(Arc::new(table)),
            ..styles
        })
    }

    fn styles(self) -> ActiveStyles {
        match self {
            Self::Dark => ActiveStyles::system(&fixtures::dark(), true),
            Self::Fallback => ActiveStyles::system(&Reports::default(), false),
        }
    }

    fn install_styles(self, styles: ActiveStyles) -> InstalledPalette {
        let mut styles = Some(Arc::new(styles));
        write_slot(|slot| {
            let previous = slot.styles.take();
            slot.install(styles.take());
            styles = previous;
        });
        InstalledPalette {
            palette: TEST_PALETTE.replace(Some(self)),
            styles,
        }
    }

    /// The palette installed on the current thread.
    pub(crate) fn installed() -> Option<Self> {
        TEST_PALETTE.get()
    }
}

/// Restores the previously installed styles when dropped.
#[cfg(test)]
#[must_use = "the palette is uninstalled when the guard drops"]
pub(crate) struct InstalledPalette {
    palette: Option<TestPalette>,
    styles: Option<Arc<ActiveStyles>>,
}

#[cfg(test)]
impl Drop for InstalledPalette {
    fn drop(&mut self) {
        let styles = self.styles.take();
        write_slot(|slot| slot.install(styles));
        TEST_PALETTE.set(self.palette.take());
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

/// The upstream `detectTerminalTheme`: the reported background decides, classified as the system theme
/// classifies it. Without one, `COLORFGBG` decides, then dark. Quip never asks for the
/// terminal's own light or dark report (DEC mode 2031), so that upstream step never applies.
pub(crate) fn detect_appearance(reports: &Reports, colorfgbg: Option<&str>) -> Appearance {
    system::terminal_appearance(reports)
        .or_else(|| setting::colorfgbg(colorfgbg))
        .unwrap_or(Appearance::Dark)
}

/// The colors the terminal reported. The system theme uses the palette only when all 16 are known.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Reports {
    foreground: Option<Rgb>,
    background: Option<Rgb>,
    palette: [Option<Rgb>; 16],
}

impl Reports {
    /// Record one OSC 4, 10 or 11 reply. Returns the reply's bit in [`ALL_REPLIES`].
    fn accept(&mut self, payload: &str) -> Option<u32> {
        let (code, payload) = payload.split_once(';')?;
        let (bit, target, value) = match code {
            "10" => (0, &mut self.foreground, payload),
            "11" => (1, &mut self.background, payload),
            "4" => {
                let (index, value) = payload.split_once(';')?;
                let index = index.parse::<usize>().ok()?;
                (index + 2, self.palette.get_mut(index)?, value)
            }
            _ => return None,
        };
        *target = Some(parse_color(value)?);
        Some(1 << bit)
    }

    /// These replies over `previous`, as the upstream `applyTerminalColors` merges them: a reported
    /// foreground or background replaces the previous one, and the palette is one field that
    /// replaces the previous palette only when all 16 colors were reported.
    fn over(&self, previous: &Self) -> Self {
        let palette = if self.palette.iter().all(Option::is_some) {
            self.palette
        } else {
            previous.palette
        };
        Self {
            foreground: self.foreground.or(previous.foreground),
            background: self.background.or(previous.background),
            palette,
        }
    }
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

/// Collects the terminal's color reports. It never changes the styles drawn; the app installs
/// new styles when [`Probe::take_changed`] returns new reports.
///
/// crossterm exposes OSC bytes as an Alt-] key followed by ordinary character
/// keys. Match complete color reports at this boundary to preserve ordering
/// with typing, paste and resize events without a competing stdin reader.
pub(crate) struct Probe {
    started: Instant,
    last_reply: Option<Instant>,
    deadline: Option<Instant>,
    pending: Vec<Event>,
    payload: String,
    /// The colors this probe's replies carried.
    reports: Reports,
    /// The reports last returned by [`Probe::take_changed`], or those a re-query started from.
    /// Replies are merged over them.
    previous: Reports,
    /// The replies this probe has received, as bits of [`ALL_REPLIES`].
    received: u32,
    /// Whether the merged reports differ from `previous`.
    changed: bool,
    complete: bool,
}

impl Probe {
    /// A replacement client inherits the same terminal. Asking again at
    /// startup can leave replies queued for the shell or the next SSH login.
    pub(crate) fn restored() -> Self {
        let mut probe = Self::new(Instant::now(), Reports::default());
        probe.complete = true;
        probe
    }

    /// Keep the reader through a split reply. A terminal that ignores
    /// color queries must still be able to upgrade.
    pub(crate) fn can_handoff(&self) -> bool {
        self.can_handoff_at(Instant::now())
    }

    fn can_handoff_at(&self, now: Instant) -> bool {
        !self.needs_tick()
            && (self.complete
                || (now.duration_since(self.started) >= INITIAL_WAIT
                    && self
                        .last_reply
                        .is_none_or(|at| now.duration_since(at) >= REPLY_GAP)))
    }

    /// Ask again, as `/reload` does, keeping the previous foreground or background when the
    /// terminal does not report it this time, and the previous palette unless it reports all 16
    /// colors, as the upstream `applyTerminalColors` does. With no reply the reports stay as they were.
    /// A reply this probe is part way through carries over, so its remaining keys complete it
    /// rather than reaching the editor.
    pub(crate) fn requery(&mut self, previous: Reports) {
        let next = Self::send(previous);
        self.continue_with(next);
    }

    /// Become `next`, keeping the reply in progress.
    fn continue_with(&mut self, mut next: Self) {
        next.pending = std::mem::take(&mut self.pending);
        next.payload = std::mem::take(&mut self.payload);
        next.deadline = self.deadline;
        *self = next;
    }

    fn send(reports: Reports) -> Self {
        let mut probe = Self::new(Instant::now(), reports);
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

    fn new(started: Instant, previous: Reports) -> Self {
        Self {
            started,
            last_reply: None,
            deadline: None,
            pending: Vec::new(),
            payload: String::new(),
            reports: Reports::default(),
            previous,
            received: 0,
            changed: false,
            complete: false,
        }
    }

    /// Forward every event outside a recognized, complete OSC report.
    pub(crate) fn filter(&mut self, event: Event, deliver: impl FnMut(Event)) {
        self.filter_at(event, Instant::now(), deliver);
    }

    fn filter_at(&mut self, event: Event, now: Instant, mut deliver: impl FnMut(Event)) {
        if self.complete {
            deliver(event);
            return;
        }
        if !self.pending.is_empty() {
            // Drawing a frame can take longer than REPLY_GAP while the
            // rest of a complete reply is already in the input queue.
            // Only a tick that observes an empty queue may time it out.
            if matches!(
                event,
                Event::Resize(..) | Event::FocusGained | Event::FocusLost | Event::Mouse(_)
            ) {
                deliver(event);
                return;
            }
            if matches_key(&event, 'g', KeyModifiers::CONTROL)
                || matches_key(&event, '\\', KeyModifiers::ALT)
            {
                if let Some(bit) = self.reports.accept(&self.payload) {
                    self.pending.clear();
                    self.payload.clear();
                    self.deadline = None;
                    self.changed = self.reports.over(&self.previous) != self.previous;
                    self.last_reply = Some(now);
                    self.received |= bit;
                    self.complete = self.received == ALL_REPLIES;
                    return;
                }
            } else if let Some(ch) = report_character(&event) {
                self.payload.push(ch);
                if self.payload.len() <= MAX_REPLY && is_report_prefix(&self.payload) {
                    self.pending.push(event);
                    // In a valid prefix, only rgb:, rgba: and # can
                    // supply either of these characters.
                    let gap = if self.payload.contains([':', '#']) {
                        COLOR_GAP
                    } else {
                        REPLY_GAP
                    };
                    self.deadline = Some(now + gap);
                    return;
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
    }

    pub(crate) fn needs_tick(&self) -> bool {
        self.deadline.is_some() || self.changed
    }

    /// Release an incomplete sequence only after a gap in terminal input.
    pub(crate) fn tick(
        &mut self,
        now: Instant,
        input_ready: impl FnOnce() -> io::Result<bool>,
        mut deliver: impl FnMut(Event),
    ) -> io::Result<()> {
        if self.deadline.is_some_and(|deadline| deadline <= now) && !input_ready()? {
            self.release(&mut deliver);
        }
        Ok(())
    }

    fn release(&mut self, deliver: &mut impl FnMut(Event)) {
        self.pending.drain(..).for_each(deliver);
        self.payload.clear();
        self.deadline = None;
    }

    /// The replies merged over the previous reports, once they changed them and either every
    /// reply has arrived or the initial wait is over. Each change is returned once.
    pub(crate) fn take_changed(&mut self) -> Option<Reports> {
        self.take_changed_at(Instant::now())
    }

    fn take_changed_at(&mut self, now: Instant) -> Option<Reports> {
        if !self.changed || (!self.complete && now.duration_since(self.started) < INITIAL_WAIT) {
            return None;
        }
        self.changed = false;
        self.previous = self.reports.over(&self.previous);
        Some(self.previous.clone())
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

/// The upstream `rgbToAnsi256` when the terminal lacks truecolor.
pub(crate) fn display_color(rgb: Rgb, truecolor: bool) -> Color {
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

/// Terminal reports for tests, from the terminals the upstream system theme tests use.
#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;

    /// xterm's 16 colors.
    const XTERM: [u32; 16] = [
        0x000000, 0xcd0000, 0x00cd00, 0xcdcd00, 0x0000ee, 0xcd00cd, 0x00cdcd, 0xe5e5e5, 0x7f7f7f,
        0xff0000, 0x00ff00, 0xffff00, 0x5c5cff, 0xff00ff, 0x00ffff, 0xffffff,
    ];

    pub(crate) fn reports(foreground: Option<Rgb>, background: Option<Rgb>) -> Reports {
        Reports {
            foreground,
            background,
            palette: [None; 16],
        }
    }

    /// A dark terminal that reports every color.
    pub(crate) fn dark() -> Reports {
        Reports {
            palette: XTERM.map(|value| parse_color(&format!("#{value:06x}"))),
            ..reports(Some([229, 229, 231]), Some([16, 16, 21]))
        }
    }

    /// A light terminal that reports only its foreground and background.
    pub(crate) fn light() -> Reports {
        reports(Some([32; 3]), Some([243; 3]))
    }

    /// A mid-gray terminal, where even body text needs its own color.
    pub(crate) fn midpoint() -> Reports {
        Reports {
            foreground: Some([137; 3]),
            background: Some([118; 3]),
            ..dark()
        }
    }

    /// A theme file that gives every token its own palette index, so each token's use can be
    /// told apart, unlike in the upstream themes, where several tokens share a color.
    pub(crate) fn distinct() -> ActiveStyles {
        use crate::theme::tokens::{Slot, TOKENS};
        let mut table = [Style::default(); ROLE_COUNT];
        for token in &TOKENS {
            let color = Color::Indexed(16 + token.role() as u8);
            table[token.role()] = match token.slot {
                Slot::Foreground => Style::new().fg(color),
                Slot::Background => Style::new().bg(color),
            };
        }
        ActiveStyles::theme(table, &Reports::default(), true)
    }

    /// A probe whose initial wait is over, without writing a query.
    pub(crate) fn probe(previous: Reports) -> Probe {
        Probe::new(Instant::now() - INITIAL_WAIT, previous)
    }

    /// A single burst of OSC replies. Scheduling delays between synthetic
    /// keys must not look like gaps in a terminal's input stream.
    pub(crate) fn send_reports(
        probe: &mut Probe,
        reports: &Reports,
        mut deliver: impl FnMut(Event),
    ) {
        let now = Instant::now();
        for event in replies(reports) {
            probe.filter_at(event, now, &mut deliver);
        }
    }

    /// The key events of OSC replies carrying `reports`, as crossterm parses them.
    pub(crate) fn replies(reports: &Reports) -> Vec<Event> {
        let hex = |[r, g, b]: Rgb| format!("rgb:{r:02x}{r:02x}/{g:02x}{g:02x}/{b:02x}{b:02x}");
        let mut payloads = Vec::new();
        payloads.extend(reports.foreground.map(|color| format!("10;{}", hex(color))));
        payloads.extend(reports.background.map(|color| format!("11;{}", hex(color))));
        for (index, color) in reports.palette.iter().enumerate() {
            payloads.extend(color.map(|color| format!("4;{index};{}", hex(color))));
        }
        let key = |code, modifiers| Event::Key(KeyEvent::new(code, modifiers));
        payloads
            .iter()
            .flat_map(|payload| {
                [key(KeyCode::Char(']'), KeyModifiers::ALT)]
                    .into_iter()
                    .chain(
                        payload
                            .chars()
                            .map(move |ch| key(KeyCode::Char(ch), KeyModifiers::NONE)),
                    )
                    .chain([key(KeyCode::Char('g'), KeyModifiers::CONTROL)])
                    .collect::<Vec<_>>()
            })
            .collect()
    }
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

    fn feed(probe: &mut Probe, events: Vec<Event>) {
        let now = Instant::now();
        for event in events {
            probe.filter_at(event, now, |event| {
                panic!("a color reply leaked as {event:?}")
            });
        }
    }

    #[test]
    fn fallback_colors_use_the_terminal_palette_and_dim_text() {
        assert_eq!(editor_border("high").fg, Some(Color::Indexed(5)));
        assert_eq!(role("userMessageBg").bg, None);
        assert_eq!(role("thinkingText").add_modifier, Modifier::DIM);
        assert_eq!(role("warning").fg, Some(Color::Indexed(3)));
    }

    #[test]
    fn colors_match_upstream_system_theme_for_dark_light_and_relaxed_surfaces() {
        // These values come from upstream 1.8.0 generateSystemThemeColors.
        let dark = system::solve(&fixtures::dark(), true).unwrap();
        assert_style(&dark, "accent", Some([228, 91, 226]), None);
        assert_style(&dark, "thinkingHigh", Some([213, 29, 212]), None);
        assert_style(&dark, "dim", Some([127; 3]), None);
        assert_style(&dark, "thinkingText", Some([150; 3]), None);
        assert_style(&dark, "toolOutput", Some([157; 3]), None);
        assert_style(&dark, "selectedBg", None, Some([25, 41, 76]));
        assert_style(&dark, "toolSuccessBg", None, Some([27, 49, 25]));
        assert_style(&dark, "userMessageText", None, None);

        let light = system::solve(&fixtures::light(), true).unwrap();
        assert_style(&light, "accent", Some([113, 87, 175]), None);
        assert_style(&light, "warning", Some([136, 99, 2]), None);
        assert_style(&light, "userMessageBg", None, Some([218, 228, 233]));
        assert_style(&light, "text", None, None);

        let midpoint = system::solve(&fixtures::midpoint(), true).unwrap();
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
    fn no_reply_leaves_the_fallback_and_a_reply_installs_the_solved_system_theme() {
        let fallback = role("accent");
        assert_eq!(fallback.fg, Some(Color::Indexed(5)));
        let mut probe = fixtures::probe(Reports::default());
        install(ActiveStyles::system(&Reports::default(), true));
        assert_eq!(role("accent"), fallback);
        assert_eq!(logo(), logo_styles(None, true));

        probe
            .tick(
                Instant::now(),
                || unreachable!(),
                |event| panic!("unexpected input {event:?}"),
            )
            .unwrap();
        assert_eq!(probe.take_changed(), None);
        assert!(!probe.needs_tick());
        assert_eq!(role("accent"), fallback);

        feed(&mut probe, fixtures::replies(&fixtures::dark()));
        let reports = probe
            .take_changed()
            .expect("the replies changed the reports");
        assert_eq!(reports, fixtures::dark());
        assert_eq!(probe.take_changed(), None, "a change is reported once");
        install(ActiveStyles::system(&reports, true));
        assert_eq!(role("accent").fg, Some(Color::Rgb(228, 91, 226)));
        assert_eq!(logo(), logo_styles(Some([16, 16, 21]), true));
        // Every color arrived, so later keys pass straight through.
        let typed = Event::Key(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::ALT));
        let mut delivered = Vec::new();
        probe.filter(typed.clone(), |event| delivered.push(event));
        assert_eq!(delivered, [typed]);
    }

    #[test]
    fn replies_wait_for_every_color_or_the_initial_wait() {
        let started = Instant::now();
        let mut probe = Probe::new(started, Reports::default());
        feed(&mut probe, fixtures::replies(&fixtures::light()));
        assert!(probe.needs_tick());
        assert_eq!(probe.take_changed_at(started), None);
        assert_eq!(
            probe.take_changed_at(started + INITIAL_WAIT),
            Some(fixtures::light())
        );

        let mut probe = Probe::new(started, Reports::default());
        feed(&mut probe, fixtures::replies(&fixtures::dark()));
        assert_eq!(probe.take_changed_at(started), Some(fixtures::dark()));
    }

    #[test]
    fn a_requery_with_no_reply_keeps_the_solved_palette() {
        let dark = fixtures::dark();
        install(ActiveStyles::system(&dark, true));
        let solved = role("accent");
        assert_eq!(solved.fg, Some(Color::Rgb(228, 91, 226)));

        let mut probe = fixtures::probe(dark.clone());
        probe
            .tick(
                Instant::now(),
                || unreachable!(),
                |event| panic!("unexpected input {event:?}"),
            )
            .unwrap();
        assert_eq!(probe.take_changed(), None);
        assert_eq!(role("accent"), solved);

        // A reply of the same colors changes nothing either.
        feed(&mut probe, fixtures::replies(&dark));
        assert_eq!(probe.take_changed(), None);
        assert_eq!(role("accent"), solved);
    }

    #[test]
    fn a_requery_merges_new_reports_over_the_previous_ones() {
        let mut probe = fixtures::probe(fixtures::dark());
        let background = fixtures::reports(None, Some([243; 3]));
        feed(&mut probe, fixtures::replies(&background));
        let merged = probe.take_changed().expect("the background changed");
        assert_eq!(
            merged,
            Reports {
                background: Some([243; 3]),
                ..fixtures::dark()
            }
        );
        // The previous reports were complete, but this probe still expects 17 replies, so their
        // keys never reach the editor.
        assert!(!probe.complete);
        feed(&mut probe, fixtures::replies(&fixtures::light()));
        assert_eq!(
            probe.take_changed().map(|reports| reports.foreground),
            Some(Some([32; 3]))
        );
    }

    #[test]
    fn a_requery_completes_a_reply_already_arriving() {
        let previous = fixtures::dark();
        let background = fixtures::reports(None, Some([243; 3]));
        let replies = fixtures::replies(&background);
        let (first, rest) = replies.split_at(5);
        let mut probe = fixtures::probe(previous.clone());
        feed(&mut probe, first.to_vec());
        assert_eq!(probe.take_changed(), None);
        probe.continue_with(fixtures::probe(previous.clone()));
        // The rest of the reply completes it in the new probe, and none of its keys leak.
        feed(&mut probe, rest.to_vec());
        assert_eq!(
            probe.take_changed(),
            Some(Reports {
                background: Some([243; 3]),
                ..previous
            })
        );
    }

    #[test]
    fn a_partial_palette_reply_keeps_the_previous_palette_whole() {
        // The upstream applyTerminalColors takes the palette as one field, which a query reports only
        // once all 16 colors arrive.
        let dark = fixtures::dark();
        let mut replies = fixtures::reports(None, Some([243; 3]));
        for (index, color) in replies.palette.iter_mut().enumerate() {
            *color = Some([index as u8 * 10, 40, 80]);
        }
        let mut first = replies.clone();
        first.palette[10..].fill(None);
        let mut rest = Reports::default();
        rest.palette[10..].copy_from_slice(&replies.palette[10..]);

        let mut probe = fixtures::probe(dark.clone());
        feed(&mut probe, fixtures::replies(&first));
        let merged = probe.take_changed().expect("the background changed");
        assert_eq!(
            merged,
            Reports {
                background: Some([243; 3]),
                ..dark.clone()
            }
        );
        // Once all 16 colors have arrived, they replace the previous palette.
        feed(&mut probe, fixtures::replies(&rest));
        let merged = probe.take_changed().expect("the palette changed");
        assert_eq!(
            merged,
            Reports {
                foreground: dark.foreground,
                ..replies.clone()
            }
        );
        assert_eq!(probe.take_changed(), None, "a change is reported once");

        // A first query with part of the palette reports no palette.
        let mut probe = fixtures::probe(Reports::default());
        feed(&mut probe, fixtures::replies(&first));
        assert_eq!(
            probe.take_changed(),
            Some(fixtures::reports(None, Some([243; 3])))
        );
    }

    #[test]
    fn every_install_starts_a_new_generation() {
        let first = generation();
        let styles = ActiveStyles::system(&Reports::default(), true);
        install(styles.clone());
        assert_eq!(generation(), first + 1);
        install(styles);
        assert_eq!(generation(), first + 2);
        with_styles(ActiveStyles::system(&fixtures::dark(), true), || {
            assert_eq!(generation(), first + 3);
            assert_eq!(role("dim").fg, Some(Color::Rgb(127, 127, 127)));
        });
        assert_eq!(generation(), first + 4);
        assert_eq!(role("dim").add_modifier, Modifier::DIM);
    }

    #[test]
    fn a_theme_table_takes_every_role_and_keeps_the_brand_logo() {
        let theme = crate::theme::builtin("light").unwrap();
        let table = theme.style_table(true);
        let accent = role_index("accent").unwrap();
        let dark = fixtures::dark();
        with_styles(ActiveStyles::theme(table, &dark, true), || {
            assert_eq!(role("accent"), table[accent]);
            assert_eq!(role("dim"), table[role_index("dim").unwrap()]);
            assert_eq!(logo(), logo_styles(dark.background, true));
        });
        with_styles(
            ActiveStyles::theme(table, &Reports::default(), false),
            || {
                assert_eq!(role("accent"), table[accent]);
                assert_eq!(logo(), logo_styles(None, false));
            },
        );
    }

    #[test]
    fn terminal_appearance_uses_the_background_then_colorfgbg_then_dark() {
        let none = Reports::default();
        assert_eq!(detect_appearance(&none, None), Appearance::Dark);
        assert_eq!(detect_appearance(&none, Some("0;15")), Appearance::Light);
        assert_eq!(detect_appearance(&none, Some("15;0")), Appearance::Dark);
        assert_eq!(detect_appearance(&none, Some("0;16")), Appearance::Dark);
        // A reported foreground alone says nothing.
        let foreground = fixtures::reports(Some([0; 3]), None);
        assert_eq!(
            detect_appearance(&foreground, Some("0;15")),
            Appearance::Light
        );
        // A reported background outranks COLORFGBG.
        assert_eq!(
            detect_appearance(&fixtures::light(), Some("15;0")),
            Appearance::Light
        );
        assert_eq!(
            detect_appearance(&fixtures::dark(), Some("0;15")),
            Appearance::Dark
        );
    }

    #[test]
    fn incomplete_or_unrecognized_osc_keeps_real_keys_in_order() {
        let mut probe = Probe::new(Instant::now(), Reports::default());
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
            probe.filter(event, |event| delivered.push(event));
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
        let later = Instant::now() + REPLY_GAP;
        probe
            .tick(later, || Ok(false), |event| delivered.push(event))
            .unwrap();
        assert_eq!(delivered.last(), Some(&alt_bracket));
        assert_eq!(probe.take_changed_at(later + INITIAL_WAIT), None);
    }

    #[test]
    fn a_slow_frame_cannot_turn_a_buffered_palette_report_into_editor_keys() {
        let now = Instant::now();
        let later = now + REPLY_GAP * 2;
        let mut colors = Reports::default();
        colors.palette[12] = Some([92, 92, 255]);
        let events = fixtures::replies(&colors);
        for split in 1..events.len() {
            for tick_first in [true, false] {
                let mut probe = Probe::new(now, Reports::default());
                let mut delivered = Vec::new();
                for event in &events[..split] {
                    probe.filter_at(event.clone(), now, |e| delivered.push(e));
                }
                if tick_first {
                    probe
                        .tick(later, || Ok(true), |e| delivered.push(e))
                        .unwrap();
                }
                assert!(!probe.can_handoff_at(later + INITIAL_WAIT));
                for event in &events[split..] {
                    probe.filter_at(event.clone(), later, |e| delivered.push(e));
                }
                assert_eq!(probe.reports.palette[12], colors.palette[12]);
                assert!(
                    delivered.is_empty(),
                    "split at {split}, tick first {tick_first}"
                );
            }
        }
    }

    #[test]
    fn a_recognizable_color_gets_a_longer_but_bounded_gap() {
        let now = Instant::now();
        let reports = fixtures::reports(Some([20, 40, 60]), None);
        let events = fixtures::replies(&reports);
        // Alt+] followed by "10;rgb:".
        let (head, tail) = events.split_at(8);
        for complete in [false, true] {
            let mut probe = Probe::new(now, Reports::default());
            let mut delivered = Vec::new();
            for event in head {
                probe.filter_at(event.clone(), now, |e| delivered.push(e));
            }
            let later = now + Duration::from_millis(200);
            probe
                .tick(later, || Ok(false), |e| delivered.push(e))
                .unwrap();
            assert!(delivered.is_empty());
            if complete {
                for event in tail {
                    probe.filter_at(event.clone(), later, |e| delivered.push(e));
                }
                assert_eq!(probe.reports.foreground, reports.foreground);
                assert!(delivered.is_empty());
            } else {
                probe
                    .tick(now + COLOR_GAP, || Ok(false), |e| delivered.push(e))
                    .unwrap();
                assert_eq!(delivered, head);
                assert!(!probe.needs_tick());
            }
        }
    }

    #[test]
    fn non_key_events_leave_a_partial_color_report_intact() {
        use crossterm::event::{MouseEvent, MouseEventKind};
        let now = Instant::now();
        let mut probe = Probe::new(now, Reports::default());
        let mut delivered = Vec::new();
        let reports = fixtures::reports(Some([20, 40, 60]), None);
        let mut input = fixtures::replies(&reports);
        let controls = [
            Event::Resize(80, 30),
            Event::FocusLost,
            Event::FocusGained,
            Event::Mouse(MouseEvent {
                kind: MouseEventKind::Moved,
                column: 4,
                row: 1,
                modifiers: KeyModifiers::NONE,
            }),
        ];
        input.splice(8..8, controls.clone());
        let ordinary = Event::Key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));
        input.push(ordinary.clone());
        for event in input {
            probe.filter_at(event, now, |e| delivered.push(e));
        }
        assert_eq!(delivered[..controls.len()], controls);
        assert_eq!(delivered[controls.len()..], [ordinary]);
        assert_eq!(probe.reports.foreground, reports.foreground);
    }

    #[test]
    fn handoff_waits_for_a_split_report_and_a_quiet_gap_without_swallowing_input() {
        let start = Instant::now();
        let mut probe = Probe::new(start, Reports::default());
        let deadline = start + INITIAL_WAIT;
        assert!(!probe.can_handoff_at(start));
        assert!(
            probe.can_handoff_at(deadline),
            "a silent terminal never blocks an update"
        );

        let color = fixtures::reports(None, Some([243; 3]));
        let events = fixtures::replies(&color);
        let (first, second) = events.split_at(5);
        let mut delivered = Vec::new();
        for event in first {
            probe.filter_at(event.clone(), deadline - Duration::from_millis(1), |e| {
                delivered.push(e)
            });
        }
        assert!(!probe.can_handoff_at(deadline));
        for event in second {
            probe.filter_at(event.clone(), deadline, |e| delivered.push(e));
        }
        assert_eq!(probe.take_changed_at(deadline), Some(color));
        assert!(!probe.can_handoff_at(deadline));
        let key = Event::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        probe.filter_at(key.clone(), deadline, |e| delivered.push(e));
        assert_eq!(delivered, [key]);
        assert!(probe.can_handoff_at(deadline + REPLY_GAP));
    }

    #[test]
    fn handoff_requires_applying_the_last_color_but_no_extra_delay() {
        let now = Instant::now();
        let mut probe = Probe::new(now, Reports::default());
        let colors = fixtures::dark();
        for event in fixtures::replies(&colors) {
            probe.filter_at(event, now, |e| panic!("unexpected input {e:?}"));
        }
        assert!(!probe.can_handoff_at(now));
        assert_eq!(probe.take_changed_at(now), Some(colors));
        assert!(probe.can_handoff_at(now));
    }

    #[test]
    fn color_reports_support_bel_and_st() {
        let started = Instant::now() + Duration::from_secs(60);
        let mut probe = Probe::new(started, Reports::default());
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
