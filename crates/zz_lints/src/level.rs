//! Re-export of [`LevelSet`], [`LintGroup`], [`LintLevel`] from `zz_diag_core`.
//!
//! Kept here (rather than moved) so `zz_lints::level::{…}` paths used by
//! the checker and lint crates keep working. `LevelSet` is defined in
//! `zz_diag_core` to avoid a dependency cycle: `zz_lints` already depends
//! on `zz_checker_core`, which now stores a `LevelSet` on `Checker`.

pub use zz_diag_core::{LevelSet, LintGroup, LintLevel};
