//! Public entry points for the isolated Strata feature crates.

/// Append-only JSONL transaction journal with dry-run, apply, and drift-checked rollback.
pub use strata_journal as journal;
/// Rule definitions, safety checks, and the preview planner.
pub use strata_organize as organize;
/// Cloud Files guards and Windows lock inspection.
pub use strata_win as win;

pub(crate) mod watcher;
