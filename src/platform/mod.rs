//! Platform-specific filesystem, process, path, and font discovery helpers.
//!
//! Callers use the same API on every target; the `cfg` attributes that select
//! the implementation live in these modules instead of at each call site.

pub(crate) mod font;
pub(crate) mod fs;
pub(crate) mod paths;
