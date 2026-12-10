//! Runtime capability harness for the production workspace module.
//!
//! The QA runner copies `src/workspace.rs` beside this file. The module's own
//! tests exercise real temporary files for scan/search, no-clobber writes,
//! trash restoration, session state, preferences, and recovery snapshots.

#[macro_use]
pub mod i18n;
pub mod assets;
pub mod crash_fixture;
pub mod document;
pub mod durability;
pub mod platform;
pub mod workspace;
