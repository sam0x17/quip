//! Where the text of a drawn transcript row comes from, which fullscreen selections copy, and the
//! links drawn on it.
//!
//! Renderers that wrap or decorate text record, beside each row, which of its columns hold
//! source text and whether the next row continues the same line after a soft wrap. A copy then
//! joins wrapped rows into their line and leaves out padding, borders, gutters and markers. They
//! also record the columns of each link on the row, which the terminal draws as an OSC 8 link
//! and a fullscreen click opens, and the rows of a tool result's inline image.

use crate::{
    images::Fit,
    links::RowLinks,
    markdown::copy::{Document, Piece},
};
use quip_types::BlobRef;
use std::sync::Arc;

/// One drawn row's source. The default is a row without provenance, which a copy takes whole,
/// as it is drawn.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct RowSource {
    /// The first display column of source text. The columns before it are decoration: padding,
    /// a quote's border, a list item's continuation indent or a code block's indent.
    pub(crate) start: u16,
    /// Decoration columns inside the text, such as a diff line's number. Empty when both are
    /// equal.
    pub(crate) hole: (u16, u16),
    /// The next row continues this row's line after a soft wrap, which dropped this many spaces
    /// between them.
    pub(crate) wraps: Option<u16>,
    /// The row holds no source text: a spacer, a border, a code fence, a separator or a label
    /// such as a collapsed block's hint.
    pub(crate) synthetic: bool,
    /// Spaces at the start of the line that its wrap dropped from the screen, such as a code
    /// line's indent when its first word did not fit beside it. A copy from the line's start
    /// puts them back.
    pub(crate) lead: u16,
    /// How many Markdown quotes hold the row. A copy over several lines spells each quote it
    /// does not wholly lie in as `> `.
    pub(crate) quote: u8,
    /// The first row of a Markdown list item: how many columns of list markers its item is
    /// nested under in the source. A copy over several lines indents the item by that, less
    /// the shallowest selected item's.
    pub(crate) nest: Option<u16>,
    /// A Markdown table row: each cell's columns and the spaces its wrap dropped after this
    /// row. A copy joins a cell's rows and puts a tab between cells, without the borders and
    /// the padding.
    pub(crate) cells: Option<Arc<[TableCell]>>,
    /// Markdown source for this message and the spans visible in this row.
    pub(crate) markdown: Option<Arc<Document>>,
    pub(crate) pieces: Option<Arc<[Piece]>>,
    /// The links on the row, by display column. Rows get them only while the terminal shows
    /// links.
    pub(crate) links: RowLinks,
    /// The row is one of the rows an image covers, or the line that stands for an
    /// image whose size is not known yet.
    pub(crate) image: Option<ImageRow>,
}

/// A row of an inline image.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ImageRow {
    /// Drafts must still be selected in the current editor before a read.
    pub(crate) draft: bool,
    pub(crate) source: Arc<BlobRef>,
    /// Which of the image's rows this is, from 0. The first holds the image's fallback line
    /// until the terminal draws the image over it.
    pub(crate) row: u16,
    /// The cells the image covers from its first row, or `None` on the fallback line of an
    /// image whose size the client does not know yet.
    pub(crate) fit: Option<Fit>,
}

/// One cell of a drawn table row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TableCell {
    /// The display columns of the cell's text, its padding included.
    pub(crate) columns: (u16, u16),
    /// The cell's text goes on in the next row of the table row, after this many spaces its
    /// wrap dropped.
    pub(crate) wraps: Option<u16>,
}

impl RowSource {
    /// A row without source text.
    pub(crate) const SYNTHETIC: Self = Self {
        start: 0,
        hole: (0, 0),
        wraps: None,
        synthetic: true,
        lead: 0,
        quote: 0,
        nest: None,
        cells: None,
        markdown: None,
        pieces: None,
        links: None,
        image: None,
    };

    /// A row whose source text starts at `start`.
    pub(crate) const fn from(start: u16) -> Self {
        Self {
            start,
            hole: (0, 0),
            wraps: None,
            synthetic: false,
            lead: 0,
            quote: 0,
            nest: None,
            cells: None,
            markdown: None,
            pieces: None,
            links: None,
            image: None,
        }
    }

    /// The same source drawn `by` columns further right, after a prefix of decoration.
    pub(crate) fn shifted(mut self, by: u16) -> Self {
        if by == 0 {
            return self;
        }
        self.start = self.start.saturating_add(by);
        self.hole.0 = self.hole.0.saturating_add(by);
        self.hole.1 = self.hole.1.saturating_add(by);
        // Cached rows can share the same offsets. Copy only those arrays
        // that still have another owner.
        if let Some(cells) = &mut self.cells {
            for cell in Arc::make_mut(cells) {
                cell.columns.0 = cell.columns.0.saturating_add(by);
                cell.columns.1 = cell.columns.1.saturating_add(by);
            }
        }
        if let Some(pieces) = &mut self.pieces {
            for part in Arc::make_mut(pieces) {
                *part = part.shifted(by);
            }
        }
        if let Some(links) = &mut self.links {
            for link in Arc::make_mut(links) {
                link.start = link.start.saturating_add(by);
                link.end = link.end.saturating_add(by);
            }
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::links::LinkSpan;

    #[test]
    fn shifting_a_row_reuses_private_offsets_and_leaves_cached_offsets_alone() {
        let row = RowSource {
            cells: Some(Arc::from([TableCell {
                columns: (0, 2),
                wraps: Some(1),
            }])),
            pieces: Some(Arc::from([Piece {
                columns: 1..2,
                source: 7..8,
            }])),
            links: Some(Arc::from([LinkSpan {
                start: 1,
                end: 2,
                target: Arc::from("https://example.com"),
            }])),
            ..RowSource::default()
        };
        let cached = row.clone();
        let row = row.shifted(0);
        assert!(Arc::ptr_eq(
            row.pieces.as_ref().unwrap(),
            cached.pieces.as_ref().unwrap()
        ));
        let row = row.shifted(3);
        assert_eq!(cached.cells.as_ref().unwrap()[0].columns, (0, 2));
        assert_eq!(cached.pieces.as_ref().unwrap()[0].columns, 1..2);
        assert_eq!(cached.links.as_ref().unwrap()[0].start, 1);
        assert_eq!(row.cells.as_ref().unwrap()[0].columns, (3, 5));
        assert_eq!(row.pieces.as_ref().unwrap()[0].columns, 4..5);
        assert_eq!(row.links.as_ref().unwrap()[0].start, 4);
        let addr = row.pieces.as_ref().unwrap().as_ptr();
        let row = row.shifted(u16::MAX);
        assert_eq!(row.pieces.as_ref().unwrap().as_ptr(), addr);
        assert_eq!(row.pieces.as_ref().unwrap()[0].source, 7..8);
        assert_eq!(row.links.as_ref().unwrap()[0].end, u16::MAX);
        assert_eq!(row.cells.as_ref().unwrap()[0].wraps, Some(1));
    }
}
