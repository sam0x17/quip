//! Enlarge an already displayed attachment. The transcript, selection targets
//! and scroll position stay on the last chat frame while the worker continues
//! to deliver updates. The viewer has no filesystem or network access.

use super::{App, Arc, Crop, ImageProtocol, Placement, Rect, iterm2};
use crate::{images::fit, keymap::Action::*, palette::role};
use crossterm::event::{KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::{
    Frame,
    layout::Position,
    text::{Line, Span},
};

pub(super) struct Press {
    at: (u16, u16, u32),
    draft: bool,
}

pub(super) struct Viewer {
    keys: Vec<Arc<str>>,
    selected: usize,
    close: Rect,
    closing: bool,
    scroll: crate::app::scroll::Scroll,
}

impl App {
    pub(in crate::app) fn viewing_image(&self) -> bool {
        self.images.viewer.is_some()
    }

    pub(in crate::app) fn image_at(&self, column: u16, row: u16) -> Option<usize> {
        self.images.placed.iter().position(|image| {
            Rect::new(image.x, image.y, image.fit.columns, image.crop.visible)
                .contains(Position::new(column, row))
        })
    }

    pub(in crate::app) fn press_image(&mut self, mouse: MouseEvent) {
        self.images.pressed = None;
        if mouse.modifiers == KeyModifiers::NONE
            && let Some(at) = self.image_at(mouse.column, mouse.row)
        {
            self.images.pressed = Some(Press {
                at: (mouse.column, mouse.row, self.images.placed[at].id),
                draft: mouse.row >= self.view.area.bottom(),
            });
        }
    }

    /// The preview strip is outside the selectable transcript. An editor
    /// selection survives a click here. Dragging away cancels the click.
    pub(in crate::app) fn draft_image_mouse(&mut self, mouse: MouseEvent) -> bool {
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {
                self.images.pressed = None;
                if self.images.chat_frame
                    && self.images.draft.is_some()
                    && mouse.row >= self.view.area.bottom()
                {
                    self.press_image(mouse);
                }
                self.images.pressed.is_some()
            }
            MouseEventKind::Drag(MouseButton::Left)
                if self.images.pressed.as_ref().is_some_and(|p| p.draft) =>
            {
                self.images.pressed = None;
                true
            }
            MouseEventKind::Up(MouseButton::Left)
                if self.images.pressed.as_ref().is_some_and(|p| p.draft) =>
            {
                self.click_image(mouse)
            }
            _ => false,
        }
    }

    /// Selection has already ruled out drags, shift presses and multiple clicks.
    /// A stream may have replaced the image between the press and release.
    pub(in crate::app) fn click_image(&mut self, mouse: MouseEvent) -> bool {
        let Some(pressed) = self.images.pressed.take() else {
            return false;
        };
        if let Some(at) = self.image_at(mouse.column, mouse.row)
            && pressed.draft == (mouse.row >= self.view.area.bottom())
            && pressed.at == (mouse.column, mouse.row, self.images.placed[at].id)
        {
            self.enlarge_image(Some(at));
        }
        // Never activate a different item that moved under the pointer.
        true
    }

    /// Keyboard access starts at the newest image on screen. The regular
    /// layout keeps printed data even after the cache has evicted a copy.
    pub(in crate::app) fn enlarge_image(&mut self, at: Option<usize>) {
        if !self.image_frame_ready() || !self.can_open_delayed_dialog() || self.reduction_open() {
            return;
        }
        let mut keys = Vec::new();
        if self.image_protocol().is_some() {
            if self.fullscreen {
                keys.extend(self.images.placed.iter().map(|image| image.key.clone()));
            } else {
                for row in self.view.shown.clone() {
                    let Some(image) = self.view.sources.get(row).and_then(|s| s.image.as_ref())
                    else {
                        continue;
                    };
                    if image.fit.is_none() || (image.row > 0 && row != self.view.shown.start) {
                        continue;
                    }
                    let key = &image.source.sha256;
                    if !self.images.cache.contains(key) {
                        let Some((_, printed)) = self
                            .images
                            .printed
                            .iter()
                            .find(|((id, _), _)| **id == **key)
                        else {
                            continue;
                        };
                        self.images
                            .cache
                            .insert(key.as_str().into(), printed.image.clone());
                    }
                    keys.push(key.as_str().into());
                }
            }
        }
        if keys.is_empty() {
            self.status = if self.image_protocol().is_none() {
                "Inline images are disabled or unsupported by this terminal.".into()
            } else {
                "No image in view to enlarge.".into()
            };
            return;
        }
        self.cancel_early_enter();
        self.input.disarm_close();
        self.selection.reset();
        self.images.chat_frame = false;
        self.images.viewer = Some(Viewer {
            scroll: self.scroll.clone(),
            selected: at.unwrap_or(keys.len() - 1),
            keys,
            close: Rect::default(),
            closing: false,
        });
    }

    pub(in crate::app) fn close_image_viewer(&mut self) {
        self.images.pressed = None;
        if let Some(viewer) = self.images.viewer.take() {
            self.images.dismissed = true;
            if self.fullscreen {
                self.scroll = viewer.scroll;
                self.images.restore_top = self.scroll.following();
            } else {
                self.release_images();
            }
        }
    }

    pub(in crate::app) fn leave_image_frame(&mut self) {
        self.close_image_viewer();
        self.images.fetching = None;
        self.images.chat_frame = false;
        self.images.restore_top = false;
    }

    pub(in crate::app) fn image_viewer_key(&mut self, key: KeyEvent) -> bool {
        let Some(viewer) = &mut self.images.viewer else {
            // Several events can arrive in one frame. A second close,
            // confirmation or submit must not hit a hidden draft.
            return self.images.dismissed
                && self
                    .keymap
                    .first_match(
                        &[
                            TuiSelectCancel,
                            AppInterrupt,
                            AppImagesView,
                            TuiSelectConfirm,
                            TuiInputSubmit,
                            AppMessageFollowUp,
                            AppClear,
                        ],
                        &key,
                    )
                    .is_some();
        };
        match self.keymap.first_match(
            &[
                TuiSelectCancel,
                AppInterrupt,
                AppImagesView,
                TuiSelectConfirm,
                TuiSelectUp,
                TuiSelectDown,
                TuiEditorCursorLeft,
                TuiEditorCursorRight,
            ],
            &key,
        ) {
            Some(TuiSelectCancel | AppInterrupt | AppImagesView | TuiSelectConfirm) => {
                self.close_image_viewer()
            }
            Some(TuiSelectUp | TuiEditorCursorLeft) => {
                viewer.selected = viewer.selected.saturating_sub(1)
            }
            Some(TuiSelectDown | TuiEditorCursorRight) => {
                viewer.selected = (viewer.selected + 1).min(viewer.keys.len() - 1)
            }
            _ => {}
        }
        true
    }

    pub(in crate::app) fn image_close_at(&self, column: u16, row: u16) -> bool {
        self.images
            .viewer
            .as_ref()
            .is_some_and(|viewer| viewer.close.contains(Position::new(column, row)))
    }

    pub(in crate::app) fn image_viewer_mouse(&mut self, mouse: MouseEvent) -> bool {
        let close = self.image_close_at(mouse.column, mouse.row);
        let Some(viewer) = &mut self.images.viewer else {
            return false;
        };
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => viewer.closing = close,
            MouseEventKind::Drag(MouseButton::Left) => viewer.closing = false,
            MouseEventKind::Up(MouseButton::Left)
                if std::mem::take(&mut viewer.closing) && close =>
            {
                self.close_image_viewer();
                return true;
            }
            _ => {}
        }
        false
    }

    /// Decide before borrowing the alternate screen in regular mode.
    pub(in crate::app) fn image_viewer_ready(&mut self) -> bool {
        if let Some(viewer) = &self.images.viewer
            && (!self.draft_frame_current()
                || self.image_protocol() != self.images.protocol
                || self.image_protocol().is_none()
                || !self.images.cache.contains(&viewer.keys[viewer.selected]))
        {
            self.close_image_viewer();
            self.follow_image_protocol();
        }
        self.viewing_image()
    }

    pub(in crate::app) fn draw_image_viewer(&mut self, frame: &mut Frame) -> bool {
        if !self.image_viewer_ready() {
            return false;
        }
        let Some(protocol) = self.image_protocol() else {
            self.close_image_viewer();
            return false;
        };
        let Some(viewer) = &mut self.images.viewer else {
            return false;
        };
        let key = viewer.keys[viewer.selected].clone();
        let Some((id, image)) = self.images.cache.get(&key) else {
            self.close_image_viewer();
            return false;
        };
        let area = frame.area();
        let last = area.bottom() - 1;
        let cancel = self.keymap.display(TuiSelectCancel);
        let close = if area.width < 7 {
            "×".to_owned()
        } else if cancel.is_empty() || area.width < 28 {
            " Close ".to_owned()
        } else {
            format!(" Close · {cancel} ")
        };
        let button = Span::styled(close, role("accent").reversed());
        viewer.close = Rect::new(area.x, last, area.width.min(button.width() as u16), 1);
        let dimensions = image.dimensions;
        let mut controls = vec![button];
        if viewer.keys.len() > 1 {
            controls.push(Span::styled(
                format!("  {} / {}", viewer.selected + 1, viewer.keys.len()),
                role("text"),
            ));
            let (up, down) = (
                self.keymap.display(TuiSelectUp),
                self.keymap.display(TuiSelectDown),
            );
            if !up.is_empty() && !down.is_empty() {
                controls.push(Span::styled(format!("  {up}/{down} browse"), role("dim")));
            }
        }
        controls.push(Span::styled(
            format!("  {}×{}", dimensions.width, dimensions.height),
            role("dim"),
        ));
        frame.render_widget(Line::from(controls), Rect::new(area.x, last, area.width, 1));
        self.images.candidates.clear();
        if area.height > 1 {
            let kitty = protocol == ImageProtocol::Kitty;
            let height = area.height - 1;
            let max_rows = if kitty {
                height
            } else {
                height.min(iterm2::MAX_ROWS)
            };
            let fit = fit(
                dimensions,
                area.width,
                Some(max_rows),
                self.images.cell,
                kitty,
            );
            self.images.candidates.push(Placement {
                key,
                id,
                dimensions,
                x: area.x + (area.width - fit.columns) / 2,
                y: area.y + (height - fit.rows) / 2,
                fit,
                crop: Crop {
                    hidden: 0,
                    visible: fit.rows,
                },
                cells: 0,
            });
        }
        self.place_images(frame.buffer_mut(), (area.width, area.height), None);
        true
    }
}
