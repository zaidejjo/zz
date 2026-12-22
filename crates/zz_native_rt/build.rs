//! Link-time fallbacks for the AOT C runtime symbols.
//!
//! See `cabi_fallback.c`: the Rust FFI entry points in this crate call the
//! *AOT program's* C runtime (`zz_str_new`, `zz_array_new`, …). Those are
//! resolved by the C runtime that `zz build` links next to this archive, but
//! a plain `cargo test` binary (or a plugin cdylib) links the rlib without
//! it. ELF/macOS linkers drop the unreferenced entry points; MSVC keeps them
//! and fails with `LNK2019` for every constructor.
//!
//! The shim is a whole-archive native library: whole-archive matters because
//! the fallback directives only take effect when the object carrying them is
//! linked, and nothing would otherwise reference it. It defines no runtime
//! symbol, so a real AOT definition always wins.
//!
//! Compilation failures are reported as a warning instead of failing the
//! build: a missing C toolchain must not block a plain Rust build, and the
//! original link error then stays visible where it matters (test links).

fn main() {
    println!("cargo:rerun-if-changed=cabi_fallback.c");
    println!("cargo:rerun-if-changed=build.rs");

    let mut build = cc::Build::new();
    build
        .file("cabi_fallback.c")
        .warnings(false)
        // We emit the link directives ourselves so the archive can be
        // whole-archived (cc's default `-l static=` would let the linker
        // drop the object, and the fallback directives with it).
        .cargo_metadata(false);

    // Compile the real C runtime so VM can link real zz_str_new/zz_str_view/…
    // instead of the weak aborting cabi_fallback.c stubs. This makes the C
    // implementation the single source of truth for both engines.
    // Prepend RUNTIME_H so all type declarations (zz_value, etc.) are
    // visible before the module sources that use them.
    // Use clang (GCC rejects the runtime's duplicate static __thread defs;
    // clang accepts them as tentative definitions).
    build.compiler("clang");
    let combined = format!(
        "{}\n{}",
        zz_codegen_runtime::RUNTIME_H,
        zz_codegen_runtime::RUNTIME_C
    );
    // `RUNTIME_H` and `RUNTIME_C` are already `include_str!` of generated
    // single-TU files whose quoted `#include "..."` directives were removed
    // by `zz_codegen_runtime`'s build.rs, so no stripping is needed here.
    // The C runtime defines its own `main()` which would conflict with the
    // VM binary's entry point. Strip it out for VM linking.
    let stripped = strip_main_function(&combined);
    let out =
        std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap_or_default()).join("zz_rt.c");
    std::fs::write(&out, stripped).expect("write zz_rt C source");
    build.file(&out);

    if let Err(_e) = build.try_compile("zz_native_rt_c") {
        println!(
            "cargo:warning=zz_native_rt: no C compiler for the C runtime; \
             VM str-returning FFI natives will hit weak stubs"
        );
        return;
    }
    let out_dir = std::env::var("OUT_DIR").unwrap_or_default();
    println!("cargo:rustc-link-search=native={out_dir}");
    // Whole-archive: real C runtime symbols must be available to VM linkers.
    println!("cargo:rustc-link-lib=static:+whole-archive=zz_native_rt_c");
}

/// Remove the C runtime's `main(int, char**)` function so it doesn't
/// conflict with the VM binary's entry point. The rest of the runtime
/// (constructors, refcounting, etc.) is kept intact.
fn strip_main_function(src: &str) -> String {
    // Find "int main(int argc, char **argv) {" at column 0.
    let marker = "int main(int argc, char **argv) {";
    let mut out = String::new();
    let mut depth: i32 = 0;
    let mut skipping = false;
    for line in src.lines() {
        if !skipping && line.trim_start() == marker {
            skipping = true;
            depth = 1; // the opening brace
            continue;
        }
        if skipping {
            for ch in line.chars() {
                match ch {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            skipping = false;
                        }
                    }
                    _ => {}
                }
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}
