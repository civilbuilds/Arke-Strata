//! Strata's preview-first folder organizer, kept independent of Arke's UI.
//!
//! The rule model and planner are pure; callers supply filesystem facts and decide when to apply
//! a plan. This keeps the default behavior safe and makes automatic runs opt-in at the caller.

pub mod core;

mod entry;
mod rename;

pub use core::*;

/// Reads a settings file as UTF-8, preserving invalid data as a distinct error.
pub(crate) fn read_config(path: &std::path::Path) -> std::io::Result<String> {
    std::fs::read_to_string(path)
}
