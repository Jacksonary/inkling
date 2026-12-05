//! Headless probe for Inkling's production print handoff.
//!
//! The print tests inject a fake viewer callback, so this harness renders and
//! validates a real PDF without opening a desktop application or a print job.

#[path = "../../../../src/rendering/mod.rs"]
pub mod rendering;
