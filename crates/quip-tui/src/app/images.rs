//! Chat images on the terminal: which images to read in full, the images that
//! cover the rows the transcript reserved for them in fullscreen, and the images the regular
//! layout prints.
//!
//! In fullscreen, kitty commands follow each frame inside one synchronized update. As the
//! reference agent's fullscreen renderer does, a frame whose images moved, changed or were drawn
//! over deletes every placement and places each image in view again; an image the terminal does
//! not hold yet is sent first. A new terminal size clears the screen, after which kitty may have
//! freed the images, so they are sent again. The client reads the images within a screen of the
//! view and keeps them while the view wants them, whatever the cache's bounds, so that it never
//! drops an image only to read it again; the bounds apply to the others, which stay in the
//! terminal too, and an image the cache drops is deleted there.
//!
//! iTerm2 draws images directly into cells. Reserve those cells in every frame so the terminal
//! keeps the image until it moves or disappears. Unlike kitty, iTerm2 has no crop command.
//! A partly visible image shrinks to fit the rows in view without covering the dock.
//!
//! In the regular layout an image is printed with its rows, as the reference agent prints it,
//! with kitty's protocol or iTerm2's. Rows in scrollback cannot change without reprinting
//! everything, so an image takes its rows only once the client holds it, and is printed in the
//! frame that lays them out: an image read while its line is on the screen is printed there,
//! and one whose line left the screen before the read finished is printed when the chat is
//! printed again for the rows that changed above the screen. An image the client never read,
//! such as one above the screen when a chat opens, stays its fallback line. An image once
//! printed keeps its data, as the reference agent keeps every image it rendered, so that a
//! reprint shows it again. The rows an exit leaves are laid out the same way, from fullscreen
//! too, and print the images the client holds.
//!
//! The client makes each image ready for the terminal's protocol: a PNG for kitty, the stored
//! bytes for iTerm2. When `[ui.terminal]` names another protocol, it forgets the images it made
//! ready and reads them again.

use super::App;
use crate::{
    images::{
        CellSize, Fit, Prepared,
        cache::Cache,
        iterm2,
        kitty::{self, Crop},
    },
    network::{Action, ImageScope},
    row_source::{ImageRow, RowSource},
    terminal::RowImage,
    terminal_caps::ImageProtocol,
    transcript::ImageDisplay,
};
use quip_types::{BlobRef, BranchId, SessionId, image::ImageDimensions};
use ratatui::{
    buffer::{Buffer, CellDiffOption},
    layout::Rect,
    text::Line,
};
use std::{
    collections::{HashMap, HashSet},
    hash::{DefaultHasher, Hash, Hasher},
    ops::Range,
    sync::Arc,
};
use tokio::sync::mpsc;

mod draft;
mod viewer;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    Local,
    Stored,
}

struct Fetching {
    key: String,
    origin: Origin,
    draft: bool,
    scope: Arc<(SessionId, BranchId)>,
}

/// The client's images and what the terminal holds of them.
pub(super) struct Images {
    viewer: Option<viewer::Viewer>,
    draft: Option<Box<draft::DraftFrame>>,
    /// Only the last chat frame can supply targets. A switch or a viewer
    /// frame invalidates its hits before the next redraw.
    pub(super) chat_frame: bool,
    pub(super) dismissed: bool,
    pub(super) restore_top: bool,
    pressed: Option<viewer::Press>,
    cache: Cache,
    /// The image being read, by SHA-256. Images are read one at a time.
    fetching: Option<Box<Fetching>>,
    /// Images that cannot be drawn, which are not read again.
    failed: HashMap<String, Origin>,
    /// The pixel size of a terminal cell, from the window size the terminal reports.
    pub(super) cell: CellSize,
    /// Fullscreen: the IDs of the images the terminal holds.
    uploaded: HashSet<u32>,
    /// Fullscreen: what the last frame placed, and the screen size it was drawn at.
    placed: Vec<Placement>,
    size: Option<(u16, u16)>,
    /// Fullscreen: the images in view in the frame being drawn.
    candidates: Vec<Placement>,
    /// Commands for the terminal once the frame is written.
    commands: String,
    /// Regular layout: the images printed in the document, by image and by how many times the
    /// document shows that image above.
    printed: HashMap<(Arc<str>, usize), RowImage>,
    /// The client lays out the rows an exit leaves.
    leaving: bool,
    /// The protocol the images above were made ready for, once the terminal had one.
    protocol: Option<ImageProtocol>,
}

impl Default for Images {
    fn default() -> Self {
        Self {
            viewer: None,
            draft: None,
            chat_frame: false,
            dismissed: false,
            restore_top: false,
            pressed: None,
            cache: Cache::new(first_id()),
            fetching: None,
            failed: HashMap::new(),
            cell: CellSize::default(),
            uploaded: HashSet::new(),
            placed: Vec::new(),
            size: None,
            candidates: Vec::new(),
            commands: String::new(),
            printed: HashMap::new(),
            leaving: false,
            protocol: None,
        }
    }
}

/// An image ID unlikely to match one another program on the terminal chose, as the reference
/// agent picks its IDs at random.
fn first_id() -> u32 {
    let mut hasher = DefaultHasher::new();
    std::process::id().hash(&mut hasher);
    std::time::SystemTime::now().hash(&mut hasher);
    (hasher.finish() % 0x7fff_0000) as u32 + 1
}

/// An image placed over the transcript in a fullscreen frame.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Placement {
    key: Arc<str>,
    id: u32,
    /// The screen cell of its top left corner.
    x: u16,
    y: u16,
    fit: Fit,
    crop: Crop,
    dimensions: ImageDimensions,
    /// The cells under it as the frame drew them, so drawing over them places it again.
    cells: u64,
}

impl App {
    /// The protocol the client reads tool-result images for: the terminal's, while
    /// `[ui.terminal] show_images` is on.
    fn image_protocol(&self) -> Option<ImageProtocol> {
        self.capabilities
            .images
            .filter(|_| self.preferences.ui.terminal.show_images)
    }

    /// Fullscreen keeps rows as soon as an image's size is known. In scrollback, keep
    /// them only for images the client can already print.
    pub(super) fn image_display(&self) -> ImageDisplay {
        let terminal = self.preferences.ui.terminal;
        ImageDisplay {
            protocol: self.image_protocol(),
            held_only: !self.fullscreen || self.images.leaving,
            width_cells: terminal.image_width_cells,
            cell: self.images.cell,
        }
    }

    /// Queue previews use the same stored image and viewer as delivered
    /// messages. The regular terminal may still hold a printed image that
    /// has left the cache. A row without a size schedules a visible read.
    pub(super) fn queued_image(&self, source: &BlobRef, width: u16) -> Option<ImageRow> {
        let display = self.image_display();
        let protocol = display.protocol?;
        let key = &source.sha256;
        let size = self.images.cache.dimensions(key).or_else(|| {
            if !display.held_only {
                return None;
            }
            self.images
                .printed
                .iter()
                .find(|((k, _), _)| **k == **key)
                .map(|(_, row)| row.image.dimensions)
        });
        if size.is_none() && self.images.failed.contains_key(key) {
            return None;
        }
        let fit = size.map(|size| {
            crate::images::fit(
                size,
                width.saturating_sub(2).min(display.width_cells).min(16),
                Some(3),
                display.cell,
                protocol == ImageProtocol::Kitty,
            )
        });
        Some(ImageRow {
            source: Arc::new(source.clone()),
            draft: false,
            row: 0,
            fit,
        })
    }

    /// Forget the images made ready for another protocol than the terminal's, once
    /// `[ui.terminal]` named another: the terminal's images go, and every image is laid out and
    /// read again for the new protocol.
    pub(super) fn follow_image_protocol(&mut self) {
        let Some(protocol) = self.capabilities.images else {
            return;
        };
        if self
            .images
            .protocol
            .is_none_or(|previous| previous == protocol)
        {
            self.images.protocol = Some(protocol);
            return;
        }
        self.release_images();
        let images = std::mem::take(&mut self.images);
        self.images = Images {
            cell: images.cell,
            commands: images.commands,
            protocol: Some(protocol),
            ..Images::default()
        };
        self.transcript.forget_prepared_images();
        self.sync_held_images();
    }

    /// Lay out the rows an exit leaves, which are printed once, as the regular layout lays out
    /// its rows.
    pub(super) fn lay_out_images_for_exit(&mut self) {
        self.images.leaving = true;
    }

    /// Tell the transcript which images the client holds: those in the cache and those the
    /// regular layout printed.
    fn sync_held_images(&mut self) {
        let images = &self.images;
        let held: HashSet<&str> = images
            .cache
            .keys()
            .chain(images.printed.keys().map(|(key, _)| &**key))
            .collect();
        self.transcript.set_images_held(&held);
    }

    /// The document rows whose images the client reads and keeps: those in view, and in
    /// fullscreen those within a screen of it, which scrolling soon shows.
    fn image_window(&self) -> Range<usize> {
        let shown = &self.view.shown;
        let margin = if self.fullscreen { shown.len() } else { 0 };
        let end = shown
            .end
            .saturating_add(margin)
            .min(self.view.sources.len());
        shown.start.saturating_sub(margin).min(end)..end
    }

    /// A missing blob or three dropped reads end attempts for this
    /// attachment only. A fresh chat binding can have different access.
    pub(super) fn retry_stored_images_on_attach(&mut self) {
        self.images.failed.retain(|key, origin| {
            if *origin == Origin::Local {
                return true;
            }
            self.transcript.retry_stored_image(key);
            false
        });
    }

    fn image_binding(&self) -> Option<(SessionId, BranchId)> {
        let session = self.session.as_ref()?;
        let branch = self.branch.as_ref()?;
        (session.id == branch.session_id && session.active_branch == branch.id)
            .then_some((session.id, branch.id))
    }

    pub(super) fn image_frame_ready(&self) -> bool {
        self.images.chat_frame
            && !self.switching
            && !self.upgrade_required
            && self.connection.is_none()
            && self.image_binding().is_some()
            && self.draft_frame_current()
    }

    /// The editor can change between the last paint and the worker reply.
    pub(super) fn owns_image_read(&mut self, scope: &ImageScope) -> bool {
        self.retire_stale_read();
        self.images
            .fetching
            .as_ref()
            .is_some_and(|read| scope.ptr_eq(&Arc::downgrade(&read.scope)))
    }

    /// A draft can disappear while the worker is away. Check it even when
    /// the UI cannot start a new read, so reconnect cannot revive that draft.
    pub(super) fn retire_stale_read(&mut self) {
        let Some(read) = &self.images.fetching else {
            return;
        };
        if self.switching
            || self.upgrade_required
            || self.image_protocol().is_none()
            || self.image_binding() != Some(*read.scope)
            || (read.draft
                && (!self.draft_frame_current()
                    || !self.images.draft.as_ref().is_some_and(|frame| {
                        frame
                            .pictures
                            .iter()
                            .any(|file| file.item.source.sha256 == read.key)
                    })))
        {
            self.images.fetching = None;
        }
    }

    /// Read the next image in or near the view that the client neither holds nor knows it
    /// cannot draw, nearest the view first, when the worker's queue has room.
    pub(super) fn fetch_images(&mut self, actions: &mpsc::Sender<Action>) {
        self.follow_image_protocol();
        self.retire_stale_read();
        if self.images.fetching.is_some() || !self.image_frame_ready() {
            return;
        }
        let (Some(protocol), Some(binding)) = (self.image_protocol(), self.image_binding()) else {
            return;
        };
        if let Some(file) = self.next_draft_image() {
            if let Ok(permit) = actions.try_reserve() {
                let scope = Arc::new(binding);
                let source = &file.item.source;
                let (origin, action) = if file.pending_bytes().is_some() {
                    (
                        Origin::Local,
                        Action::PrepareDraftImage(file.clone(), protocol, Arc::downgrade(&scope)),
                    )
                } else {
                    (
                        Origin::Stored,
                        Action::FetchImage(source.clone(), protocol, Arc::downgrade(&scope)),
                    )
                };
                self.images.fetching = Some(Box::new(Fetching {
                    key: source.sha256.clone(),
                    origin,
                    draft: true,
                    scope,
                }));
                permit.send(action);
            }
            return;
        }
        let shown = self.view.shown.clone();
        let mut rows: Vec<usize> = self.image_window().collect();
        // Rows in view first, then those nearest it.
        rows.sort_by_key(|&row| {
            if row < shown.start {
                shown.start - row
            } else {
                row.saturating_sub(shown.end.saturating_sub(1))
            }
        });
        let next = rows.into_iter().find_map(|row| {
            let image = self.view.sources[row].image.as_ref()?;
            let source = &image.source;
            let sha256 = &source.sha256;
            // The regular layout also holds the images it printed.
            let held = self.images.cache.contains(sha256)
                || (!self.fullscreen
                    && self.images.printed.keys().any(|(key, _)| **key == **sha256));
            if image.draft || held || self.images.failed.contains_key(sha256) {
                return None;
            }
            Some(BlobRef::clone(source))
        });
        if let Some(source) = next
            && let Ok(permit) = actions.try_reserve()
        {
            let scope = Arc::new(binding);
            let action = Action::FetchImage(source.clone(), protocol, Arc::downgrade(&scope));
            self.images.fetching = Some(Box::new(Fetching {
                key: source.sha256,
                origin: Origin::Stored,
                draft: false,
                scope,
            }));
            permit.send(action);
        }
    }

    /// Keep an image the worker made ready for `protocol`, or remember that it cannot be drawn.
    /// A read for a protocol the terminal no longer speaks was asked for before the client
    /// forgot that protocol's images, so it is dropped, and the image is read again for the
    /// terminal's.
    pub(super) fn image_fetched(
        &mut self,
        sha256: String,
        protocol: ImageProtocol,
        outcome: Result<Arc<Prepared>, String>,
    ) {
        self.follow_image_protocol();
        if self.images.protocol != Some(protocol) {
            return;
        }
        let origin = self
            .images
            .fetching
            .take_if(|read| read.key == sha256)
            .map_or(Origin::Stored, |read| read.origin);
        match outcome {
            Ok(prepared) => {
                self.images.failed.remove(&sha256);
                let dimensions = prepared.dimensions;
                self.images.cache.insert(sha256.as_str().into(), prepared);
                self.transcript
                    .set_images_prepared(vec![(sha256, Some(dimensions))]);
                self.sync_held_images();
            }
            Err(_) => {
                self.images.failed.insert(sha256.clone(), origin);
                self.transcript.set_images_prepared(vec![(sha256, None)]);
            }
        }
    }

    /// Find the images in view in a fullscreen frame whose transcript rows from `top` fill
    /// `area`, and clear the cells they cover, before overlays draw. An image is placed only
    /// while the client holds it; until then its first row shows its fallback line.
    pub(super) fn find_images(&mut self, buffer: &mut Buffer, area: Rect, top: usize) {
        self.images.candidates.clear();
        let Some(protocol) = self.image_protocol() else {
            return;
        };
        if area.is_empty() {
            return;
        }
        let mut y = 0;
        while y < area.height {
            let Some(RowSource {
                image:
                    Some(ImageRow {
                        source,
                        row,
                        fit: Some(fit),
                        ..
                    }),
                ..
            }) = self.view.sources.get(top + usize::from(y))
            else {
                y += 1;
                continue;
            };
            let (source, hidden, fit) = (source.clone(), *row, *fit);
            // The image's rows that follow in view.
            let mut visible = 1;
            while y + visible < area.height
                && self
                    .view
                    .sources
                    .get(top + usize::from(y + visible))
                    .and_then(|source| source.image.as_ref())
                    .is_some_and(|image| image.source == source && image.row == hidden + visible)
            {
                visible += 1;
            }
            if let Some((id, prepared)) = self.images.cache.get(&source.sha256) {
                // Remove the whole fallback line even when the preview is narrower.
                let cells = Rect::new(area.x, area.y + y, area.width, visible);
                for position in cells.positions() {
                    if let Some(cell) = buffer.cell_mut(position) {
                        cell.reset();
                    }
                }
                let (fit, crop) = if protocol == ImageProtocol::Iterm2 {
                    let fit = crate::images::fit(
                        prepared.dimensions,
                        fit.columns.min(area.width),
                        Some(visible.min(iterm2::MAX_ROWS)),
                        self.images.cell,
                        false,
                    );
                    (
                        fit,
                        Crop {
                            hidden: 0,
                            visible: fit.rows,
                        },
                    )
                } else {
                    (fit, Crop { hidden, visible })
                };
                self.images.candidates.push(Placement {
                    key: source.sha256.as_str().into(),
                    id,
                    x: cells.x,
                    y: cells.y,
                    fit,
                    crop,
                    dimensions: prepared.dimensions,
                    cells: 0,
                });
            }
            y += visible;
        }
    }

    /// Once overlays have drawn over the fullscreen frame of `size`, decide what the terminal
    /// needs: nothing when the images in view are where they were and nothing was drawn under
    /// them, otherwise their placements again, after the text. An image the search box
    /// (`covered`) overlaps is not placed, as the reference agent hides images under an overlay;
    /// the images go over the flashes, the selection and the jump button, as there.
    pub(super) fn place_images(
        &mut self,
        buffer: &mut Buffer,
        size: (u16, u16),
        covered: Option<Rect>,
    ) {
        let window = self.image_window();
        let iterm = self.images.protocol == Some(ImageProtocol::Iterm2);
        let mut placements = std::mem::take(&mut self.images.candidates);
        placements.retain_mut(|placement| {
            let area = Rect::new(
                placement.x,
                placement.y,
                placement
                    .fit
                    .columns
                    .min(buffer.area.width.saturating_sub(placement.x)),
                placement.crop.visible,
            );
            if covered.is_some_and(|covered| covered.intersects(area)) {
                return false;
            }
            if iterm {
                // The image owns these cells. Ratatui leaves them alone until a
                // later frame drops the mark, when even blank cells are rewritten.
                for position in area.positions() {
                    buffer[position].set_diff_option(CellDiffOption::Skip);
                }
                return true;
            }
            let mut hasher = DefaultHasher::new();
            for position in area.positions() {
                if let Some(cell) = buffer.cell(position) {
                    cell.symbol().hash(&mut hasher);
                    cell.style().hash(&mut hasher);
                }
            }
            placement.cells = hasher.finish();
            true
        });
        let images = &mut self.images;
        // A new size clears the screen, which may free what the terminal held.
        let cleared = images.size.replace(size) != Some(size);
        if cleared {
            images.uploaded.clear();
            images.placed.clear();
        }
        if iterm {
            // iTerm2 cannot reuse an uploaded image by ID. Send only the
            // placements that changed, even when their neighbours moved.
            for placement in &placements {
                if !images.placed.contains(placement)
                    && let Some((_, prepared)) = images.cache.get(&placement.key)
                {
                    iterm2::place(
                        &mut images.commands,
                        placement.x,
                        placement.y,
                        &prepared.base64,
                        placement.fit,
                    );
                }
            }
            images.placed = placements;
        } else if cleared || placements != images.placed {
            if !images.placed.is_empty() {
                images.commands.push_str(kitty::DELETE_PLACEMENTS);
            }
            for placement in &placements {
                if images.uploaded.insert(placement.id)
                    && let Some((_, prepared)) = images.cache.get(&placement.key)
                {
                    images
                        .commands
                        .push_str(&kitty::transmit(placement.id, &prepared.base64));
                }
                images.commands.push_str(&format!(
                    "\x1b[{};{}H{}",
                    placement.y + 1,
                    placement.x + 1,
                    kitty::place(
                        placement.id,
                        placement.fit,
                        placement.dimensions,
                        placement.crop
                    )
                ));
            }
            images.placed = placements;
        }
        let mut wanted = wanted(&self.view.sources, window);
        // The enlarged image can stay onscreen as the transcript scrolls past it.
        wanted.extend(images.placed.iter().map(|image| &*image.key));
        if let Some(frame) = &images.draft {
            wanted.extend(
                frame
                    .pictures
                    .iter()
                    .map(|file| file.item.source.sha256.as_str()),
            );
        }
        let dropped = images.cache.trim(|key| wanted.contains(key));
        for &id in &dropped {
            if images.uploaded.remove(&id) {
                images.commands.push_str(&kitty::delete(id));
            }
        }
        if !dropped.is_empty() {
            self.sync_held_images();
        }
    }

    /// Whether the terminal holds or shows fullscreen images. Every fullscreen frame is one
    /// synchronized update with the commands that follow it, so only tests ask.
    #[cfg(test)]
    pub(super) fn images_engaged(&self) -> bool {
        !self.images.placed.is_empty() || !self.images.uploaded.is_empty()
    }

    /// The commands for the terminal after the frame just drawn.
    pub(super) fn take_image_commands(&mut self) -> String {
        std::mem::take(&mut self.images.commands)
    }

    /// Delete every image the terminal holds for fullscreen, before it leaves fullscreen for a
    /// suspend, an external editor, the regular layout or the shell.
    pub(super) fn release_images(&mut self) {
        self.images.pressed = None;
        if self.images.uploaded.is_empty() && self.images.placed.is_empty() {
            return;
        }
        self.images.uploaded.clear();
        self.images.placed.clear();
        self.images.size = None;
        // Leaving the alternate screen removes iTerm2's cells. On a protocol
        // switch the next frame replaces them just like any other moved image.
        if self.images.protocol == Some(ImageProtocol::Iterm2) {
            return;
        }
        self.images.commands.push_str(kitty::DELETE_ALL);
        // Tests read the commands instead.
        #[cfg(not(test))]
        {
            use std::io::Write as _;
            let commands = std::mem::take(&mut self.images.commands);
            let mut output = std::io::stdout().lock();
            let _ = output
                .write_all(commands.as_bytes())
                .and_then(|()| output.flush());
        }
    }

    /// The images the rows of `document`, a regular-mode frame or the rows left at exit, show,
    /// with each such row emptied of its fallback line. Those rows keep an image's rows only
    /// while the client holds it, so each image they keep is printed: under the ID it was
    /// printed with before, which the terminal writes again only where the rows change, or
    /// under a new one. Leaving fullscreen keeps what the regular document printed before it,
    /// which the exit draws over.
    pub(super) fn inline_images(
        &mut self,
        document: &mut [Line<'static>],
    ) -> Vec<Option<RowImage>> {
        let mut rows = Vec::new();
        if self.dock_only() {
            return rows;
        }
        // Rows keep an image's rows only while the display has a protocol.
        let protocol = self.image_display().protocol;
        let mut printed = std::mem::take(&mut self.images.printed);
        let mut kept = HashMap::new();
        let mut seen: HashMap<&str, usize> = HashMap::new();
        for (index, source) in self.view.sources.iter().enumerate().take(document.len()) {
            let (
                Some(protocol),
                Some(ImageRow {
                    source,
                    row: 0,
                    fit: Some(fit),
                    ..
                }),
            ) = (protocol, &source.image)
            else {
                continue;
            };
            let count = seen.entry(source.sha256.as_str()).or_default();
            let key = (Arc::from(source.sha256.as_str()), *count);
            *count += 1;
            let image = match printed.remove(&key) {
                Some(image) => RowImage { fit: *fit, ..image },
                None => {
                    let held = self
                        .images
                        .cache
                        .get(&source.sha256)
                        .map(|(_, image)| image)
                        .or_else(|| {
                            printed
                                .iter()
                                .chain(&kept)
                                .find(|((key, _), _)| **key == *source.sha256)
                                .map(|(_, printed)| printed.image.clone())
                        });
                    let Some(image) = held else {
                        continue;
                    };
                    RowImage {
                        id: self.images.cache.new_id(),
                        fit: *fit,
                        image,
                        protocol,
                    }
                }
            };
            document[index] = Line::default();
            rows.resize(index, None);
            rows.push(Some(image.clone()));
            kept.insert(key, image);
        }
        if self.fullscreen {
            kept.extend(printed);
        } else {
            // The cache keeps the images on the screen; the printed ones keep their own data.
            let wanted = wanted(&self.view.sources, self.image_window());
            self.images.cache.trim(|key| wanted.contains(key));
        }
        self.images.printed = kept;
        self.sync_held_images();
        rows
    }

    /// The terminal's cell size, read again after it was resized.
    pub(super) fn measure_cells(&mut self) {
        self.images.cell = CellSize::current();
    }
}

/// Images with rows in `window` stay in the cache regardless of its bounds.
fn wanted(sources: &super::render::DocumentView<RowSource>, window: Range<usize>) -> HashSet<&str> {
    window
        .filter_map(|row| sources.get(row))
        .filter_map(|source| source.image.as_ref())
        .map(|image| image.source.sha256.as_str())
        .collect()
}

#[cfg(test)]
pub(super) mod tests;
