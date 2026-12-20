//! Re-embed the C runtime when its sources change.
//!
//! The native backend bakes `src/runtime/*.c|h` into the binary via
//! `include_str!`, which cargo does NOT track: editing C without touching
//! Rust silently shipped stale natives (fresh `zz run --native` linked
//! the old runtime with no diagnostic — observed: probes of edited C
//! kept showing old behavior). `rerun-if-changed` alone cannot fix this
//! (it only gates script re-execution, not crate recompilation), so the
//! script also folds a content hash of the runtime sources into
//! `ZZ_RUNTIME_HASH`: any edit changes the env, which changes the crate
//! fingerprint, forcing a rebuild and a fresh embed.
//!
//! In addition, the script concatenates the modular headers/sources into
//! single translation units at build time, removing every
//! `#include "..."` (modular headers are all inlined into one TU; system
//! `<...>` includes are preserved):
//! - `_generated_runtime.h` — all headers (used for `RUNTIME_H`).
//! - `_generated_runtime.c` — all sources concatenated (used for `RUNTIME_C`).
//! - `_generated_runtime_<module>.c` — one per module source (used for
//!   `RUNTIME_C_SOURCES` / per-module archive TUs; each TU prepends
//!   `_generated_runtime.h`, so per-module quoted includes are dropped).
//!
//! The constants [`RUNTIME_H`], [`RUNTIME_C`] and [`RUNTIME_C_SOURCES`] in
//! `lib.rs` are `include_str!` of these generated files via `cargo:rustc-env`,
//! so the runtime is emitted as proper single TUs and `strip_quoted_includes`
//! is no longer needed at codegen time.
fn main() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let out_dir = std::path::PathBuf::from(
        std::env::var("OUT_DIR").expect("OUT_DIR set by cargo for build scripts"),
    );

    // Headers in dependency order (mirrors RUNTIME_H in lib.rs).
    let header_files = [
        "src/runtime/runtime.h",
        "src/runtime/platform.h",
        "src/runtime/socket.h",
        "src/runtime/core.h",
        "src/runtime/math.h",
        "src/runtime/memory.h",
        "src/runtime/strings.h",
        "src/runtime/collections.h",
        "src/runtime/json.h",
        "src/runtime/lib/zz_stdlib.h",
    ];
    // (module name, source path) in dependency order (mirrors RUNTIME_C /
    // RUNTIME_C_SOURCES in lib.rs).
    let source_modules: &[(&str, &str)] = &[
        ("memory", "src/runtime/memory.c"),
        ("strings", "src/runtime/strings.c"),
        ("collections", "src/runtime/collections.c"),
        ("json", "src/runtime/json.c"),
        ("core", "src/runtime/core.c"),
        ("math", "src/runtime/math.c"),
    ];

    let all_files: &[&str] = &[
        "src/runtime/runtime.h",
        "src/runtime/platform.h",
        "src/runtime/socket.h",
        "src/runtime/core.h",
        "src/runtime/math.h",
        "src/runtime/memory.h",
        "src/runtime/strings.h",
        "src/runtime/collections.h",
        "src/runtime/json.h",
        "src/runtime/lib/zz_stdlib.h",
        "src/runtime/memory.c",
        "src/runtime/strings.c",
        "src/runtime/collections.c",
        "src/runtime/json.c",
        "src/runtime/core.c",
        "src/runtime/math.c",
    ];
    for f in all_files {
        println!("cargo:rerun-if-changed={f}");
    }

    // Remove `#include "..."` (modular headers, all inlined into one TU),
    // keep `#include <...>` (system headers).
    fn strip_quoted_includes(src: &str) -> String {
        src.lines()
            .filter(|line| {
                let t = line.trim_start();
                !(t.starts_with("#include \"") && t.ends_with('"'))
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn read(manifest_dir: &std::path::Path, f: &str) -> String {
        let path = manifest_dir.join(f);
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("failed to read {path:?}: {e}"))
    }

    // Combined single-TU header and source. Joined with no separator to
    // match the original `concat!` of `include_str!` (each file ends with a
    // newline, so concatenation is safe).
    let gen_h = header_files
        .iter()
        .map(|f| strip_quoted_includes(&read(manifest_dir, f)))
        .collect::<Vec<_>>()
        .join("");
    let gen_c = source_modules
        .iter()
        .map(|(_, f)| strip_quoted_includes(&read(manifest_dir, f)))
        .collect::<Vec<_>>()
        .join("");

    let gen_h_path = out_dir.join("_generated_runtime.h");
    let gen_c_path = out_dir.join("_generated_runtime.c");
    std::fs::write(&gen_h_path, &gen_h).expect("write generated runtime header");
    std::fs::write(&gen_c_path, &gen_c).expect("write generated runtime source");

    // Per-module sources: each module's `.c` with quoted includes stripped.
    // The per-module TU prepends the full header, so declarations are
    // available without the modular `#include "runtime.h"`.
    let mut gen_c_modules: Vec<(String, String)> = Vec::new();
    for (name, f) in source_modules {
        let content = strip_quoted_includes(&read(manifest_dir, f));
        let path = out_dir.join(format!("_generated_runtime_{name}.c"));
        let path_str = path.display().to_string();
        std::fs::write(&path, &content).expect("write generated runtime module source");
        gen_c_modules.push((name.to_string(), path_str));
    }

    // FNV-1a over the raw bytes (no extra deps in a build script).
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in gen_h.bytes().chain(gen_c.bytes()) {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    println!("cargo:rustc-env=ZZ_RUNTIME_HASH={hash:016x}");
    // Absolute paths are stable for the duration of this compile; lib.rs
    // reads them back with `include_str!(env!(...))`.
    println!("cargo:rustc-env=ZZ_RUNTIME_GEN_H={}", gen_h_path.display());
    println!("cargo:rustc-env=ZZ_RUNTIME_GEN_C={}", gen_c_path.display());
    for (name, path) in &gen_c_modules {
        println!("cargo:rustc-env=ZZ_RUNTIME_GEN_C_{name}={path}");
    }
}
