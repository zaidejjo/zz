//! Phase D: per-command modules extracted from the `main.rs` monolith.
//! `main.rs` is reduced to dispatch + `ExitCode` handling.

pub mod helpers;
pub mod run;
