//! Embedded C runtime for the ZZ native (AOT) backend.
//!
//! The runtime is written in C and shipped inside the compiler binary via
//! `include_str!`: the modular headers/sources under `src/runtime/` are
//! concatenated (dependency order) into two constants that codegen splices
//! into every generated translation unit.
//!
//! In addition, [`build.rs`](crate::build.rs) concatenates the modular
//! headers/sources into two single translation units
//! (`_generated_runtime.h` / `_generated_runtime.c`), removing every
//! `#include "..."` (modular headers are all inlined into one TU; system
//! `<...>` includes are preserved). [`RUNTIME_H`] and [`RUNTIME_C`] are
//! `include_str!` of those generated files, so `strip_quoted_includes` is
//! no longer needed at codegen time.
//!
//! `build.rs` folds a content hash of the C sources into [`RUNTIME_SRC_HASH`]
//! so editing C without touching Rust still forces a rebuild — cargo does
//! not track `include_str!` inputs on its own.

/// The embedded C runtime header. All modular headers under `src/runtime/`
/// are concatenated (dependency order) into a single translation unit at
/// build time by [`build.rs`](crate::build.rs); quoted `#include "..."`
/// directives are removed because the headers are all present in one TU.
/// System `<...>` includes are preserved.
pub const RUNTIME_H: &str = include_str!(env!("ZZ_RUNTIME_GEN_H"));

/// The embedded C runtime implementation. All modular `.c` files are
/// concatenated (dependency order) into a single translation unit at build
/// time by [`build.rs`](crate::build.rs); quoted `#include "..."`
/// directives are removed because the headers are all present in one TU.
/// System `<...>` includes are preserved.
pub const RUNTIME_C: &str = include_str!(env!("ZZ_RUNTIME_GEN_C"));

/// Ordered list of runtime `.c` module names. Matches `RUNTIME_C` concat
/// order so archive members are emitted in dependency order (the symbol
/// index from `ar rcs` makes order non-critical for resolution, but keeping
/// it stable aids debugging).
///
/// The modules are: memory → strings → collections → json → core → math.
/// `memory` and `strings` are lowest-level (used by everything); `core` sits
/// last because it references symbols from all the other modules.
pub const RUNTIME_MODULES: &[&str] = &["memory", "strings", "collections", "json", "core", "math"];

/// Per-module runtime C sources, in `RUNTIME_MODULES` order. Built from
/// `include_str!` so `zz_codegen_cc::cache` can assemble each TU independently
/// without depending on the filesystem layout.
pub const RUNTIME_C_SOURCES: &[(&str, &str)] = &[
    ("memory", include_str!(env!("ZZ_RUNTIME_GEN_C_memory"))),
    ("strings", include_str!(env!("ZZ_RUNTIME_GEN_C_strings"))),
    (
        "collections",
        include_str!(env!("ZZ_RUNTIME_GEN_C_collections")),
    ),
    ("json", include_str!(env!("ZZ_RUNTIME_GEN_C_json"))),
    ("core", include_str!(env!("ZZ_RUNTIME_GEN_C_core"))),
    ("math", include_str!(env!("ZZ_RUNTIME_GEN_C_math"))),
];

/// Version marker for generated binaries.
pub const C_BUILD_VERSION: &str = "0.1.0";

/// Content hash of the embedded C runtime sources, stamped by build.rs
/// (`ZZ_RUNTIME_HASH`). Referenced so the hash is load-bearing: any runtime
/// edit changes this constant, which changes the crate fingerprint and
/// forces a rebuild + fresh embed.
pub const RUNTIME_SRC_HASH: &str = match option_env!("ZZ_RUNTIME_HASH") {
    Some(h) => h,
    None => "0000000000000000",
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_sources_are_embedded() {
        assert!(RUNTIME_H.len() > 1024, "runtime header missing");
        assert!(RUNTIME_C.len() > 1024, "runtime source missing");
        // `build.rs` stamps this; the fallback only fires outside cargo.
        assert_eq!(RUNTIME_SRC_HASH.len(), 16);
    }

    #[test]
    fn runtime_modules_match_runtime_c_order() {
        // `RUNTIME_C_SOURCES` must cover every module in `RUNTIME_MODULES`,
        // in the same order, so the archive emits members deterministically.
        let names: Vec<&str> = RUNTIME_C_SOURCES.iter().map(|(n, _)| *n).collect();
        assert_eq!(names, RUNTIME_MODULES);

        // Concatenating the per-module sources must reproduce `RUNTIME_C`
        // exactly (same bytes, same order) — this guards against drift
        // between the monolithic TU and the per-module assembly.
        let concat: String = RUNTIME_C_SOURCES.iter().map(|(_, s)| *s).collect();
        assert_eq!(concat, RUNTIME_C);
    }

    #[test]
    fn runtime_tus_have_no_quoted_includes() {
        // The generated single-TU header/source must not reference any
        // modular header by quoted include: they are all inlined above.
        // System `<...>` includes (e.g. <math.h>) are intentionally kept.
        assert!(
            !RUNTIME_H.contains("#include \""),
            "generated runtime header still has a quoted include"
        );
        assert!(
            !RUNTIME_C.contains("#include \""),
            "generated runtime source still has a quoted include"
        );
        // Sanity: system includes survive.
        assert!(RUNTIME_C.contains("#include <math.h>"));
    }
}
