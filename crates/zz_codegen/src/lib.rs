//! ZZ native codegen facade.
//!
//! Consumes the DCE-pruned typed program from [`zz_hir`], lowers it to C,
//! embeds the C runtime, and invokes a C compiler to produce a standalone
//! binary. `cc`/`clang`/`gcc` are auto-detected; NO manual tooling install
//! is required on standard systems (they ship with the OS toolchain).
//!
//! The implementation is split into independently compileable crates and
//! re-exported here so downstream crates keep a single import surface:
//!
//! - [`zz_lower`]: HIR → C lowering
//! - [`zz_codegen_cc`]: clang/gcc driver, flag matrix, runtime-archive cache
//! - [`zz_codegen_ffi`]: native + staticlib symbol tables, link metadata
//! - [`zz_codegen_runtime`]: embedded C runtime (single TU) + rebuild guard
//! - `zz_codegen_types`: build options, errors, compiler handles
//!
//! This crate keeps the orchestration (lower-only dumps, native/unit
//! builds) and the end-to-end pipeline tests.

pub use zz_codegen_cc as compile;
pub use zz_codegen_cc::cache;
pub use zz_codegen_ffi as ffi;

pub use compile::{
    build_options_fingerprint, build_options_fingerprint_with, compile_and_run,
    compile_and_run_for_target, detect_clang, detect_clang_with, emit_c_plus_script, host_triple,
    is_macos_target, is_windows_target, sanitize_list, validate, BuildError, BuildOptions, Clang,
    ClangProvider, EmbedAsset, PgoMode,
};
pub use ffi::{ffi_decl, ffi_impl, native_impl, native_supported, FfiError, FFI_VERSION};
pub use zz_codegen_runtime::{C_BUILD_VERSION, RUNTIME_C, RUNTIME_H, RUNTIME_SRC_HASH};
pub use zz_lower as lower;
pub use zz_lower::{mangle, units, LoweredC, Lowerer};

/// Progress sinks for the native pipeline (#629). Re-exported from the
/// zero-dependency types crate so `zz_build` (and the CLI) need only this
/// facade.
pub use zz_codegen_types::{CodegenSink, NoopSink};

use std::collections::HashMap;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};

use zz_ir::build_stamp;
use zz_paths::paths;
use zz_stdlib::zz_std::ZZ_SOURCES;
/// Intentional, tracked VM-only gaps: stdlib funcs the AOT runtime does not
/// implement natively. The preflight in [`build_native_with`] /
/// [`build_native_units_with`] filters these out before failing, so
/// deliberate AOT exclusions (e.g. TLS listeners, the MySQL wire driver)
/// keep aborting at runtime on the VM instead of breaking every build that
/// merely *mentions* them. A gap that is no longer missing (the C impl
/// landed) must be removed here so the list cannot rot; the drift census
/// test [`all_stdlib_funcs_have_c_impls`] enforces this.
pub(crate) const KNOWN_CODEGEN_GAPS: &[(&str, &str)] = &[
    // Non-reachable from parity fixtures (no fixture uses them):
    // Pure-ZZ stdlib functions — run in VM only, no C codegen
    // Pure-ZZ regexp helpers — compiled from zz/regexp/mod.zz and merged
    // into AOT builds as ZZ functions (no C/FFI native needed).
    ("ArgsParser.new", "pure ZZ; lowered as ZZ fn"),
    // Phase 2/3 HTTP natives — deliberate AOT exclusions (VM-only). Each is
    // excluded because porting it to the C HTTP runtime needs infrastructure
    // that does not exist in AOT (rustls TLS, WebSocket handshake + TCP
    // handoff, insecure curl client). They abort loudly (`zz_unimplemented_native`)
    // on AOT — never silently lower to unit.
    // Closure transactions — inlined by the AOT codegen (BEGIN/COMMIT/ROLLBACK
    // around the closure body); no native C implementation needed.
    ("std.sqlz.transaction", "AOT-inlined; no native C impl"),
    ("sqlz.transaction", "AOT-inlined; no native C impl"),
];

/// Lower a pruned typed program to C without compiling.
///
/// Used by dev builds (`zz build` default): the C is dumped to `bin/app.c`
/// for inspection while execution stays on the VM — no toolchain involved.
pub fn lower_only(
    tp: &zz_hir::TypedProgram,
    reach: &zz_hir::ReachableSet,
    entry_main: &str,
) -> LoweredC {
    // Only emit reachable natives for which we have a C impl; the rest are
    // pruned by DCE anyway. If a reachable native lacks a C impl, lower to
    // unit (documented limitation of the MVP runtime).
    let lowerer = Lowerer::new(
        reach.funcs.clone(),
        reach.natives.clone(),
        entry_main.to_string(),
        tp.clone(),
    );
    lowerer.lower()
}

/// Build a native binary from a pruned typed program.
///
/// `target` is the `--target=<triple>` cross triple, or `None` for a
/// native host build. Returns the generated C source (for
/// tests/inspection) and the path to the compiled binary.
pub fn build_native(
    tp: &zz_hir::TypedProgram,
    reach: &zz_hir::ReachableSet,
    entry_main: &str,
    opts: BuildOptions,
    target: Option<&str>,
    out_path: &std::path::Path,
) -> Result<LoweredC, BuildError> {
    // `compile::build` is exactly "detect a provider, then build"; mapping
    // the missing-provider case here keeps the single implementation below.
    let clang = compile::detect_clang().ok_or(BuildError::NoClang)?;
    build_native_with(tp, reach, entry_main, opts, target, &clang, out_path)
}

/// Lower a pruned program in precompiled-runtime mode.
///
/// All native build entry points share this: the lowering mode and the
/// `Lowerer` setup must not drift between the single-TU and per-unit paths.
fn precompiled_lowerer(
    tp: &zz_hir::TypedProgram,
    reach: &zz_hir::ReachableSet,
    entry_main: &str,
) -> Lowerer {
    let mut lowerer = Lowerer::new(
        reach.funcs.clone(),
        reach.natives.clone(),
        entry_main.to_string(),
        tp.clone(),
    );
    lowerer.set_precompiled(true);
    lowerer
}

/// Per-module native build: lower to namespaced translation units and
/// compile them (serially for now) against the precompiled runtime archive.
/// `--embed` tables ride in the entry unit (emitted once, never in the
/// shared header). Returns the entry-unit index for callers that need it.
/// Fail before clang when reachable natives lack a C implementation and are
/// not intentional VM-only gaps (#715). Intentional gaps (TLS listeners,
/// MySQL wire driver, pure-ZZ stdlib functions) are tracked in
/// [`KNOWN_CODEGEN_GAPS`] and deliberately allowed to keep aborting at
/// runtime on the VM instead of breaking every build.
pub(crate) fn reject_unimplemented_natives(names: &[String]) -> Result<(), BuildError> {
    let gaps: std::collections::HashSet<&str> =
        KNOWN_CODEGEN_GAPS.iter().map(|(g, _)| *g).collect();
    let offending: Vec<String> = names
        .iter()
        .filter(|n| !gaps.contains(n.as_str()))
        .cloned()
        .collect();
    if offending.is_empty() {
        Ok(())
    } else {
        Err(BuildError::UnimplementedNative { names: offending })
    }
}

/// Fail before clang when extern plugin calls were silently lowered to
/// `zz_unit()` because their signatures cannot cross the C ABI boundary
/// (#716). Unlike unimplemented natives, there is no intentional gap
/// list here: every degraded extern call is a build error.
pub(crate) fn reject_extern_degraded(names: &[String]) -> Result<(), BuildError> {
    if names.is_empty() {
        Ok(())
    } else {
        Err(BuildError::ExternDegraded {
            names: names.to_vec(),
        })
    }
}

pub fn build_native_units_with(
    tp: &zz_hir::TypedProgram,
    reach: &zz_hir::ReachableSet,
    entry_main: &str,
    opts: BuildOptions,
    target: Option<&str>,
    clang: &compile::Clang,
    out_path: &std::path::Path,
) -> Result<units::LoweredUnits, compile::BuildError> {
    build_native_units_with_sink(
        tp, reach, entry_main, opts, target, clang, out_path, &NoopSink,
    )
}

/// [`build_native_units_with`] with codegen progress notifications (#629):
/// generation → per-unit compilation → link, all reported through `sink`.
// One parameter per pipeline stage (typed program, reach set, entry, opts,
// target, toolchain, output, sink) — same shape as the sink-less entry.
#[allow(clippy::too_many_arguments)]
pub fn build_native_units_with_sink(
    tp: &zz_hir::TypedProgram,
    reach: &zz_hir::ReachableSet,
    entry_main: &str,
    opts: BuildOptions,
    target: Option<&str>,
    clang: &compile::Clang,
    out_path: &std::path::Path,
    sink: &dyn CodegenSink,
) -> Result<units::LoweredUnits, compile::BuildError> {
    // Entry namespace derives from the dotted main key (`main.main` ->
    // `main`); bare test mains land in the prelude bucket with bare fns.
    let entry_ns = units::ns_of(entry_main).to_string();
    let verbose = opts.verbose;
    let t_lower = std::time::Instant::now();
    sink.generating();
    let mut lowerer = precompiled_lowerer(tp, reach, entry_main);
    // Lock elision (D8) is disabled whenever any extern "C" plugin is linked:
    // plugin code runs on arbitrary OS threads and can touch state through
    // the C-ABI, invalidating the assumption that only green-task code
    // touches state.
    if !opts.plugin_link_args.is_empty() || !opts.plugin_artifacts.is_empty() {
        lowerer.set_has_extern_plugin(true);
    }
    // ── Phase 4: PNSA stdlib precompilation cache ──────────────────────
    // Compute per-namespace source hashes from the embedded .zz sources,
    // keyed by (namespace, source content, compiler build stamp). On
    // subsequent builds, unchanged stdlib namespaces skip Rust→C lowering
    // entirely: their pre-lowered CodeUnit is spliced into the unit list
    // instead of re-lowering.
    let ns_sources: HashMap<String, String> = {
        let mut acc: HashMap<String, String> = HashMap::new();
        for (qualified_name, source) in ZZ_SOURCES.iter() {
            // "std:math.scalar.zz" → "math"; "std:collections.vec.zz" → "collections"
            let ns = qualified_name
                .strip_prefix("std:")
                .and_then(|p| p.split('.').next())
                .unwrap_or("");
            if !ns.is_empty() {
                acc.entry(ns.to_string()).or_default().push_str(source);
            }
        }
        acc
    };
    // Reachable stdlib function names per namespace. The cache key must
    // change when the set of needed functions changes: a unit cached for
    // `json.len` alone must not be reused for a build that also needs
    // `json.type`, else the latter is never lowered and is undefined.
    let reachable_per_ns: HashMap<String, Vec<String>> = {
        let mut acc: HashMap<String, Vec<String>> = HashMap::new();
        for fname in &reach.funcs {
            let ns = fname.split('.').next().unwrap_or("");
            if ns_sources.contains_key(ns) {
                acc.entry(ns.to_string()).or_default().push(fname.clone());
            }
        }
        for v in acc.values_mut() {
            v.sort();
            v.dedup();
        }
        acc
    };
    let ns_hashes: HashMap<String, u64> = ns_sources
        .iter()
        .map(|(ns, src)| {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            ns.hash(&mut h);
            src.hash(&mut h);
            build_stamp().hash(&mut h);
            if let Some(fns) = reachable_per_ns.get(ns) {
                for f in fns {
                    f.hash(&mut h);
                }
            }
            (ns.clone(), h.finish())
        })
        .collect();
    // Which stdlib namespaces have at least one reachable function?
    let needed_stdlib_ns: HashSet<String> = reach
        .funcs
        .iter()
        .filter(|fname| {
            ns_sources
                .keys()
                .any(|ns| fname.starts_with(&format!("{ns}.")))
        })
        .map(|fname| {
            fname
                .split('.')
                .next()
                .map(|s| s.to_string())
                .unwrap_or_default()
        })
        .collect();
    // Read cached stdlib units from disk.
    let stdlib_cache_dir = paths::build_cache_dir().join("stdlib_c");
    let mut cached_stdlib: HashMap<String, units::CodeUnit> = HashMap::new();
    for ns in &needed_stdlib_ns {
        if let Some(&hash) = ns_hashes.get(ns) {
            let cache_file = stdlib_cache_dir.join(format!("{ns}-{hash:x}"));
            if let Ok(data) = std::fs::read(&cache_file) {
                if let Ok(cached) = deserialize_stdlib_unit(&data) {
                    cached_stdlib.insert(ns.clone(), cached);
                }
            }
        }
    }
    let mut lowered = lowerer.lower_units(&entry_ns, &cached_stdlib);
    // After lowering, persist newly-lowered stdlib units to the cache.
    // Skip the entry namespace: its unit contains program-specific glue
    // (zz_main, zz_call_main, arena init) that must not be cached.
    let _ = std::fs::create_dir_all(&stdlib_cache_dir);
    for unit in &lowered.units {
        if unit.ns == entry_ns {
            continue;
        }
        if needed_stdlib_ns.contains(&unit.ns) && !cached_stdlib.contains_key(&unit.ns) {
            if let Some(&hash) = ns_hashes.get(&unit.ns) {
                let cache_file = stdlib_cache_dir.join(format!("{}-{hash:x}", unit.ns));
                // Write atomically: temp file in the same directory, then rename.
                // A concurrent crash or `zz cache clean` must never leave a
                // half-written cache unit that would panic the next build.
                let tmp_file = cache_file.with_extension("tmp");
                if std::fs::write(&tmp_file, serialize_stdlib_unit(unit)).is_ok() {
                    let _ = std::fs::rename(&tmp_file, &cache_file);
                }
            }
        }
    }
    reject_unimplemented_natives(&lowered.unimplemented_natives)?;
    reject_extern_degraded(&lowered.extern_degraded)?;
    if verbose {
        eprintln!("zz: timing lower_units={}ms", t_lower.elapsed().as_millis());
    }
    let mut opts = opts;
    lowered.apply_link_needs(&mut opts);
    // Derive native-rt Cargo features from reachable natives (pg/tls/regex/crypto/…)
    // and force float-fmt whenever float Display/JSON stringify is linked.
    // build_staticlib builds zz_native_rt with --no-default-features, so omitting
    // any of these leaves libzz_native_rt.a without the zz_*_raw symbols the link
    // force-extracts (-u zz_float_format_raw, -u zz_pg_*_raw).
    let mut features = crate::ffi::native_rt_features(&reach.natives, &reach.funcs);
    // `float-fmt` must be enabled so `zz_float_format_raw` is defined for
    // float Display; it is harmless dead code (dropped by `--gc-sections`)
    // when no float is formatted.
    if !features.contains(&"float-fmt".to_string()) {
        features.push("float-fmt".to_string());
    }
    features.sort();
    features.dedup();
    opts.native_rt_features = features;
    if !opts.embed_assets.is_empty() {
        let tables = compile::embed_c(&opts.embed_assets);
        match lowered.units.iter_mut().find(|u| u.ns == lowered.entry_ns) {
            Some(u) => {
                u.code.push_str(&tables);
            }
            None => {
                let header = lowered.header.clone();
                lowered.units.push(units::CodeUnit {
                    ns: lowered.entry_ns.clone(),
                    header,
                    code: tables,
                });
            }
        }
    }
    let sources: Vec<compile::UnitSource<'_>> = lowered
        .units
        .iter()
        .map(|u| compile::UnitSource {
            ns: &u.ns,
            header: &u.header,
            code: &u.code,
        })
        .collect();
    sink.generated(lowered.units.len());
    let t_cc = std::time::Instant::now();
    compile::compile_units_with_sink(&sources, out_path, &opts, target, clang, sink)?;
    if verbose {
        eprintln!("zz: timing units_cc_link={}ms", t_cc.elapsed().as_millis());
    }
    Ok(lowered)
}

/// Serialize a [`units::CodeUnit`] to bytes for the Phase 4 stdlib cache.
///
/// Format:
///   `<ns_len>\n<ns><header_len>\n<header><code>`
/// where all length fields are decimal ASCII and `<code>` is the remaining
/// bytes after `<header>`.
fn serialize_stdlib_unit(unit: &units::CodeUnit) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(unit.ns.len().to_string().as_bytes());
    out.push(b'\n');
    out.extend_from_slice(unit.ns.as_bytes());
    out.extend_from_slice(unit.header.len().to_string().as_bytes());
    out.push(b'\n');
    out.extend_from_slice(unit.header.as_bytes());
    out.extend_from_slice(unit.code.as_bytes());
    out
}

/// Deserialize a [`units::CodeUnit`] from bytes produced by
/// [`serialize_stdlib_unit`]. Returns `Err` if the data is truncated or
/// malformed.
fn deserialize_stdlib_unit(data: &[u8]) -> Result<units::CodeUnit, String> {
    // Read namespace length
    let nl_end = data
        .iter()
        .position(|&b| b == b'\n')
        .ok_or("missing namespace length")?;
    let nl: usize = std::str::from_utf8(&data[..nl_end])
        .map_err(|e| format!("bad namespace length: {e}"))?
        .parse()
        .map_err(|e| format!("bad namespace length: {e}"))?;
    let ns_start = nl_end + 1;
    let ns_end = ns_start
        .checked_add(nl)
        .ok_or("namespace length overflow")?;
    if ns_end > data.len() {
        return Err("truncated: namespace body exceeds data".to_string());
    }
    let ns = std::str::from_utf8(&data[ns_start..ns_end])
        .map_err(|e| format!("bad namespace: {e}"))?
        .to_string();

    // Read header length
    if ns_end > data.len() {
        return Err("truncated: header length offset beyond data".to_string());
    }
    let hl_start = ns_end;
    let hl_end = data[hl_start..]
        .iter()
        .position(|&b| b == b'\n')
        .ok_or("missing header length")?
        .checked_add(hl_start)
        .ok_or("header length offset overflow")?;
    if hl_end > data.len() {
        return Err("truncated: header length value exceeds data".to_string());
    }
    let hl: usize = std::str::from_utf8(&data[hl_start..hl_end])
        .map_err(|e| format!("bad header length: {e}"))?
        .parse()
        .map_err(|e| format!("bad header length: {e}"))?;
    let header_start = hl_end + 1;
    let header_end = header_start
        .checked_add(hl)
        .ok_or("header length overflow")?;
    if header_end > data.len() {
        return Err("truncated: header body exceeds data".to_string());
    }
    let header = std::str::from_utf8(&data[header_start..header_end])
        .map_err(|e| format!("bad header: {e}"))?
        .to_string();

    // Remaining bytes are the code
    let code = String::from_utf8_lossy(&data[header_end..]).to_string();

    Ok(units::CodeUnit { ns, header, code })
}

/// [`build_native`] with an explicit Clang provider (honors `--cc`).
pub fn build_native_with(
    tp: &zz_hir::TypedProgram,
    reach: &zz_hir::ReachableSet,
    entry_main: &str,
    opts: BuildOptions,
    target: Option<&str>,
    clang: &Clang,
    out_path: &std::path::Path,
) -> Result<LoweredC, BuildError> {
    build_native_with_sink(
        tp, reach, entry_main, opts, target, clang, out_path, &NoopSink,
    )
}

/// [`build_native_with`] with codegen progress notifications (#629). The
/// single-TU path compiles and links in one clang call, so it reports
/// generation, then one compiled file, then the link boundary.
// Same argument shape as [`build_native_units_with_sink`], plus the sink.
#[allow(clippy::too_many_arguments)]
pub fn build_native_with_sink(
    tp: &zz_hir::TypedProgram,
    reach: &zz_hir::ReachableSet,
    entry_main: &str,
    opts: BuildOptions,
    target: Option<&str>,
    clang: &Clang,
    out_path: &std::path::Path,
    sink: &dyn CodegenSink,
) -> Result<LoweredC, BuildError> {
    let verbose = opts.verbose;
    let t_lower = std::time::Instant::now();
    sink.generating();
    let mut lowerer = precompiled_lowerer(tp, reach, entry_main);
    // Lock elision (D8) is disabled whenever any extern "C" plugin is linked:
    // plugin code runs on arbitrary OS threads and can touch state through
    // the C-ABI, invalidating the assumption that only green-task code
    // touches state.
    if !opts.plugin_link_args.is_empty() || !opts.plugin_artifacts.is_empty() {
        lowerer.set_has_extern_plugin(true);
    }
    let lowered = lowerer.lower();
    reject_unimplemented_natives(&lowered.unimplemented_natives)?;
    reject_extern_degraded(&lowered.extern_degraded)?;
    if verbose {
        eprintln!("zz: timing lower={}ms", t_lower.elapsed().as_millis());
    }
    let mut opts = opts;
    lowered.apply_link_needs(&mut opts);
    // Derive native-rt Cargo features from reachable natives (pg/tls/regex/crypto/…)
    // and force float-fmt whenever float Display/JSON stringify is linked.
    // build_staticlib builds zz_native_rt with --no-default-features, so omitting
    // any of these leaves libzz_native_rt.a without the zz_*_raw symbols the link
    // force-extracts (-u zz_float_format_raw, -u zz_pg_*_raw).
    let mut features = crate::ffi::native_rt_features(&reach.natives, &reach.funcs);
    // `float-fmt` must be enabled so `zz_float_format_raw` is defined for
    // float Display; it is harmless dead code (dropped by `--gc-sections`)
    // when no float is formatted.
    if !features.contains(&"float-fmt".to_string()) {
        features.push("float-fmt".to_string());
    }
    features.sort();
    features.dedup();
    opts.native_rt_features = features;
    sink.generated(1);
    sink.compiling(1, 0);
    let t_cc = std::time::Instant::now();
    compile::build_with(&lowered.source, out_path, opts, target, clang)?;
    sink.file_done(1);
    sink.linking();
    sink.linked();
    if verbose {
        eprintln!("zz: timing clang_link={}ms", t_cc.elapsed().as_millis());
    }
    Ok(lowered)
}

/// Native e2e suite: lowers, compiles with the system C toolchain, runs the
/// binary and diffs stdout against the VM.
///
/// Runs on all targets including Windows: the C runtime uses `platform.h`'s
/// pthread↔C11/Win32 shim and `socket.h`'s POSIX↔Winsock wrappers, so the
/// AOT backend builds on Windows (MSVC via clang-cl). Native legs are
/// exercised in CI for `windows-x86_64` (tier pr) and `windows-aarch64`
/// (tier full).
#[cfg(test)]
mod tests;
