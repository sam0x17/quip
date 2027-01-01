use crate::{
    TerminalMode, TuiError,
    app::render::truncate,
    images::{Fit, Prepared, iterm2, kitty},
    links::{self, LinkSpan, OSC8_CLOSE, RowLinks},
    terminal_caps::ImageProtocol,
};
use base64::Engine;
use crossterm::{
    cursor::{Hide, MoveDown, MoveTo, MoveToColumn, MoveUp, Show},
    event::{
        DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
        EnableFocusChange, EnableMouseCapture, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute, queue,
    style::{Attribute, Print, SetAttribute, SetStyle},
    terminal::{
        BeginSynchronizedUpdate, Clear, ClearType, EndSynchronizedUpdate, EnterAlternateScreen,
        LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
    },
};
use ratatui::{Terminal, backend::CrosstermBackend, prelude::IntoCrossterm, text::Line};
use std::{
    io::{self, IsTerminal, Write},
    sync::Arc,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub(crate) mod events;
pub(crate) mod foreground;
pub(crate) mod gent;
// All clients reject secret markers on ordinary input paths.
#[path = "terminal/input/edit/public.rs"]
pub(crate) mod markers;
// Only an explicit protected launch owns the private input reader.
#[cfg(any(test, feature = "native-secrets"))]
pub(crate) mod input;
#[cfg(test)]
pub(crate) mod model;
mod pointer;
mod readiness;
pub(crate) mod synchronized;
mod title;

/// How a copy reached the clipboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Delivery {
    /// A desktop clipboard tool took the text.
    Clipboard,
    /// The text went to the terminal as OSC 52, which may or may not set the clipboard.
    Terminal,
}

pub(crate) async fn copy_to_clipboard(text: &str) -> io::Result<Delivery> {
    use std::{env, process::Stdio, time::Duration};
    use tokio::{io::AsyncWriteExt, process::Command, time::timeout};

    let remote = env::var_os("SSH_TTY").is_some() || env::var_os("SSH_CONNECTION").is_some();
    let commands: &[(&str, &[&str])] = if remote {
        &[]
    } else if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else if env::var_os("WAYLAND_DISPLAY").is_some() {
        &[("wl-copy", &["--type", "text/plain"])]
    } else if env::var_os("DISPLAY").is_some() {
        &[
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    } else {
        &[]
    };
    for (program, args) in commands {
        let child = Command::new(program)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        return timeout(Duration::from_secs(5), async {
            let mut stdin = child.stdin.take().expect("piped clipboard input");
            stdin.write_all(text.as_bytes()).await?;
            drop(stdin);
            let status = child.wait().await?;
            if status.success() {
                Ok(Delivery::Clipboard)
            } else {
                Err(io::Error::other(format!("{program} exited with {status}")))
            }
        })
        .await?;
    }
    if text.len() > 75_000 {
        return Err(io::Error::other(
            "message exceeds the terminal clipboard limit; a desktop clipboard is required",
        ));
    }
    let mut output = io::stdout().lock();
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    write!(output, "\x1b]52;c;{encoded}\x07")?;
    output.flush()?;
    Ok(Delivery::Terminal)
}

pub(crate) struct TerminalGuard {
    pub terminal: Terminal<CrosstermBackend<io::Stdout>>,
    mode: TerminalMode,
    inline: Inline,
    keyboard: bool,
    active: bool,
    title: title::Title,
    pointer: pointer::Pointer,
}

/// How regular mode brings the terminal from the last document it printed to
/// the next one. The cursor rests at the start of the row after the document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum InlinePlan {
    /// The document and terminal size are unchanged.
    Unchanged,
    /// Same width and row count: repaint these rows where they stand, in
    /// one synchronized update.
    InPlace(Vec<usize>),
    /// Move up `rewind` rows, clear to the end of the screen and print the
    /// document from row `from`, in one synchronized update.
    From { rewind: usize, from: usize },
    /// The upstream full render: clear the screen and scrollback, then print the
    /// whole document from the top of the screen, in one synchronized
    /// update.
    Full,
}

/// An image shown from a regular-mode row over that row and the rows below, which the document
/// keeps blank, as the reference agent prints an image with the empty lines it reserves. A
/// kitty image is sent after the row's text and leaves the cursor there; an iTerm2 image is
/// drawn once the rows below are written and leaves the cursor on its last row.
#[derive(Clone, Debug)]
pub(crate) struct RowImage {
    /// The image's ID, which no other row shares; kitty knows the image by it.
    pub(crate) id: u32,
    pub(crate) fit: Fit,
    pub(crate) image: Arc<Prepared>,
    /// The protocol `image` is ready for and is drawn with.
    pub(crate) protocol: ImageProtocol,
}

/// Rows show the same image when they give it the same ID, size and protocol: an ID is not used
/// for other data.
impl PartialEq for RowImage {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.fit == other.fit && self.protocol == other.protocol
    }
}

impl Eq for RowImage {}

/// The image row `index` of a document whose first rows have `images` shows, if any.
fn row_image(images: &[Option<RowImage>], index: usize) -> Option<&RowImage> {
    images.get(index).and_then(Option::as_ref)
}

/// How many rows after row `index`, which shows `image`, are kept for it in `lines[..end]`:
/// the blank rows that follow, up to one fewer than the image's rows, as the reference agent
/// counts them.
fn reserved_rows(
    lines: &[Line<'_>],
    images: &[Option<RowImage>],
    index: usize,
    image: &RowImage,
    end: usize,
) -> usize {
    let most = usize::from(image.fit.rows.max(1)) - 1;
    (index + 1..end.min(lines.len()))
        .take(most)
        .take_while(|&row| lines[row].width() == 0 && row_image(images, row).is_none())
        .count()
}

/// The first row of the image whose kept rows hold row `index`, or `index` when none does. Kept
/// rows are blank and end at the next image, so only the nearest image above, with blank rows
/// between, can hold it.
fn image_start(lines: &[Line<'_>], images: &[Option<RowImage>], index: usize) -> usize {
    for row in (0..index.min(lines.len())).rev() {
        if let Some(image) = row_image(images, row) {
            let end = row + reserved_rows(lines, images, row, image, lines.len());
            return if end >= index { row } else { index };
        }
        if lines[row].width() != 0 {
            break;
        }
    }
    index
}

/// The document regular mode last printed with the links and images on its rows, the terminal
/// size it printed it at, and how many of its last rows are still on the screen above the
/// cursor.
#[derive(Default)]
pub(crate) struct Inline {
    previous: Vec<Line<'static>>,
    /// The links on the first rows of `previous`; rows past its end have none.
    previous_links: Vec<RowLinks>,
    /// The images on the first rows of `previous`, likewise.
    previous_images: Vec<Option<RowImage>>,
    width: u16,
    height: u16,
    on_screen: usize,
}

impl Inline {
    /// The rows the cursor can rewind over on a terminal `height` rows tall:
    /// the document's last rows still on the screen. That is at most
    /// `height - 1`, and fewer after the document shrinks, because the rows
    /// above have already scrolled into scrollback.
    fn window(&self, height: u16) -> usize {
        self.on_screen.min(usize::from(height.saturating_sub(1)))
    }

    /// How many of the document's last rows are on the screen after the last
    /// update.
    pub(crate) fn on_screen(&self) -> usize {
        self.on_screen
    }

    /// The document as of the last update, which the next is planned
    /// against: what the headless client in `bench` shows.
    #[cfg(feature = "bench")]
    pub(crate) fn document(&self) -> &[Line<'static>] {
        &self.previous
    }

    /// How many of the document's last rows `plan` leaves on the screen.
    fn on_screen_after(&self, plan: &InlinePlan, height: u16, length: usize) -> usize {
        let fits = usize::from(height.saturating_sub(1));
        let window = self.window(height);
        match *plan {
            InlinePlan::Unchanged | InlinePlan::InPlace(_) => window,
            // The rows left above the cursor, then the printed rows, of which
            // the screen keeps at most `height - 1` above the cursor.
            InlinePlan::From { rewind, from } => (window - rewind + (length - from)).min(fits),
            InlinePlan::Full => length.min(fits),
        }
    }

    /// Plan the update to `lines` without links.
    #[cfg(test)]
    pub(crate) fn plan(&self, width: u16, height: u16, lines: &[Line<'static>]) -> InlinePlan {
        self.plan_linked(width, height, lines, &[], &[])
    }

    /// Plan the update to `lines`, with `links` and `images` on their first rows, on a
    /// `width` x `height` terminal. Rows inside the window are rewritten where they stand. As
    /// upstream does's `doRender`, a change above the window, or a new terminal size, takes a full
    /// render, since rows in scrollback cannot be rewritten. A row whose links or image change is
    /// written again, as one whose text changes is, and a change in an image's rows writes the
    /// image again from its first row on, as the reference agent widens a change to the images
    /// it touches. Clearing to an empty document, as before suspending, only rewinds.
    pub(crate) fn plan_linked(
        &self,
        width: u16,
        height: u16,
        lines: &[Line<'static>],
        links: &[RowLinks],
        images: &[Option<RowImage>],
    ) -> InlinePlan {
        let same = |index: usize| {
            self.previous[index] == lines[index]
                && row_links(&self.previous_links, index) == row_links(links, index)
                && row_image(&self.previous_images, index) == row_image(images, index)
        };
        // The first row an update starting at row `index` writes, so that no image is cut.
        let start = |index: usize| {
            image_start(&self.previous, &self.previous_images, index)
                .min(image_start(lines, images, index))
        };
        let resized = !self.previous.is_empty() && (width != self.width || height != self.height);
        if !resized && lines.len() == self.previous.len() && (0..lines.len()).all(same) {
            return InlinePlan::Unchanged;
        }
        let prefix = if resized {
            0
        } else {
            start(
                (0..self.previous.len().min(lines.len()))
                    .take_while(|&index| same(index))
                    .count(),
            )
        };
        let window = self.window(height);
        if !self.previous.is_empty()
            && !lines.is_empty()
            && (resized || prefix < self.previous.len() - window)
        {
            return InlinePlan::Full;
        }
        let changed: Vec<usize> = (prefix..lines.len().min(self.previous.len()))
            .filter(|&index| !same(index))
            .collect();
        // A changed row among an image's rows is written with the image, from `prefix`, which
        // is no later than the image's first row.
        let in_image = changed.iter().any(|&index| start(index) < index)
            || changed.iter().any(|&index| {
                row_image(&self.previous_images, index).is_some()
                    || row_image(images, index).is_some()
            });
        if self.previous.len() == lines.len() && !in_image {
            // For in-place changes (including header animation), repaint only
            // changed rows. Leave the shell cursor below the document.
            InlinePlan::InPlace(changed)
        } else {
            let rewind = (self.previous.len() - prefix).min(window);
            let from = (self.previous.len() - rewind).min(lines.len());
            InlinePlan::From { rewind, from }
        }
    }

    /// Plan and write the update to `lines` without links, then remember them.
    #[cfg(test)]
    pub(crate) fn draw(
        &mut self,
        output: &mut impl Write,
        width: u16,
        height: u16,
        lines: Vec<Line<'static>>,
    ) -> io::Result<InlinePlan> {
        self.draw_linked(output, width, height, lines, Vec::new(), Vec::new())
    }

    /// Plan and write the update to `lines`, with `links` and `images` on their first rows,
    /// then remember them.
    pub(crate) fn draw_linked(
        &mut self,
        output: &mut impl Write,
        width: u16,
        height: u16,
        lines: Vec<Line<'static>>,
        links: Vec<RowLinks>,
        images: Vec<Option<RowImage>>,
    ) -> io::Result<InlinePlan> {
        let plan = self.plan_linked(width, height, &lines, &links, &images);
        // The kitty images the update writes over go first, as the reference agent deletes them,
        // inside the update's synchronized output, so that a terminal never shows them gone
        // before the rows that replace them. An iTerm2 image is cells of the screen, which the
        // update clears with the rest.
        let replaced = match plan {
            InlinePlan::Unchanged | InlinePlan::InPlace(_) => None,
            InlinePlan::From { rewind, .. } => Some(self.previous.len() - rewind),
            InlinePlan::Full => Some(0),
        };
        let mut deletes = String::new();
        if let Some(from) = replaced {
            for image in self.previous_images.iter().skip(from).flatten() {
                if image.protocol == ImageProtocol::Kitty {
                    deletes.push_str(&kitty::delete(image.id));
                }
            }
        }
        let rows = Rows {
            width,
            height,
            lines: &lines,
            links: &links,
            images: &images,
            deletes: &deletes,
        };
        write_plan(output, &plan, &rows)?;
        self.on_screen = self.on_screen_after(&plan, height, lines.len());
        if plan != InlinePlan::Unchanged {
            self.previous = lines;
            self.previous_links = links;
            self.previous_images = images;
            self.width = width;
            self.height = height;
        }
        Ok(plan)
    }
}

/// A document as regular mode writes it on a `width` x `height` terminal: its rows, with the
/// links and images on its first rows.
struct Rows<'a> {
    width: u16,
    height: u16,
    lines: &'a [Line<'static>],
    links: &'a [RowLinks],
    images: &'a [Option<RowImage>],
    /// The kitty deletes of the images the update writes over, sent first in its synchronized
    /// update.
    deletes: &'a str,
}

/// The links on row `index` of a document whose first rows have `links`.
fn row_links(links: &[RowLinks], index: usize) -> Option<&[LinkSpan]> {
    links.get(index).and_then(Option::as_deref)
}

fn write_plan(output: &mut impl Write, plan: &InlinePlan, rows: &Rows<'_>) -> io::Result<()> {
    let Rows {
        width,
        height,
        lines,
        links,
        images,
        deletes,
    } = *rows;
    match plan {
        InlinePlan::Unchanged => Ok(()),
        InlinePlan::InPlace(rows) => {
            queue!(output, BeginSynchronizedUpdate)?;
            for &index in rows {
                let distance = (lines.len() - index) as u16;
                queue!(output, MoveUp(distance), MoveToColumn(0))?;
                write_row(output, width, &lines[index], row_links(links, index))?;
                queue!(output, MoveToColumn(0), MoveDown(distance))?;
            }
            queue!(output, EndSynchronizedUpdate)?;
            output.flush()
        }
        &InlinePlan::From { rewind, from } => {
            queue!(output, BeginSynchronizedUpdate, Print(deletes))?;
            if rewind > 0 {
                queue!(output, MoveUp(rewind as u16))?;
            }
            queue!(output, MoveToColumn(0), Clear(ClearType::FromCursorDown))?;
            write_lines(
                output,
                width,
                height,
                &lines[from..],
                links.get(from..).unwrap_or_default(),
                images.get(from..).unwrap_or_default(),
            )?;
            queue!(output, EndSynchronizedUpdate)?;
            output.flush()
        }
        InlinePlan::Full => {
            // The upstream order: clear the screen, home, then clear the scrollback.
            queue!(
                output,
                BeginSynchronizedUpdate,
                Print(deletes),
                Clear(ClearType::All),
                MoveTo(0, 0),
                Clear(ClearType::Purge)
            )?;
            write_lines(output, width, height, lines, links, images)?;
            queue!(output, EndSynchronizedUpdate)?;
            output.flush()
        }
    }
}

impl TerminalGuard {
    pub fn enter(mode: TerminalMode) -> Result<Self, TuiError> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Err(TuiError::Message(
                "interactive mode requires a terminal; use print mode for piped input/output"
                    .into(),
            ));
        }
        let mut pointer = pointer::Pointer::new(&crate::terminal_caps::Environment::current());
        enable_raw_mode()?;
        let mut keyboard = false;
        let setup = (|| -> io::Result<_> {
            let mut output = io::stdout();
            // Track focus in both layouts. A foreground handoff in regular
            // mode must also notice a focus change during approval.
            if mode == TerminalMode::Fullscreen {
                execute!(
                    output,
                    EnterAlternateScreen,
                    Clear(ClearType::All),
                    MoveTo(0, 0),
                    EnableFocusChange
                )?;
                capture_mouse(&mut output)?;
            } else {
                execute!(output, EnableFocusChange)?;
            }
            enable_keyboard(&mut output)?;
            keyboard = true;
            execute!(output, EnableBracketedPaste, Hide)?;
            Terminal::new(CrosstermBackend::new(output))
        })();
        match setup {
            Ok(terminal) => Ok(Self {
                terminal,
                mode,
                inline: Inline::default(),
                keyboard,
                active: true,
                title: title::Title::default(),
                pointer,
            }),
            Err(error) => {
                let _ = restore(mode, &mut keyboard, &mut pointer);
                Err(error.into())
            }
        }
    }

    pub(crate) fn set_title(&mut self, text: String) -> io::Result<()> {
        self.title.set(&mut io::stdout().lock(), text)
    }

    pub(crate) fn set_pointer(&mut self, hand: bool) -> io::Result<()> {
        if self.active && self.mode == TerminalMode::Fullscreen {
            self.pointer.set(&mut io::stdout().lock(), hand)?;
        }
        Ok(())
    }

    pub fn activate_fullscreen(&mut self) -> Result<(), TuiError> {
        let size = self.terminal.size()?;
        self.draw_inline(size.width, size.height, Vec::new())?;
        let mut output = io::stdout();
        if self.keyboard {
            execute!(output, PopKeyboardEnhancementFlags)?;
            self.keyboard = false;
        }
        self.mode = TerminalMode::Fullscreen;
        execute!(output, EnterAlternateScreen, EnableFocusChange, Hide)?;
        capture_mouse(&mut output)?;
        enable_keyboard(&mut output)?;
        self.keyboard = true;
        self.terminal = Terminal::new(CrosstermBackend::new(output))?;
        Ok(())
    }

    /// Leaves fullscreen for the regular layout, keeping raw mode. The main
    /// screen still holds the regular document drawn before fullscreen, if
    /// any, with the cursor below it, so the next inline draw repaints only
    /// what changed since, as the upstream main-screen renderer restores its render
    /// state.
    pub fn activate_regular(&mut self) -> Result<(), TuiError> {
        self.set_pointer(false)?;
        let mut output = io::stdout();
        if self.keyboard {
            execute!(output, PopKeyboardEnhancementFlags)?;
            self.keyboard = false;
        }
        self.mode = TerminalMode::Regular;
        execute!(
            output,
            DisableMouseCapture,
            LeaveAlternateScreen,
            EnableFocusChange,
            Hide
        )?;
        enable_keyboard(&mut output)?;
        self.keyboard = true;
        self.terminal = Terminal::new(CrosstermBackend::new(output))?;
        Ok(())
    }

    /// Switches a running chat's layout, as the upstream `switchTuiMode` does. Unlike
    /// [`TerminalGuard::activate_fullscreen`], entering fullscreen leaves the
    /// regular document on the main screen, where returning to the regular
    /// layout, or [`TerminalGuard::finish`], finds it.
    pub fn switch_layout(&mut self, mode: TerminalMode) -> Result<(), TuiError> {
        if mode == self.mode {
            return Ok(());
        }
        if mode == TerminalMode::Regular {
            return self.activate_regular();
        }
        let mut output = io::stdout();
        if self.keyboard {
            execute!(output, PopKeyboardEnhancementFlags)?;
            self.keyboard = false;
        }
        self.mode = TerminalMode::Fullscreen;
        execute!(
            output,
            EnterAlternateScreen,
            Clear(ClearType::All),
            MoveTo(0, 0),
            EnableFocusChange,
            Hide
        )?;
        capture_mouse(&mut output)?;
        enable_keyboard(&mut output)?;
        self.keyboard = true;
        self.terminal = Terminal::new(CrosstermBackend::new(output))?;
        Ok(())
    }

    /// Draw one fullscreen frame with `draw`, as one synchronized update.
    pub fn draw_synchronized<T>(
        &mut self,
        draw: impl FnOnce(&mut Terminal<CrosstermBackend<io::Stdout>>) -> io::Result<T>,
    ) -> io::Result<T> {
        synchronized::draw(&mut self.terminal, draw)
    }

    /// Draw `lines` in regular mode and return how many of their last rows
    /// are on the screen.
    pub fn draw_inline(
        &mut self,
        width: u16,
        height: u16,
        lines: Vec<Line<'static>>,
    ) -> Result<usize, TuiError> {
        self.draw_inline_linked(width, height, lines, Vec::new(), Vec::new())
    }

    /// [`TerminalGuard::draw_inline`] for `lines` with `links` and `images` on their first rows.
    pub(crate) fn draw_inline_linked(
        &mut self,
        width: u16,
        height: u16,
        lines: Vec<Line<'static>>,
        links: Vec<RowLinks>,
        images: Vec<Option<RowImage>>,
    ) -> Result<usize, TuiError> {
        self.inline.draw_linked(
            &mut io::stdout().lock(),
            width,
            height,
            lines,
            links,
            images,
        )?;
        Ok(self.inline.on_screen())
    }

    /// Leave the terminal with `lines`, which have `links` and `images` on their first rows,
    /// under the shell's prompt.
    pub fn finish(
        mut self,
        width: u16,
        height: u16,
        lines: Vec<Line<'static>>,
        links: Vec<RowLinks>,
        images: Vec<Option<RowImage>>,
    ) -> Result<(), TuiError> {
        // `switch_layout` kept a regular document on the main screen. The
        // exit lines replace it there, as the upstream `stopInteractiveTui` returns
        // to the regular layout and renders over its saved state.
        let kept = self.mode == TerminalMode::Fullscreen && !self.inline.previous.is_empty();
        if kept {
            self.activate_regular()?;
        }
        let (lines, links, images) = if self.mode == TerminalMode::Regular {
            if kept || !lines.is_empty() {
                self.draw_inline_linked(width, height, lines, links, images)?;
            }
            (Vec::new(), Vec::new(), Vec::new())
        } else {
            (lines, links, images)
        };
        self.title.restore(&mut io::stdout().lock())?;
        let result = restore(self.mode, &mut self.keyboard, &mut self.pointer);
        self.active = result.is_err();
        result?;
        let mut output = io::stdout().lock();
        write_lines(&mut output, width, height, &lines, &links, &images)?;
        output.flush()?;
        Ok(())
    }

    fn clear_for_handoff(&mut self) -> Result<(), TuiError> {
        if self.mode == TerminalMode::Regular {
            let size = self.terminal.size()?;
            self.draw_inline(size.width, size.height, Vec::new())?;
        }
        self.title.restore(&mut io::stdout().lock())?;
        Ok(())
    }

    pub fn suspend(&mut self) -> Result<(), TuiError> {
        self.clear_for_handoff()?;
        restore(self.mode, &mut self.keyboard, &mut self.pointer)?;
        self.active = false;
        Ok(())
    }

    /// Keep the tty raw and echo disabled even in the gaps before and
    /// after Gent owns it. The original guard restores the shell on error.
    pub(crate) async fn private_entry(
        &mut self,
        handoff: impl Future<Output = ()>,
    ) -> Result<(), TuiError> {
        self.clear_for_handoff()?;
        restore_display(self.mode, &mut self.keyboard, &mut self.pointer)?;
        handoff.await;
        let resumed = Self::enter(self.mode)?;
        self.active = false;
        *self = resumed;
        Ok(())
    }
}

/// The caller releases terminal input and restores the screen before stopping.
/// A background continuation must leave the tty available to the foreground job.
pub(crate) async fn stop_job() -> io::Result<()> {
    use rustix::process::{Signal, getpid, kill_current_process_group, kill_process};
    use tokio::signal::unix::{SignalKind, signal};
    let mut resumed = signal(SignalKind::from_raw(Signal::CONT.as_raw()))?;
    let pid = getpid();
    loop {
        // With shell job control, the client leads the foreground job and its
        // external editor belongs to that job too. In embedded PTYs the caller
        // can share our group, so only stop ourselves in that case.
        if foreground::client_group() == Some(pid) {
            kill_current_process_group(Signal::STOP)?;
        } else {
            kill_process(pid, Signal::STOP)?;
        }
        resumed.recv().await;
        match rustix::termios::tcgetpgrp(io::stdin()) {
            Ok(owner) if Some(owner) != foreground::client_group() => continue,
            Err(rustix::io::Errno::OPNOTSUPP) if foreground::client_group().is_none() => {
                return Ok(());
            }
            Err(error) if error != rustix::io::Errno::NOTTY => return Err(error.into()),
            _ => return Ok(()),
        }
    }
}

/// Write `lines`, which have `links` on their first rows, each followed by a new line.
#[cfg(test)]
fn write_rows(
    output: &mut impl Write,
    width: u16,
    lines: &[Line<'_>],
    links: &[RowLinks],
) -> io::Result<()> {
    write_lines(output, width, u16::MAX, lines, links, &[])?;
    output.flush()
}

/// Write `lines`, which have `links` and `images` on their first rows, each followed by a new
/// line, on a terminal `height` rows tall. As the reference agent does, an image is drawn once
/// the rows kept for it below its first row are written, so the new lines first scroll the
/// screen enough for the whole image: the cursor goes back up to the first row to draw it.
/// kitty leaves the cursor there, so it comes down again; iTerm2 draws down to the image's last
/// row and leaves the cursor on it, since the command names the rows kept for the image. An
/// image taller than the screen cannot be drawn that way: it is drawn from its first row, where
/// a kitty image runs down over the rows written after it and an iTerm2 image moves the cursor
/// down over its own rows. An iTerm2 image takes every row its command names, so it is drawn
/// only while all of them are kept for it.
fn write_lines(
    output: &mut impl Write,
    width: u16,
    height: u16,
    lines: &[Line<'_>],
    links: &[RowLinks],
    images: &[Option<RowImage>],
) -> io::Result<()> {
    let mut index = 0;
    while index < lines.len() {
        write_row(output, width, &lines[index], row_links(links, index))?;
        if let Some(image) = row_image(images, index) {
            let reserved = reserved_rows(lines, images, index, image, lines.len());
            let fits = reserved > 0 && reserved < usize::from(height);
            let distance = reserved as u16;
            match image.protocol {
                ImageProtocol::Kitty => {
                    let command = kitty::display(image.id, &image.image.base64, image.fit);
                    if fits {
                        write_kept(output, width, lines, links, index, reserved)?;
                        queue!(
                            output,
                            MoveUp(distance),
                            MoveToColumn(0),
                            Print(command),
                            MoveDown(distance)
                        )?;
                        index += reserved;
                    } else {
                        queue!(output, MoveToColumn(0), Print(command))?;
                    }
                }
                ImageProtocol::Iterm2 if reserved + 1 == usize::from(image.fit.rows.max(1)) => {
                    let command = iterm2::display(&image.image.base64, image.fit);
                    if fits {
                        // The kept rows end at column 0 of a blank row, where the reference
                        // agent's image line starts too.
                        write_kept(output, width, lines, links, index, reserved)?;
                        queue!(output, MoveUp(distance), Print(command))?;
                    } else {
                        queue!(output, MoveToColumn(0), Print(command))?;
                    }
                    index += reserved;
                }
                ImageProtocol::Iterm2 => {}
            }
        }
        queue!(output, Print("\r\n"))?;
        index += 1;
    }
    Ok(())
}

/// Write the `reserved` rows of `lines` after row `index`, each after a new line.
fn write_kept(
    output: &mut impl Write,
    width: u16,
    lines: &[Line<'_>],
    links: &[RowLinks],
    index: usize,
    reserved: usize,
) -> io::Result<()> {
    for (row, line) in lines.iter().enumerate().skip(index + 1).take(reserved) {
        queue!(output, Print("\r\n"))?;
        write_row(output, width, line, row_links(links, row))?;
    }
    Ok(())
}

/// Write `line` with `links` on its columns, cut at `width` columns, and clear the rest of the
/// row in the line's style.
fn write_row(
    output: &mut impl Write,
    width: u16,
    line: &Line<'_>,
    links: Option<&[LinkSpan]>,
) -> io::Result<()> {
    let remaining = write_spans(output, usize::from(width), line, links)?;
    if remaining > 0 {
        queue!(
            output,
            SetAttribute(Attribute::Reset),
            SetStyle(line.style.into_crossterm()),
            Clear(ClearType::UntilNewLine)
        )?;
    }
    queue!(output, SetAttribute(Attribute::Reset))
}

/// A line with `links` on its columns as the styled text [`write_row`] sends for it in a row of
/// `width` columns, ending with a reset but without the clear to the end of the row, and the
/// columns that text covers. Like the row, it is cut at `width`. `/debug` records rows this way.
pub(crate) fn line_to_ansi(
    line: &Line<'_>,
    width: u16,
    links: Option<&[LinkSpan]>,
) -> (String, usize) {
    let mut bytes = Vec::new();
    let remaining = write_spans(&mut bytes, usize::from(width), line, links)
        .and_then(|remaining| queue!(bytes, SetAttribute(Attribute::Reset)).map(|()| remaining))
        .expect("writing to memory cannot fail");
    let text = String::from_utf8(bytes).expect("styled text stays UTF-8");
    (text, usize::from(width) - remaining)
}

/// Write a line's spans, each after a reset and its SGR style, up to `width` columns, with the
/// text in the columns of `links` inside their OSC 8 escapes. Returns the columns left over.
fn write_spans(
    output: &mut impl Write,
    width: usize,
    line: &Line<'_>,
    links: Option<&[LinkSpan]>,
) -> io::Result<usize> {
    let mut remaining = width;
    let mut linked = Linked {
        links: links.unwrap_or_default(),
        column: 0,
        open: None,
    };
    for span in &line.spans {
        let text = truncate(&span.content, remaining, "");
        remaining -= text.width();
        queue!(
            output,
            SetAttribute(Attribute::Reset),
            SetStyle(line.style.patch(span.style).into_crossterm())
        )?;
        linked.print(output, &text)?;
        if remaining == 0 {
            break;
        }
    }
    if linked.open.is_some() {
        queue!(output, Print(OSC8_CLOSE))?;
    }
    Ok(remaining)
}

/// Text being written along a row with links on some of its columns.
struct Linked<'a> {
    links: &'a [LinkSpan],
    /// The row's column the next text starts at.
    column: usize,
    /// The link the text written last is inside.
    open: Option<usize>,
}

impl Linked<'_> {
    /// Print `text`, opening and closing links where its graphemes enter and leave them.
    fn print(&mut self, output: &mut impl Write, text: &str) -> io::Result<()> {
        if self.links.is_empty() {
            return queue!(output, Print(text));
        }
        let mut from = 0;
        for (index, grapheme) in text.grapheme_indices(true) {
            let column = self.column;
            let link = self.links.iter().position(|link| {
                (usize::from(link.start)..usize::from(link.end)).contains(&column)
            });
            if link != self.open {
                queue!(output, Print(&text[from..index]))?;
                from = index;
                if self.open.is_some() {
                    queue!(output, Print(OSC8_CLOSE))?;
                }
                if let Some(link) = link {
                    queue!(output, Print(links::osc8_open(&self.links[link].target)))?;
                }
                self.open = link;
            }
            self.column += grapheme.width();
        }
        queue!(output, Print(&text[from..]))
    }
}

/// Ask the terminal to report the mouse in fullscreen, unless tmux says its own mouse support
/// is off, as Codex leaves the mouse alone there. Crossterm's capture asks for presses, drags
/// and moves in SGR form. A terminal without mouse reporting ignores the request and keeps its
/// own selection.
fn capture_mouse(output: &mut impl Write) -> io::Result<()> {
    let tmux = std::env::var_os("TMUX").filter(|value| !value.is_empty());
    if tmux_allows_mouse(tmux.is_some(), probe_tmux_mouse) {
        execute!(output, EnableMouseCapture)
    } else {
        Ok(())
    }
}

/// Whether to capture the mouse inside tmux, when `inside` it: only a probe that reports
/// `off` says no. A probe that fails or takes too long keeps capture on.
fn tmux_allows_mouse(inside: bool, probe: impl FnOnce() -> Option<String>) -> bool {
    !inside || probe().is_none_or(|mouse| mouse.trim() != "off")
}

/// The session's `mouse` option, read with `tmux display-message` within 100 ms.
fn probe_tmux_mouse() -> Option<String> {
    crate::terminal_caps::tmux_display("#{mouse}", std::time::Duration::from_millis(100))
}

fn enable_keyboard(output: &mut impl Write) -> io::Result<()> {
    // Legacy terminals ignore this push. Terminals with CSI-u can report
    // Shift+Ctrl+P distinctly from Ctrl+P without a startup probe.
    execute!(
        output,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    )
}

fn restore(
    mode: TerminalMode,
    keyboard: &mut bool,
    pointer: &mut pointer::Pointer,
) -> io::Result<()> {
    disable_raw_mode().and(restore_display(mode, keyboard, pointer))
}

fn restore_display(
    mode: TerminalMode,
    keyboard: &mut bool,
    pointer: &mut pointer::Pointer,
) -> io::Result<()> {
    let mut output = io::stdout();
    // A frame cut short by a panic or a failed write can leave a synchronized
    // update open. End it first, as the upstream exit restore does, so the
    // terminal shows the restored screen.
    let synchronized = execute!(output, EndSynchronizedUpdate);
    let reset_pointer = pointer.set(&mut output, false);
    let restored_keyboard = if *keyboard {
        execute!(output, PopKeyboardEnhancementFlags).map(|()| *keyboard = false)
    } else {
        Ok(())
    };
    let alternate = if mode == TerminalMode::Fullscreen {
        execute!(output, DisableMouseCapture, LeaveAlternateScreen)
    } else {
        Ok(())
    };
    let screen = execute!(
        output,
        DisableFocusChange,
        DisableBracketedPaste,
        SetAttribute(Attribute::Reset),
        Show
    );
    synchronized
        .and(reset_pointer)
        .and(restored_keyboard)
        .and(alternate)
        .and(screen)
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = self.title.restore(&mut io::stdout().lock());
            let _ = restore(self.mode, &mut self.keyboard, &mut self.pointer);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_visible_group_can_lead_the_terminal_job() {
        let raw = nix::unistd::getpgrp().as_raw();
        let group = foreground::client_group();
        if raw == 0 {
            assert!(group.is_none());
        } else {
            assert_eq!(group.unwrap().as_raw_pid(), raw);
        }
    }

    #[test]
    fn tmux_with_its_mouse_off_keeps_the_terminal_selection() {
        let probed = |answer: Option<&str>| {
            let answer = answer.map(str::to_owned);
            move || answer
        };
        assert!(tmux_allows_mouse(false, || panic!("no probe outside tmux")));
        assert!(tmux_allows_mouse(true, probed(Some("on\n"))));
        assert!(!tmux_allows_mouse(true, probed(Some("off\n"))));
        // A probe that fails or times out keeps capture on.
        assert!(tmux_allows_mouse(true, probed(None)));
        assert!(tmux_allows_mouse(true, probed(Some(""))));
    }
    use ratatui::{
        style::{Color, Modifier, Style},
        text::Span,
    };

    #[test]
    fn line_to_ansi_is_the_row_without_the_clear_to_its_end() {
        let line = Line::from(vec![
            Span::styled(
                "ab",
                Style::new()
                    .fg(Color::Indexed(4))
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw("界"),
        ])
        .style(Style::new().bg(Color::Indexed(1)));
        let (ansi, width) = line_to_ansi(&line, 4, None);
        assert_eq!(
            ansi,
            "\x1b[0m\x1b[48;5;1m\x1b[38;5;4m\x1b[1mab\x1b[0m\x1b[48;5;1m界\x1b[0m"
        );
        assert_eq!(width, 4);
        // A row exactly as wide as the line sends the same bytes.
        let mut row = Vec::new();
        write_row(&mut row, 4, &line, None).unwrap();
        assert_eq!(String::from_utf8(row).unwrap(), ansi);
        // A wider row also clears to its end in the line's style.
        assert_eq!(line_to_ansi(&line, 10, None), (ansi.clone(), 4));
        let mut row = Vec::new();
        write_row(&mut row, 10, &line, None).unwrap();
        let row = String::from_utf8(row).unwrap();
        assert!(row.starts_with(ansi.strip_suffix("\x1b[0m").unwrap()));
        assert!(row.ends_with("\x1b[0m\x1b[48;5;1m\x1b[K\x1b[0m"));
        // A narrower row is cut as the row is, here before the wide character that would not fit.
        let (cut, width) = line_to_ansi(&line, 3, None);
        assert_eq!(
            cut,
            "\x1b[0m\x1b[48;5;1m\x1b[38;5;4m\x1b[1mab\x1b[0m\x1b[48;5;1m\x1b[0m"
        );
        assert_eq!(width, 2);
        let mut row = Vec::new();
        write_row(&mut row, 3, &line, None).unwrap();
        let row = String::from_utf8(row).unwrap();
        assert!(row.starts_with(cut.strip_suffix("\x1b[0m").unwrap()));
        assert!(row.ends_with("\x1b[K\x1b[0m"));
    }

    fn link(start: u16, end: u16, target: &str) -> LinkSpan {
        LinkSpan {
            start,
            end,
            target: std::sync::Arc::from(target),
        }
    }

    #[test]
    fn rows_wrap_the_text_of_their_links_in_osc_8() {
        let line = Line::from(vec![
            Span::raw("see "),
            Span::styled("th", Style::new().fg(Color::Indexed(4))),
            Span::raw("e 界 docs"),
        ]);
        let links = [
            link(4, 6, "https://a.example"),
            link(6, 9, "https://b.example"),
        ];
        let (ansi, width) = line_to_ansi(&line, 20, Some(&links));
        assert_eq!(width, 15);
        assert_eq!(
            ansi,
            "\x1b[0msee \x1b[0m\x1b[38;5;4m\x1b]8;;https://a.example\x1b\\th\x1b[0m\
             \x1b]8;;\x1b\\\x1b]8;;https://b.example\x1b\\e 界\x1b]8;;\x1b\\ docs\x1b[0m"
        );
        // A link that runs past the row's end closes where the row is cut.
        let (cut, _) = line_to_ansi(&line, 7, Some(&links));
        assert!(
            cut.ends_with("\x1b]8;;https://b.example\x1b\\e\x1b]8;;\x1b\\\x1b[0m"),
            "{cut:?}"
        );
        // A written row closes its links before clearing to its end.
        let mut row = Vec::new();
        write_row(&mut row, 20, &line, Some(&links)).unwrap();
        let row = String::from_utf8(row).unwrap();
        assert!(row.starts_with(ansi.strip_suffix("\x1b[0m").unwrap()));
        assert!(row.ends_with("\x1b[K\x1b[0m"));
        // Without links, no escape is written.
        let (plain, _) = line_to_ansi(&line, 20, None);
        assert!(!plain.contains("\x1b]8"));
    }

    #[test]
    fn a_row_whose_links_change_is_written_again() {
        let lines: Vec<Line<'static>> = ["one", "two", "three"].map(Line::raw).into();
        let links = vec![
            None,
            Some(std::sync::Arc::from([link(0, 3, "https://a.example")])),
        ];
        let mut inline = Inline::default();
        let mut output = Vec::new();
        inline
            .draw_linked(
                &mut output,
                20,
                10,
                lines.clone(),
                links.clone(),
                Vec::new(),
            )
            .unwrap();
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("\x1b]8;;https://a.example\x1b\\two\x1b]8;;\x1b\\"));
        assert_eq!(
            inline.plan_linked(20, 10, &lines, &links, &[]),
            InlinePlan::Unchanged
        );
        // Rows past the end of the links have none.
        let mut longer = links.clone();
        longer.push(None);
        assert_eq!(
            inline.plan_linked(20, 10, &lines, &longer, &[]),
            InlinePlan::Unchanged
        );
        assert_eq!(
            inline.plan_linked(20, 10, &lines, &links[..1], &[]),
            InlinePlan::InPlace(vec![1])
        );
        let mut moved = links.clone();
        moved[1] = Some(std::sync::Arc::from([link(0, 2, "https://a.example")]));
        assert_eq!(
            inline.plan_linked(20, 10, &lines, &moved, &[]),
            InlinePlan::InPlace(vec![1])
        );
    }
}
