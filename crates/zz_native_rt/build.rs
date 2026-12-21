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
    // C runtime sources that define the strong `zz_vbox_release`,
    // `zz_variant_ok`, `zz_variant_err`, etc. overridden at link time by
    // weak stubs in cabi_fallback.c.
    for src in ["collections.c", "strings.c", "memory.c"] {
        let path = format!("../zz_codegen_runtime/src/runtime/{src}");
        println!("cargo:rerun-if-changed={path}");
    }

    // 1) Cabi fallback shim (weak stubs).
    let mut fallback = cc::Build::new();
    fallback
        .file("cabi_fallback.c")
        .warnings(false)
        .cargo_metadata(false);
    if let Err(_e) = fallback.try_compile("zz_cabi_fallback") {
        println!(
            "cargo:warning=zz_native_rt: no C compiler for the C runtime; \
             VM str-returning FFI natives will hit weak stubs"
        );
        return;
    }

    // 2) Strong C runtime definitions (collections.c: zz_vbox_release,
    // zz_variant_ok, zz_variant_err; memory.c: zz_value_release;
    // strings.c: zz_str_new/zz_bytes_new). core.c has a pre-existing
    // standalone redefinition bug and defines nothing tls.rs needs beyond
    // these, so it is excluded per the plan's contingency.
    let mut runtime = cc::Build::new();
    runtime
        .file("../zz_codegen_runtime/src/runtime/collections.c")
        .file("../zz_codegen_runtime/src/runtime/strings.c")
        .file("../zz_codegen_runtime/src/runtime/memory.c")
        .warnings(false)
        .cargo_metadata(false);
    if let Err(_e) = runtime.try_compile("zz_cabi_runtime") {
        println!(
            "cargo:warning=zz_native_rt: no C compiler for the C runtime \
             sources; VM binaries that call zz_vbox_release may fail with \
             undefined symbol link errors"
        );
        return;
    }

    let out_dir = std::env::var("OUT_DIR").unwrap_or_default();
    println!("cargo:rustc-link-search=native={out_dir}");
    // Whole-archive: the fallback stubs only take effect when linked, and
    // the strong runtime definitions override them at link time.
    println!("cargo:rustc-link-lib=static:+whole-archive=zz_cabi_fallback");
    println!("cargo:rustc-link-lib=static:+whole-archive=zz_cabi_runtime");
}
