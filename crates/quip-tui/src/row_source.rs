//! Where the text of a drawn transcript row comes from, which fullscreen selections copy.
//!
//! Renderers that wrap or decorate text record, beside each row, which of its columns hold
//! source text and whether the next row continues the same line after a soft wrap. A copy then
//! joins wrapped rows into their line and leaves out padding, borders, gutters and markers.

/// One drawn row's source. The default is a row without provenance, which a copy takes whole,
/// as it is drawn.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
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
    /// The row holds no source text: a spacer, a border, a code fence or a separator.
    pub(crate) synthetic: bool,
}

impl RowSource {
    /// A row without source text.
    pub(crate) const SYNTHETIC: Self = Self {
        start: 0,
        hole: (0, 0),
        wraps: None,
        synthetic: true,
    };

    /// A row whose source text starts at `start`.
    pub(crate) const fn from(start: u16) -> Self {
        Self {
            start,
            hole: (0, 0),
            wraps: None,
            synthetic: false,
        }
    }

    /// The same source drawn `by` columns further right, after a prefix of decoration.
    pub(crate) fn shifted(self, by: u16) -> Self {
        Self {
            start: self.start.saturating_add(by),
            hole: (
                self.hole.0.saturating_add(by),
                self.hole.1.saturating_add(by),
            ),
            ..self
        }
    }
}
