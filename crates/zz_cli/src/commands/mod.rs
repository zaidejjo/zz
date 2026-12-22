//! Phase D: per-command modules extracted from the `main.rs` monolith.
//! `main.rs` is reduced to dispatch + `ExitCode` handling.

pub mod build;
pub mod check_fix;
pub mod dis;
pub mod eval;
pub mod explain;
pub mod fmt;
pub mod helpers;
pub mod run;
