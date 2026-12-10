//! Native tools and extension interfaces for Quip.

mod sdk;
pub use sdk::*;

#[cfg(feature = "sdk")]
pub mod extension;

#[cfg(feature = "skills")]
pub mod skills;

#[cfg(feature = "native")]
pub mod native;
#[cfg(feature = "native")]
pub use native::*;

#[cfg(feature = "native")]
pub mod resources;

/// Whether JavaScript's `String.prototype.trim` removes `c`: Unicode
/// `White_Space` except U+0085, plus U+FEFF. Pi trims prompt templates and
/// skill bodies with it.
#[cfg(feature = "skills")]
pub(crate) fn js_whitespace(c: char) -> bool {
    (c.is_whitespace() && c != '\u{0085}') || c == '\u{feff}'
}
