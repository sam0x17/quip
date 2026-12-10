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

/// JavaScript's whitespace, which Pi trims prompt templates and skill bodies
/// of. The skill block parser shares it.
#[cfg(feature = "skills")]
pub(crate) use quip_types::skill_block::is_js_whitespace as js_whitespace;
