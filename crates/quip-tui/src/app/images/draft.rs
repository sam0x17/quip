//! Render selected attachments without changing the submission. Fullscreen
//! keeps previews beside the editor. Regular terminals print them in order.
use super::{App, Arc, Crop, ImageProtocol, ImageRow, Line, Origin, Placement, Rect, RowSource};
use crate::{images::fit, keymap::Action::AppImagesView, palette::role};
use quip_runtime::prompt::Attachment;
use quip_types::SessionId;
use ratatui::Frame;

pub(super) struct DraftFrame {
    session: SessionId,
    limit: usize,
    truncated: bool,
    pub(super) pictures: Vec<Attachment>,
}

impl App {
    pub(in crate::app) fn prepare_draft_images(&mut self, width: u16, available: usize) {
        self.images.draft = None;
        if self.image_protocol().is_none()
            || !self.view.editor_keys
            || self.switching
            || self.images.leaving
            || available < 3
            || width < 4
        {
            return;
        }
        let Some(session) = self.session.as_ref() else {
            return;
        };
        // A restored queue can contain many more files than a single
        // paste. Keep only the most recent thumbnails that fit in view.
        let limit = if self.fullscreen {
            usize::from(width / 10)
        } else {
            available / (1 + (available / 3).clamp(2, 10))
        }
        .clamp(1, 4);
        let (pictures, truncated) =
            self.attachments
                .pictures(session.id, self.editor.text(), limit);
        if !pictures.is_empty() {
            self.images.draft = Some(Box::new(DraftFrame {
                session: session.id,
                limit,
                truncated,
                pictures,
            }));
        }
    }

    /// Input and worker updates can both arrive before the next paint.
    /// A restored queue item has no local bytes but is still a draft.
    pub(super) fn draft_frame_current(&self) -> bool {
        self.images.draft.as_ref().is_none_or(|frame| {
            !self.switching
                && self.session.as_ref().is_some_and(|s| s.id == frame.session)
                && self
                    .attachments
                    .pictures(frame.session, self.editor.text(), frame.limit)
                    .0
                    .iter()
                    .map(|f| &f.item)
                    .eq(frame.pictures.iter().map(|f| &f.item))
        })
    }

    pub(super) fn next_draft_image(&self) -> Option<&Attachment> {
        self.images.draft.as_ref()?.pictures.iter().find(|file| {
            let key = &file.item.source.sha256;
            !self.images.cache.contains(key)
                && (self.fullscreen || !self.images.printed.keys().any(|(k, _)| **k == **key))
                && !self.images.unavailable(file)
        })
    }

    fn draft_hint(&self, width: u16, ready: bool) -> Line<'static> {
        let shortcut = self.keymap.text(AppImagesView);
        let hint = if !ready {
            "Preparing image…".to_owned()
        } else if shortcut.is_empty() {
            "Image attachment".to_owned()
        } else {
            format!("{shortcut} to enlarge")
        };
        let hint = if let Some(frame) = &self.images.draft
            && frame.truncated
        {
            format!("Latest {} · {hint}", frame.pictures.len())
        } else {
            hint
        };
        Line::styled(
            crate::app::render::truncate(&hint, usize::from(width), ""),
            role("dim"),
        )
    }

    pub(in crate::app) fn draft_preview_height(&self, available: u16) -> u16 {
        if !self.fullscreen || available < 3 {
            return 0;
        }
        let Some(frame) = &self.images.draft else {
            return 0;
        };
        if frame
            .pictures
            .iter()
            .any(|f| self.images.cache.contains(&f.item.source.sha256))
        {
            (available / 3).clamp(2, 11)
        } else {
            u16::from(frame.pictures.iter().any(|f| !self.images.unavailable(f)))
        }
    }

    pub(in crate::app) fn draw_draft_images(&mut self, frame: &mut Frame, area: Rect) {
        let (Some(protocol), Some(draft)) = (self.image_protocol(), &self.images.draft) else {
            return;
        };
        frame.render_widget(
            self.draft_hint(area.width, area.height > 1),
            Rect::new(area.x, area.y, area.width, 1),
        );
        if area.height < 2 {
            return;
        }
        let columns = (area.width / draft.pictures.len() as u16).max(1);
        let width = columns
            .saturating_sub(1)
            .max(1)
            .min(self.image_display().width_cells);
        for (index, file) in draft.pictures.iter().enumerate() {
            let x = area.x + index as u16 * columns;
            if x >= area.right() {
                break;
            }
            let key = &file.item.source.sha256;
            let Some((id, prepared)) = self.images.cache.get(key) else {
                continue;
            };
            let fit = fit(
                prepared.dimensions,
                width,
                Some(area.height - 1),
                self.images.cell,
                protocol == ImageProtocol::Kitty,
            );
            self.images.candidates.push(Placement {
                key: key.as_str().into(),
                id,
                x,
                y: area.y + 1,
                fit,
                crop: Crop {
                    hidden: 0,
                    visible: fit.rows,
                },
                dimensions: prepared.dimensions,
                cells: 0,
            });
        }
    }

    pub(in crate::app) fn inline_draft_rows(
        &mut self,
        width: u16,
        available: usize,
    ) -> Vec<(Line<'static>, RowSource)> {
        let mut rows = Vec::new();
        if self.fullscreen {
            return rows;
        }
        let (Some(protocol), Some(frame)) = (self.image_protocol(), &self.images.draft) else {
            return rows;
        };
        let max_height = (available / 3).clamp(2, 10) as u16;
        let max_width = width
            .saturating_sub(2)
            .min(self.image_display().width_cells);
        for file in &frame.pictures {
            if self.images.unavailable(file) {
                continue;
            }
            let source = Arc::new(file.item.source.clone());
            let held = self
                .images
                .cache
                .get(&source.sha256)
                .map(|(_, image)| image)
                .or_else(|| {
                    self.images
                        .printed
                        .iter()
                        .find(|((key, _), _)| **key == *source.sha256)
                        .map(|(_, row)| row.image.clone())
                });
            rows.push((self.draft_hint(width, held.is_some()), RowSource::SYNTHETIC));
            let Some(prepared) = held else {
                continue;
            };
            let size = fit(
                prepared.dimensions,
                max_width,
                Some(max_height),
                self.images.cell,
                protocol == ImageProtocol::Kitty,
            );
            for row in 0..size.rows {
                rows.push((
                    Line::default(),
                    RowSource {
                        image: Some(ImageRow {
                            draft: true,
                            source: source.clone(),
                            row,
                            fit: Some(size),
                        }),
                        ..RowSource::SYNTHETIC
                    },
                ));
            }
        }
        rows
    }
}

impl super::Images {
    /// A previous failed blob read says nothing about a fresh local paste.
    fn unavailable(&self, file: &Attachment) -> bool {
        match self.failed.get(&file.item.source.sha256) {
            Some(Origin::Stored) => file.pending_bytes().is_none(),
            Some(Origin::Local) => true,
            None => false,
        }
    }
}
