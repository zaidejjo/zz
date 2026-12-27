//! Shared helpers for the CLI integration tests.
//!
//! A subdirectory is not compiled as its own test target — each test file
//! that needs a helper pulls it in with `mod support;`.

#![allow(dead_code)] // every test file uses a different subset

use std::path::{Path, PathBuf};

/// Platform executable suffix (`".exe"` on Windows, empty elsewhere).
pub const EXE_SUFFIX: &str = std::env::consts::EXE_SUFFIX;

/// File name of a built binary: `name` plus the platform executable suffix.
///
/// `zz build` names its output through `bin_name`/`planned_dest_for`, which
/// append `.exe` for Windows hosts and targets; tests that execute the
/// produced file must use the same name.
pub fn exe_name(name: &str) -> String {
    format!("{name}{EXE_SUFFIX}")
}

/// Path of a built binary inside `dir`.
pub fn exe_in(dir: impl AsRef<Path>, name: &str) -> PathBuf {
    dir.as_ref().join(exe_name(name))
}

/// True when the fixture can run on this host.
///
/// A fixture whose header declares `// platform: unix` (or `windows`)
/// exercises platform-only surface. The harnesses skip it on other hosts
/// instead of reporting a failure the platform cannot fix.
pub fn fixture_supported_here(path: &Path) -> bool {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    match zz_cli::fixture_meta::parse_platform(&text).as_deref() {
        None => true,
        Some("unix") => cfg!(unix),
        Some("windows") => cfg!(windows),
        Some(_) => false,
    }
}

/// True when the native (AOT) backend is opted out of for this test run.
///
/// This is an explicit opt-out (`ZZ_SKIP_NATIVE=1`), not a host-based
/// skip: Windows runs native builds in CI now, so a leg declared
/// `native: true` must actually exercise AOT. VM suites still run
/// everywhere regardless of this flag.
pub fn native_unsupported() -> bool {
    std::env::var_os("ZZ_SKIP_NATIVE").is_some()
}
