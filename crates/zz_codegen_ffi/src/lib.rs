//! Link layer for the unified Rust native runtime (Phase 0: FFI foundation).
//!
//! Execution-model contract:
//! - the VM (`zz run`) calls Rust natives directly through the interpreter's
//!   native registry — no linking involved;
//! - AOT (`zz run --native`, `zz build`) links `libzz_native_rt.a` (built
//!   from the `zz_native_rt` leaf crate) and calls its `extern "C"` `zz_rt_*`
//!   functions. Per-module native symbols (regex, crypto, …) join the same
//!   static library from Phase 1 on.
//!
//! Generated C references FFI symbols through two helpers:
//! - [`ffi_impl`] maps a zz native name (`std.regex.compile`) to its C
//!   symbol (`zz_regex_compile`); the call-emission and dispatch logic falls
//!   back to it when the embedded C runtime has no implementation;
//! - [`ffi_prelude`] emits the `extern` declarations for every used FFI
//!   symbol, injected into the generated translation unit by the lowerer.
//!
//! [`ensure_staticlib`] builds (incrementally — plain `cargo build`, whose
//! own cache makes repeat invocations cheap) and publishes an immutable
//! snapshot of the archive that links resolve against (the cargo output is
//! rewritten in place and must never be handed to a linker); [`link_args`]
//! returns the extra `cc` flags. Both are shared by `zz build` and by the
//! link test below, so the test exercises the real link path.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

pub use zz_codegen_types::{
    resolve_target, target_os, BuildOptions, ClangProvider, TargetOs, TargetSpec, WindowsAbi,
};

/// FFI protocol version. Re-exported from `zz_native_rt` (single source of
/// truth); AOT binaries built against a mismatched static library must be
/// rebuilt.
pub use zz_native_rt::FFI_VERSION;

mod generated;

pub mod natives;

pub use generated::{ffi_decl, ffi_impl};
pub use natives::{native_impl, native_supported};

/// C header for the native-runtime FFI: opaque-handle primitives shared by
/// every future module. Handles cross the boundary as `uint64_t` ids (0 is
/// invalid); tags cross as `(pointer, length)` byte strings.
pub const FFI_H: &str = r#"
#include <stdint.h>
#include <stddef.h>
#include <stdbool.h>
uint64_t zz_rt_version(void);
uint64_t zz_rt_handle_alloc(const uint8_t *tag, size_t tag_len);
bool zz_rt_handle_drop(uint64_t id);
uint64_t zz_rt_handle_live(void);
bool zz_rt_handle_tag_eq(uint64_t id, const uint8_t *tag, size_t tag_len);
"#;

/// True when any reachable native is provided by the Rust static library
/// rather than the embedded C runtime. The build links `libzz_native_rt.a`
/// exactly in that case (plus an explicit opt-in via
/// `BuildOptions::native_rt` in `zz_codegen_types`).
///
/// Note: `args.get_raw` maps to the embedded `zz_env_args` symbol, so it
/// alone never triggers the staticlib link (keeps `--static` working).
///
/// SQL note: the C `zz_db_*` natives reference the Postgres symbols
/// unconditionally (backend dispatch is runtime), so ANY sqlz/db/pg
/// reachability links the staticlib — even for sqlite-only programs.
/// The linker pulls only referenced objects and untouched pages never
/// fault in, so the cost is link time + file size, never RSS; registry
/// sources open PG URLs from env vars, which no static analysis can
/// prove, so the conservative gate is load-bearing, not lazy.
pub fn needs_native_rt(natives: &HashSet<String>, funcs: &HashSet<String>) -> bool {
    natives.iter().any(|n| {
        if is_sql_native(n) {
            return true;
        }
        matches!(ffi_impl(n), Some(s) if s != "zz_env_args")
    }) || funcs.iter().any(|f| is_http_stdlib(f) || is_time_stdlib(f))
}

/// `sqlz.*` / `pg.*` spellings (both bare and `std.`-qualified):
/// all lower to the C handle natives whose PG backend lives in the
/// staticlib. MySQL spellings are excluded (still VM-only, lowered to
/// unit — no staticlib symbols involved).
fn is_sql_native(name: &str) -> bool {
    const PREFIXES: &[&str] = &["sqlz.", "std.sqlz.", "pg.", "std.sqlz.postgres."];
    PREFIXES.iter().any(|p| name.starts_with(p))
}

/// True when `name` is an `http` stdlib function reachable as a function
/// value (bare `http.*` or qualified `std.http.*`). The precompiled
/// `std_http.mod.zz.clean.o` inside `libzz_stdlib.a` transitively references
/// native_rt-only symbols (`zz_crypto_*`, `zz_uuid_v7`), so any program
/// reaching an `http` stdlib function must link `libzz_native_rt.a` with the
/// `crypto` and `uuid` features.
fn is_http_stdlib(name: &str) -> bool {
    name.starts_with("http.") || name.starts_with("std.http.")
}

/// True when `name` is a `time` stdlib function reachable as a function value
/// (`time.sleep`, ...). The precompiled
/// `std_time.mod.zz.clean.o` inside `libzz_stdlib.a` transitively references
/// the native_rt-only symbol `zz_time_sleep_micros`, so any program reaching a
/// `time` stdlib function must link `libzz_native_rt.a`.
///
/// Applied to `reach.funcs` (pure-ZZ stdlib functions such as `time.is_leap`
/// live there, not in `reach.natives`). C-inline `time` natives (`now_ms`,
/// `now_nanos`, ...) are defined in `libzz_rt.a` and are covered by the
/// `ffi_impl` check on `reach.natives`, so they are not listed here.
fn is_time_stdlib(name: &str) -> bool {
    name.starts_with("time.") || name.starts_with("std.time.")
}

/// True when the program can reach the Postgres backend: force-extract
/// its objects from the archive at link time (see `PG_LINK_SYMBOLS`).
/// Split from [`needs_native_rt`] (which only decides *whether* to link)
/// because weak C refs never pull archive members on their own.
pub fn needs_pg_link(natives: &HashSet<String>) -> bool {
    natives.iter().any(|n| is_sql_native(n))
}

/// True when reachable natives lower to C calls backed by libcurl
/// (`zz_http_get/post/fetch/post_json` → `http_client_perform`).
/// Only the outbound client needs curl; the server/route/test/dispatch
/// surface is plain epoll + libc. `fetch_insecure` is included
/// conservatively (currently VM-only, but a future C impl would also
/// ride `http_client_perform`).
pub fn needs_curl_link(natives: &HashSet<String>) -> bool {
    natives.iter().any(|n| is_http_client_native(n))
}

/// Map reachable natives to the `zz_native_rt` Cargo features required to
/// build a staticlib that provides their `zz_rt_*` symbols. Coarse feature
/// groups (see `crates/zz_native_rt/Cargo.toml`); a program reaching
/// `std.regexp.*` enables only the `regex` feature, not crypto/tls/etc.
///
/// Callers sort + dedup the result so the feature string is stable and the
/// native-rt cache key is deterministic.
pub fn native_rt_features(natives: &HashSet<String>, funcs: &HashSet<String>) -> Vec<String> {
    let mut out: std::collections::HashSet<String> = std::collections::HashSet::new();
    for n in natives {
        if is_sql_native(n) {
            // pg implies tls (pg_conn does the rustls TLS upgrade).
            out.insert("pg".to_string());
            out.insert("tls".to_string());
            continue;
        }
        // `std_http.mod.zz.clean.o` in `libzz_stdlib.a` transitively references
        // native_rt-only symbols (`zz_crypto_*`, `zz_uuid_v7`), so any program
        // reaching http must build the staticlib with the `crypto` and `uuid`
        // features.
        if is_http_stdlib(n) {
            out.insert("crypto".to_string());
            out.insert("uuid".to_string());
            continue;
        }
        // `ffi_impl` accepts both spellings (`term.flush` | `std.term.flush`);
        // canonicalize to `std.` here so short-form reachables (the spelling
        // `reach.natives` may store after import resolution) enable the same
        // Cargo feature group as their canonical names, matching the
        // `ffi_impl` contract.
        let canonical: String = if n.starts_with("std.") {
            n.to_string()
        } else {
            format!("std.{n}")
        };
        match canonical.as_str() {
            "std.regexp.compile"
            | "std.regexp.find"
            | "std.regexp.is_match"
            | "std.regexp.captures"
            | "std.regexp.replace_all" => {
                out.insert("regex".to_string());
            }
            "std.crypto.argon2_hash"
            | "std.crypto.argon2_verify"
            | "std.crypto.bcrypt_hash"
            | "std.crypto.bcrypt_verify"
            | "std.crypto.ct_eq"
            | "std.crypto.ed25519_keypair"
            | "std.crypto.ed25519_sign"
            | "std.crypto.ed25519_verify"
            | "std.crypto.hmac_sha256"
            | "std.crypto.jwt_decode"
            | "std.crypto.jwt_decode_ed"
            | "std.crypto.jwt_encode"
            | "std.crypto.jwt_encode_ed"
            | "std.crypto.random_bytes"
            | "std.crypto.rsa_keypair"
            | "std.crypto.rsa_sign"
            | "std.crypto.rsa_verify"
            | "std.crypto.sha256"
            | "std.crypto.sha256_bytes"
            | "std.crypto.sha512" => {
                out.insert("crypto".to_string());
            }
            "std.net.tls_connect"
            | "std.net.tls_connect_insecure"
            | "std.net.tls_connect_with_ca"
            | "std.net.tls_write"
            | "std.net.tls_write_bytes"
            | "std.net.tls_read"
            | "std.net.tls_read_bytes"
            | "std.net.tls_read_exact"
            | "std.net.tls_readline"
            | "std.net.tls_set_read_timeout"
            | "std.net.tls_set_write_timeout"
            | "std.net.tls_close"
            | "std.net.tls_peer_addr"
            | "std.net.tls_listen"
            | "std.net.tls_accept"
            | "std.net.tls_shutdown"
            | "std.tls.close"
            | "std.tls.connect"
            | "std.tls.connect_insecure"
            | "std.tls.connect_with_ca"
            | "std.tls.read"
            | "std.tls.read_bytes"
            | "std.tls.read_exact"
            | "std.tls.read_line"
            | "std.tls.set_read_timeout"
            | "std.tls.set_write_timeout"
            | "std.tls.shutdown"
            | "std.tls.write"
            | "std.tls.write_bytes"
            | "std.tls_listener.accept"
            | "std.tls_listener.close"
            | "std.tls_listener.shutdown" => {
                out.insert("tls".to_string());
            }
            "std.process.exit"
            | "std.process.pid"
            | "std.process.run"
            | "std.process.run_with_env"
            | "std.process.spawn"
            | "std.process.spawn_pty"
            | "std.process.wait" => {
                out.insert("process".to_string());
            }
            "std.pty.open" | "std.pty.read" | "std.pty.write" | "std.pty.grantpt"
            | "std.pty.ptsname" | "std.pty.unlockpt" | "std.pty.set_winsz" | "std.pty.isatty" => {
                out.insert("pty".to_string());
            }
            "std.term.enable_raw"
            | "std.term.disable_raw"
            | "std.term.read_key"
            | "std.term.flush"
            | "std.term.is_tty"
            | "std.term.get_size"
            | "std.term.poll" => {
                out.insert("term".to_string());
            }
            "std.signal.install"
            | "std.signal.raise"
            | "std.signal.pending"
            | "std.signal.run_pending" => {
                out.insert("signal".to_string());
            }
            "std.sys.os" | "std.sys.arch" | "std.sys.cpu_count" | "std.sys.hostname"
            | "std.sys.total_mem" | "std.sys.avail_mem" => {
                out.insert("sys".to_string());
            }
            "std.uuid.v4" | "std.uuid.v7" | "std.uuid.is_valid" | "std.uuid.parse" => {
                out.insert("uuid".to_string());
            }
            "std.encoding.base64_decode_bytes" => {
                out.insert("encoding".to_string());
            }
            "std.log.debug" | "std.log.error" | "std.log.info" | "std.log.warn"
            | "std.log.trace" | "std.log.set_level" | "std.log.get_level"
            | "std.log.set_format" | "std.log.span_begin" | "std.log.to_stderr"
            | "std.log.to_file" => {
                out.insert("log".to_string());
            }
            _ => {}
        }
    }
    // Pure-ZZ stdlib functions (e.g. `time.millis`, `http.test`) live in
    // `reach.funcs`, not `reach.natives`. The same module-gated link rule
    // applies: http pulls `crypto`+`uuid`; time needs no feature (its
    // `zz_time_sleep_micros` symbol is unconditional in `time_ext`).
    for f in funcs {
        if is_sql_native(f) {
            out.insert("pg".to_string());
            out.insert("tls".to_string());
            continue;
        }
        if is_http_stdlib(f) {
            out.insert("crypto".to_string());
            out.insert("uuid".to_string());
            continue;
        }
        if is_time_stdlib(f) {
            continue;
        }
    }
    let mut out: Vec<String> = out.into_iter().collect();
    out.sort();
    out
}

/// Single source of truth for the link-policy decision: should the AOT link
/// pull in `libzz_native_rt.a` (and thereby provide `zz_float_format_raw`)?
///
/// The gate is `native_rt || float_link`: an explicit `--native-rt` opt-in,
/// or float formatting (Display/JSON stringify) which needs the Rust-core
/// formatter from the static library. Every site that decides whether to link
/// the staticlib must call this instead of inlining `opts.native_rt ||
/// opts.float_link`, so the policy cannot drift between link args, compile
/// defines (`ZZ_LINK_PG` / `ZZ_LINK_FLOAT`), and cache keys.
pub fn needs_native_runtime_link(opts: &BuildOptions) -> bool {
    opts.native_rt || opts.float_link
}

/// ZZ spellings that lower to curl-backed C client calls, bare and
/// `std.`-qualified. `http.post` is a prefix of `http.post_json`, so one
/// entry covers both; listed explicitly for readability.
fn is_http_client_native(name: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "http.get",
        "http.post",
        "http.put",
        "http.delete",
        "http.fetch",
        "std.http.get",
        "std.http.post",
        "std.http.put",
        "std.http.delete",
        "std.http.fetch",
    ];
    PREFIXES.iter().any(|p| name.starts_with(p))
}

/// True when reachable natives lower to C calls backed by libsqlite3
/// (`zz_db_*` → `sqlite3_*`). Any sqlz/db/pg reachability counts: the C
/// handle dispatch references sqlite unconditionally (backend is chosen
/// at runtime), including the inlined `db.transaction` path which emits
/// `zz_db_exec_raw` directly.
pub fn needs_sqlite_link(natives: &HashSet<String>) -> bool {
    natives.iter().any(|n| is_sql_native(n))
}

/// Staticlib symbols to force-extract (`-u`) when [`needs_pg_link`].
/// One per C-visible `zz_pg_*_raw` entry point; the linker then pulls
/// their whole object (plus rustls) instead of leaving weak imports NULL.
pub const PG_LINK_SYMBOLS: &[&str] = &[
    "zz_pg_connect_raw",
    "zz_pg_exec_raw",
    "zz_pg_query_raw",
    "zz_pg_close_raw",
];

/// Staticlib symbol to force-extract (`-u`) when the float-format gate
/// fires: the C runtime references `zz_float_format_raw` weakly, and weak
/// refs alone never pull archive members.
pub const FLOAT_FMT_SYMBOL: &str = "zz_float_format_raw";

/// `extern` declarations to inject into generated C: the handle-primitive
/// header plus one declaration per used FFI symbol. Emits an empty string
/// when no FFI native is reachable so existing programs generate
/// byte-identical C.
pub fn ffi_prelude(natives: &HashSet<String>) -> String {
    let mut symbols: Vec<&str> = natives.iter().filter_map(|n| ffi_impl(n)).collect();
    symbols.sort_unstable();
    symbols.dedup();
    if symbols.is_empty() {
        return String::new();
    }
    let mut out = String::from(FFI_H);
    out.push('\n');
    for sym in symbols {
        if let Some(decl) = ffi_decl(sym) {
            out.push_str(decl);
            out.push('\n');
        }
    }
    out
}

/// Failure to build, locate, or link the native runtime static library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfiError(pub String);

impl std::fmt::Display for FfiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "native runtime link failed: {}", self.0)
    }
}

impl std::error::Error for FfiError {}

/// Target directory honoring `CARGO_TARGET_DIR` (else `<root>/target`).
fn target_dir(root: &std::path::Path) -> PathBuf {
    std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| root.join("target"))
}

/// Build (incrementally) and locate `libzz_native_rt.a` for `profile`
/// (`release = true` → `--release`, matching optimized AOT builds).
///
/// `provider`/`target` select the Windows ABI (MSVC for system Clang, GNU
/// for Zig) so the right archive is resolved and the cache key never mixes
/// ABIs.
///
/// Fast-path: if the archive already exists and is newer than every source
/// file under `crates/zz_native_rt/src/`, skip `cargo build` entirely.
/// This turns the common case (lib already built) from 0.5-50s → ~0ms.
pub fn ensure_staticlib(
    provider: ClangProvider,
    target: Option<&str>,
    release: bool,
    features: &[String],
) -> Result<PathBuf, FfiError> {
    resolve_staticlib(provider, target, release, features).map(|(lib, _)| lib)
}

/// How the native runtime archive would be resolved: which strategy found
/// it and where the archive lives. Used by `zz doctor` to audit the
/// environment so contributors know whether `zz build` / `zz run --native`
/// can link without `ZZ_NATIVE_RT_DIR`.
pub fn native_rt_resolution(
    provider: ClangProvider,
    target: Option<&str>,
    release: bool,
    features: &[String],
) -> Result<(PathBuf, RtSource, &'static str), FfiError> {
    let (lib, source) = resolve_staticlib(provider, target, release, features)?;
    let strategy = match source {
        RtSource::Cargo => "cargo build from workspace sources",
        RtSource::Cached => "content-addressed cache",
        RtSource::Prebuilt => "shipped prebuilt archive",
    };
    Ok((lib, source, strategy))
}

/// How [`ensure_staticlib`] found the archive: workspace sources get a
/// (cached, incremental) cargo build (or a hit in the content-addressed
/// user cache); release installs use the shipped archive directly — no
/// cargo, no sources, no Rust toolchain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtSource {
    /// Built now (or reused from `target/<profile>`) by cargo.
    Cargo,
    /// Reused from `~/.zz/cache/native-rt/<key>/` (same source tree, same
    /// profile, same rustflags — no cargo invoked).
    Cached,
    /// Shipped next to the compiler binary.
    Prebuilt,
}

fn resolve_staticlib(
    provider: ClangProvider,
    target: Option<&str>,
    release: bool,
    features: &[String],
) -> Result<(PathBuf, RtSource), FfiError> {
    let abi = windows_abi_for(provider, target);
    let archive_name = lib_file_name_for(target_os(target), abi);
    // 1. Explicit `$ZZ_NATIVE_RT_DIR`: Cargo.toml → cargo build, bare
    // archive → use directly. Anything else is a loud misconfiguration.
    if let Some(dir) = std::env::var_os("ZZ_NATIVE_RT_DIR").map(PathBuf::from) {
        if dir.join("Cargo.toml").is_file() {
            return build_staticlib(&dir, provider, target, release, features);
        }
        let prebuilt = dir.join(archive_name);
        if prebuilt.is_file() {
            return Ok((prebuilt, RtSource::Prebuilt));
        }
        return Err(FfiError(format!(
            "ZZ_NATIVE_RT_DIR={} has neither Cargo.toml nor {}; \
             point it at the workspace root or a dir with the prebuilt archive",
            dir.display(),
            archive_name
        )));
    }
    // 2. Dev checkout (compile-time baked layout).
    if let Some(root) = checkout_root() {
        return build_staticlib(&root, provider, target, release, features);
    }
    // 3. Runtime workspace-root fallback: walk up from CWD and the exe
    // directory looking for a Cargo.toml whose tree contains
    // crates/zz_native_rt. Handles release binaries whose baked
    // checkout_root() path is stale, so no ZZ_NATIVE_RT_DIR is required
    // when building from a source checkout on any machine.
    if let Some(root) = runtime_checkout_root() {
        return build_staticlib(&root, provider, target, release, features);
    }
    // 4. Release install: archive shipped next to the binaries.
    if let Some(dir) = find_bundled_libdir(provider, target) {
        return Ok((dir.join(archive_name), RtSource::Prebuilt));
    }
    Err(FfiError(
        "cannot locate native runtime archive; tried:\n \
         - $ZZ_NATIVE_RT_DIR (not set or invalid)\n \
         - compile-time workspace root (stale baked path)\n \
         - runtime workspace root walk from CWD/exe dir (no Cargo.toml found)\n \
         - bundled release libdir (<exe>/lib, /usr/lib/zz)\n \
         set ZZ_NATIVE_RT_DIR to the workspace root or install a release \
         toolchain (which ships the prebuilt native runtime)"
            .to_string(),
    ))
}

/// Compile-time workspace root when it exists on disk (dev checkouts).
/// Release-installed binaries carry a stale baked path — absence is not
/// an error here, just "not a checkout".
fn checkout_root() -> Option<PathBuf> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()?
        .parent()?
        .to_path_buf();
    root.join("Cargo.toml").is_file().then_some(root)
}

/// Runtime workspace-root fallback: walk up from CWD and the exe
/// directory looking for a Cargo.toml whose tree contains
/// crates/zz_native_rt.
fn runtime_checkout_root() -> Option<PathBuf> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()));
    let cwd = std::env::current_dir().ok();
    let candidates: Vec<PathBuf> = exe_dir.into_iter().chain(cwd).collect();
    for start in candidates {
        let mut dir = start;
        loop {
            if dir.join("Cargo.toml").is_file()
                && dir
                    .join("crates")
                    .join("zz_native_rt")
                    .join("Cargo.toml")
                    .is_file()
            {
                return Some(dir);
            }
            match dir.parent() {
                Some(p) if p != dir => dir = p.to_path_buf(),
                _ => break,
            }
        }
    }
    None
}

/// Release-install library directories: `<exe>/lib` (manual unzip) and
/// `<exe>/../lib/zz` (AUR `/usr` layout), plus the absolute AUR path.
/// A dir qualifies by containing the archive — version skew is
/// impossible (the archive ships with the binaries that use it).
fn bundled_lib_candidates() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            out.push(dir.join("lib"));
            if let Some(parent) = dir.parent() {
                out.push(parent.join("lib").join("zz"));
            }
        }
    }
    out.push(PathBuf::from("/usr/lib/zz"));
    out
}

fn find_bundled_libdir(provider: ClangProvider, target: Option<&str>) -> Option<PathBuf> {
    let abi = windows_abi_for(provider, target);
    let archive_name = lib_file_name_for(target_os(target), abi);
    bundled_lib_candidates()
        .into_iter()
        .find(|d| d.join(archive_name).is_file())
}

/// Path to the native-runtime archive, without triggering a build.
/// Checks cargo target dirs (dev checkout) and bundled libdir (release install).
pub fn native_rt_archive_path(provider: ClangProvider, target: Option<&str>) -> Option<PathBuf> {
    let abi = windows_abi_for(provider, target);
    let archive_name = lib_file_name_for(target_os(target), abi);
    // Dev checkout: cargo target dirs
    if let Ok(manifest_dir) = std::env::var("CARGO_MANIFEST_DIR") {
        let root = PathBuf::from(manifest_dir)
            .parent()
            .unwrap_or(Path::new("."))
            .to_path_buf();
        for profile in ["debug", "release"] {
            let path = root.join("target").join(profile).join(archive_name);
            if path.is_file() {
                return Some(path);
            }
        }
    }
    // Release install: bundled libdir
    if let Some(dir) = find_bundled_libdir(provider, target) {
        let path = dir.join(archive_name);
        if path.is_file() {
            return Some(path);
        }
    }
    None
}

/// C name → linker symbol name for a `-u`/`--undefined` request.
///
/// `ld -u` (and the `--undefined`/`-U` family) name a *linker* symbol,
/// not a C identifier. Mach-O prefixes every C symbol with `_`, so a
/// bare `-u zz_float_format_raw` on Darwin only invents a phantom
/// undefined: the link fails with `<initial-undefines>` /
/// `symbol(s) not found` even though the archive defines the C symbol
/// (seen on macOS CI for the float formatter).
pub fn force_undef_symbol(sym: &str, target: Option<&str>) -> String {
    match target_os(target) {
        TargetOs::Macos => format!("_{sym}"),
        _ => sym.to_string(),
    }
}

/// Resolve the Windows ABI for a provider + target triple.
///
/// Returns `None` for non-Windows targets. On Windows the provider fixes
/// the ABI: system Clang → MSVC, Zig → GNU. `ClangProvider::Any` defaults
/// to MSVC (the system-clang default on Windows).
pub fn windows_abi_for(provider: ClangProvider, target: Option<&str>) -> Option<WindowsAbi> {
    if target_os(target) != TargetOs::Windows {
        return None;
    }
    Some(WindowsAbi::for_provider(provider).unwrap_or(WindowsAbi::Msvc))
}

/// Shipped per-ABI Rust std rlib subdirectory under `lib/` for a provider +
/// target. Mirrors [`TargetSpec::shipped_rlib_subdir`]: `Some("rust-msvc")`
/// for MSVC, `Some("rust-gnu")` for GNU, `None` for non-Windows.
pub fn shipped_rlib_subdir(provider: ClangProvider, target: Option<&str>) -> Option<&'static str> {
    windows_abi_for(provider, target).map(WindowsAbi::rust_rlib_dir)
}

/// True when `name` is a Rust std static archive.
///
/// Unix and GNU Windows ship `libstd-<hash>.rlib`; the MSVC toolchain
/// ships `std-<hash>.rlib` with no `lib` prefix. Accept both so a
/// Windows release zip (or a rustc libdir on Windows) is linkable.
fn is_std_rlib_name(name: &str) -> bool {
    name.ends_with(".rlib") && (name.starts_with("libstd-") || name.starts_with("std-"))
}

/// Shipped static libstd in a release lib dir (`libstd-<hash>.rlib`,
/// `std-<hash>.rlib` on MSVC). Same newest-wins pick as the rustc-libdir
/// scan. `None` when the dir ships none (old releases shipped only the
/// shared object).
fn find_shipped_std_rlib(libdir: &std::path::Path) -> Option<String> {
    let entries = std::fs::read_dir(libdir).ok()?;
    let mut found: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| is_std_rlib_name(n))
        .collect();
    found.sort();
    found.pop()
}

/// Shipped shared libstd in a release lib dir (`libstd-<hash>.so`,
/// `.dylib` on macOS, `std-<hash>.dll`/`libstd-<hash>.dll` on Windows),
/// newest pick like the rustc-libdir scan.
/// `None` when the dir ships none (dev target dirs never do).
/// Kept as a fallback for pre-#303 releases that shipped only the
/// shared object; new releases ship the static rlib instead.
fn find_shipped_libstd(libdir: &std::path::Path, os: TargetOs) -> Option<String> {
    let suffixes: &[&str] = match os {
        TargetOs::Macos => &[".dylib"],
        TargetOs::Windows => &[".dll"],
        TargetOs::Linux | TargetOs::Other => &[".so"],
    };
    let entries = std::fs::read_dir(libdir).ok()?;
    let mut found: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| {
            (n.starts_with("libstd-") || n.starts_with("std-"))
                && suffixes.iter().any(|s| n.ends_with(s))
        })
        .collect();
    found.sort();
    found.pop()
}

/// Build or reuse the native runtime archive: returns the path to link and
/// how it was obtained (content-addressed cache hit vs cargo build).
///
/// `provider`/`target` select the Windows ABI for archive naming and the
/// cache key, so MSVC and GNU archives never collide.
fn build_staticlib(
    root: &std::path::Path,
    provider: ClangProvider,
    target: Option<&str>,
    release: bool,
    features: &[String],
) -> Result<(PathBuf, RtSource), FfiError> {
    // `float-fmt` is always enabled: `zz_float_format_raw` must be defined in
    // `libzz_native_rt.a` so any program that formats floats can link. It is
    // harmless dead code (dropped by `--gc-sections`) when no float is
    // formatted, and it avoids fragile feature-computation ordering between
    // `build_release_prechecked` and `apply_link_needs`.
    let mut features = features.to_vec();
    if !features.contains(&"float-fmt".to_string()) {
        features.push("float-fmt".to_string());
    }
    // Content-addressed user cache first: survives `cargo clean`, crate
    // re-clones and separate checkouts of the same source. The key covers
    // the whole runtime tree, the workspace manifest/lockfile and
    // rustflags, so a hit is byte-equivalent to rebuilding.
    let cache_base = zz_paths::paths::build_cache_dir();
    if let Some(hit) = cached_native_rt(&cache_base, root, provider, target, release, &features[..])
    {
        return Ok((hit, RtSource::Cached));
    }

    let abi = windows_abi_for(provider, target);
    let lib = target_dir(root)
        .join(if release { "release" } else { "debug" })
        .join(lib_file_name_for(target_os(target), abi));
    // Sidecar recording which feature set the archive at `lib` was built
    // with, so the fast-path below never reuses an archive built for a
    // different feature set (e.g. a regex-only archive for a tls program).
    let features_sidecar = lib.with_extension("a.features");
    let features_fp = features.join(",");

    // Fast-path: skip cargo build when the archive is already up-to-date
    // *and* was built for the same feature set. An absent sidecar means the
    // archive predates feature tracking (or was built by plain `cargo
    // build`), so we never fast-path it — cargo rebuilds and writes the
    // sidecar.
    if lib.is_file() {
        if let Some(lib_mtime) = file_mtime(&lib) {
            let src_dir = root.join("crates").join("zz_native_rt").join("src");
            let sidecar_matches = std::fs::read_to_string(&features_sidecar)
                .map(|s| s == features_fp)
                .unwrap_or(false);
            if !src_dir_mtime_newer_than(&src_dir, lib_mtime) && sidecar_matches {
                let snap = snapshot_staticlib(&lib, release)?;
                return Ok(
                    match publish_native_rt(
                        &cache_base,
                        root,
                        provider,
                        target,
                        release,
                        &features[..],
                        &snap,
                    ) {
                        Some(path) => (path, RtSource::Cached),
                        None => (snap, RtSource::Cargo),
                    },
                );
            }
        }
    }

    let release_flag = if release { " --release" } else { "" };
    // Progress chatter only on an interactive stderr: `zz run --native`
    // execs the program with inherited stderr, so any build log line would
    // merge with program output (breaking piped `2>` captures and the
    // dual-engine parity harness on cold caches — whichever fixture
    // triggers the one-time staticlib build gains a stray stderr line).
    if std::io::IsTerminal::is_terminal(&std::io::stderr()) {
        let features_str = if features.is_empty() {
            String::new()
        } else {
            format!(" --features {}", features.join(" "))
        };
        eprintln!(
            "zz: building native runtime (cargo build -p zz_native_rt{release_flag}{features_str})..."
        );
    }
    let mut cmd = Command::new("cargo");
    cmd.arg("build")
        .arg("--manifest-path")
        .arg(root.join("Cargo.toml"))
        .arg("-p")
        .arg("zz_native_rt")
        .arg("--no-default-features");
    if !features.is_empty() {
        cmd.arg("--features").arg(features.join(","));
    }
    if release {
        cmd.arg("--release");
    }
    let out = cmd
        .output()
        .map_err(|e| FfiError(format!("cannot run cargo: {e}")))?;
    if !out.status.success() {
        return Err(FfiError(format!(
            "cargo build -p zz_native_rt failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    if !lib.is_file() {
        return Err(FfiError(format!(
            "static library missing after build: {}",
            lib.display()
        )));
    }
    // Record which feature set this archive was built with so the fast-path
    // never reuses it for a different feature set.
    let _ = std::fs::write(&features_sidecar, &features_fp);
    // Release archives ship debug info (workspace profile keeps it:
    // ~200M with DWARF) and every downstream `-O3 -flto=thin` link
    // would page it all in — the link-time OOM on small boxes. The
    // final binaries are stripped anyway (`-s`), so debug info is pure
    // link cost: `snapshot_staticlib` strips the copy it publishes and
    // never mutates the cargo output (a linker may be reading it).
    let snap = snapshot_staticlib(&lib, release)?;
    Ok(
        match publish_native_rt(
            &cache_base,
            root,
            provider,
            target,
            release,
            &features[..],
            &snap,
        ) {
            Some(path) => (path, RtSource::Cached),
            None => (snap, RtSource::Cargo),
        },
    )
}

/// Bump when the key inputs or the on-disk layout change; old entries then
/// stop matching (and are pruned by age/count).
const NATIVE_RT_CACHE_VERSION: &str = "v2";

/// Content key for a workspace-built `zz_native_rt` archive.
///
/// Covers every byte under `crates/zz_native_rt`, the workspace manifest
/// and lockfile (dependency graph + `[profile.*]`), Cargo config and
/// rustflags (they change codegen), the profile, and the enabled features
/// (so a regex-only archive is never reused for a tls program). Returns
/// `None` when `root` is not the workspace layout — an explicit
/// `ZZ_NATIVE_RT_DIR` points at an arbitrary crate tree whose inputs cannot
/// be enumerated safely, so those builds are never cached.
///
/// The provider, target triple, and Windows ABI are hashed into the key so
/// a MSVC archive and a GNU archive for the same source never collide.
fn native_rt_cache_key(
    root: &std::path::Path,
    provider: ClangProvider,
    target: Option<&str>,
    release: bool,
    features: &[String],
) -> Option<String> {
    use std::hash::{Hash, Hasher};

    let crate_dir = root.join("crates").join("zz_native_rt");
    if !crate_dir.join("Cargo.toml").is_file() {
        return None;
    }

    // Read the tree once. Symlinks are skipped: they can point outside the
    // checkout, and following them would make the key depend on unrelated
    // machine state.
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    collect_key_files(&crate_dir, &crate_dir, &mut files).ok()?;
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let manifest = std::fs::read(root.join("Cargo.toml")).ok()?;
    let lock = std::fs::read(root.join("Cargo.lock")).unwrap_or_default();
    let cargo_config = ["config.toml", "config"]
        .iter()
        .find_map(|name| std::fs::read(root.join(".cargo").join(name)).ok())
        .unwrap_or_default();
    let rustflags = std::env::var_os("CARGO_ENCODED_RUSTFLAGS")
        .or_else(|| std::env::var_os("RUSTFLAGS"))
        .map(|v| v.to_string_lossy().into_owned())
        .unwrap_or_default();

    let feed = |h: &mut std::collections::hash_map::DefaultHasher| {
        NATIVE_RT_CACHE_VERSION.hash(h);
        provider.name().hash(h);
        target.unwrap_or("host").hash(h);
        release.hash(h);
        manifest.hash(h);
        lock.hash(h);
        cargo_config.hash(h);
        rustflags.hash(h);
        // Features are sorted + deduped by callers, so the key is stable.
        for f in features {
            f.hash(h);
        }
        for (rel, bytes) in &files {
            rel.hash(h);
            bytes.hash(h);
        }
    };
    // Two independently salted passes: 128 bits, since a collision would
    // link a stale archive instead of rebuilding.
    let mut lo = std::collections::hash_map::DefaultHasher::new();
    let mut hi = std::collections::hash_map::DefaultHasher::new();
    0u8.hash(&mut lo);
    1u8.hash(&mut hi);
    feed(&mut lo);
    feed(&mut hi);
    Some(format!(
        "{NATIVE_RT_CACHE_VERSION}-{:016x}{:016x}",
        lo.finish(),
        hi.finish()
    ))
}

/// Append `(relative path, contents)` for every regular file under `dir`.
fn collect_key_files(
    dir: &std::path::Path,
    base: &std::path::Path,
    out: &mut Vec<(String, Vec<u8>)>,
) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            collect_key_files(&path, base, out)?;
        } else if kind.is_file() {
            let rel = path
                .strip_prefix(base)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, std::fs::read(&path)?));
        }
    }
    Ok(())
}

/// True when `path` starts with the `ar` magic (`!<arch>\n`). Rust
/// staticlibs are ar archives on every platform (`.a`, and MSVC `.lib`),
/// so this rejects empty or truncated cache entries without shelling out.
fn is_static_archive(path: &std::path::Path) -> bool {
    use std::io::Read;
    let mut magic = [0u8; 8];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut magic))
        .map(|_| magic == *b"!<arch>\n")
        .unwrap_or(false)
}

/// Reusable archive for this source tree, if a complete one is cached.
fn cached_native_rt(
    base: &std::path::Path,
    root: &std::path::Path,
    provider: ClangProvider,
    target: Option<&str>,
    release: bool,
    features: &[String],
) -> Option<PathBuf> {
    let key = native_rt_cache_key(root, provider, target, release, features)?;
    let abi = windows_abi_for(provider, target);
    let lib = base
        .join("native-rt")
        .join(&key)
        .join(lib_file_name_for(target_os(target), abi));
    is_static_archive(&lib).then_some(lib)
}

/// Publish `snapshot` into the user cache and return the cached path.
///
/// Best effort: a failure only means this build keeps linking the
/// target-dir snapshot; it never fails the build or poisons the cache.
/// Publishing is a temp copy followed by one atomic `rename`, so readers
/// only ever observe a complete archive and concurrent publishers of the
/// same key race harmlessly (identical bytes, one rename wins).
fn publish_native_rt(
    base: &std::path::Path,
    root: &std::path::Path,
    provider: ClangProvider,
    target: Option<&str>,
    release: bool,
    features: &[String],
    snapshot: &std::path::Path,
) -> Option<PathBuf> {
    let key = native_rt_cache_key(root, provider, target, release, features)?;
    let abi = windows_abi_for(provider, target);
    let dir = base.join("native-rt").join(&key);
    let dst = dir.join(lib_file_name_for(target_os(target), abi));
    if is_static_archive(&dst) {
        return Some(dst);
    }
    if !is_static_archive(snapshot) {
        return None;
    }
    std::fs::create_dir_all(&dir).ok()?;

    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let tmp = dir.join(format!(
        ".tmp-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    copy_shared(snapshot, &tmp).ok()?;
    // A stale invalid entry may occupy `dst`. On Windows `rename` does not
    // replace, so drop it first; POSIX rename replaces atomically and must
    // not open an ENOENT window for a concurrent linker.
    #[cfg(windows)]
    let _ = std::fs::remove_file(&dst);
    if std::fs::rename(&tmp, &dst).is_err() {
        // Lost the publish race: adopt the winner if it is complete.
        let _ = std::fs::remove_file(&tmp);
        return cached_native_rt(base, root, provider, target, release, features);
    }
    prune_native_rt_cache(&base.join("native-rt"), &key);
    Some(dst)
}

/// Bound cache growth: keep the newest [`NATIVE_RT_KEEP`] archives and
/// delete older ones only after a grace window, so a build that resolved a
/// key moments ago can always finish linking.
fn prune_native_rt_cache(root: &std::path::Path, keep: &str) {
    use std::time::{Duration, SystemTime};
    const NATIVE_RT_KEEP: usize = 3;
    const GRACE: Duration = Duration::from_secs(24 * 60 * 60);
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut dirs: Vec<(SystemTime, PathBuf, String)> = entries
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .filter_map(|e| {
            let mtime = e.metadata().ok()?.modified().ok()?;
            let name = e.file_name().to_string_lossy().into_owned();
            Some((mtime, e.path(), name))
        })
        .collect();
    if dirs.len() <= NATIVE_RT_KEEP {
        return;
    }
    dirs.sort_by_key(|d| std::cmp::Reverse(d.0));
    let now = SystemTime::now();
    for (mtime, path, name) in dirs.into_iter().skip(NATIVE_RT_KEEP) {
        if name == keep {
            continue;
        }
        if now.duration_since(mtime).map(|d| d < GRACE).unwrap_or(true) {
            continue;
        }
        let _ = std::fs::remove_dir_all(&path);
    }
}

/// Copy `src` to `dst` through a share-all read handle.
///
/// `std::fs::copy` uses `CopyFileExW` on Windows, which opens the source
/// without `FILE_SHARE_WRITE`: a concurrent producer rewriting the archive
/// (cargo replacing the static lib) then fails with
/// `ERROR_SHARING_VIOLATION`, and so does the copy. `File::open` asks for
/// full sharing on Windows and behaves like `open(2)` on POSIX, so a
/// snapshot never blocks the writer.
fn copy_shared(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<u64> {
    let mut from = std::fs::File::open(src)?;
    let mut to = std::fs::File::create(dst)?;
    std::io::copy(&mut from, &mut to)
}

/// Immutable snapshot of the cargo-built archive, for linking.
///
/// The cargo output path is not stable: `cargo build` replaces the file,
/// and the debug strip used to rewrite it in place, so a concurrent linker
/// could read a torn archive — `file truncated`, `file format not
/// recognized`, or `undefined reference to zz_float_format_raw` when the
/// C runtime archive's member was already published (#548).
///
/// Every link now consumes a snapshot keyed by the archive's length + mtime:
/// copied to a private temp, stripped there, and published with one atomic
/// `rename`. A reader can only ever observe a complete, immutable file, and
/// a writer never sees a reader's path change under it. Cross-process
/// publishers of the same key race harmlessly (identical bytes, `rename`
/// picks the winner).
fn snapshot_staticlib(lib: &std::path::Path, strip: bool) -> Result<PathBuf, FfiError> {
    use std::io::Read;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;
    use std::time::{Duration, Instant, UNIX_EPOCH};

    // Serialize this process's copies; the double-check under the lock
    // keeps parallel transient builds from each copying ~200M.
    static SNAPSHOT_LOCK: Mutex<()> = Mutex::new(());
    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn stamp(path: &std::path::Path) -> Option<(u64, u128)> {
        let meta = std::fs::metadata(path).ok()?;
        let mtime = meta
            .modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_nanos();
        Some((meta.len(), mtime))
    }

    // Byte-identity check: `tmp` must be a faithful copy of `lib` as it
    // exists right now. `std::fs::write` truncates the archive in place, so
    // an open fd observed mid-mutation can read a torn mix (e.g. writer flips
    // a→b→a within one mtime grain, leaving len+mtime unchanged). Metadata
    // stability alone cannot detect that; comparing bytes can.
    fn same_content(a: &std::path::Path, b: &std::path::Path) -> bool {
        let Ok(ma) = std::fs::metadata(a) else {
            return false;
        };
        let Ok(mb) = std::fs::metadata(b) else {
            return false;
        };
        if ma.len() != mb.len() {
            return false;
        }
        let Ok(mut fa) = std::fs::File::open(a) else {
            return false;
        };
        let Ok(mut fb) = std::fs::File::open(b) else {
            return false;
        };
        let mut ba = [0u8; 8192];
        let mut bb = [0u8; 8192];
        loop {
            let ra = fa.read(&mut ba).unwrap_or(0);
            let rb = fb.read(&mut bb).unwrap_or(0);
            if ra != rb {
                return false;
            }
            if ra == 0 {
                return true;
            }
            if ba[..ra] != bb[..rb] {
                return false;
            }
        }
    }

    let Some((len, mtime)) = stamp(lib) else {
        // Missing archive: let the caller's link report it in its own
        // words instead of masking it with a snapshot error.
        return Ok(lib.to_path_buf());
    };
    let parent = lib
        .parent()
        .ok_or_else(|| FfiError(format!("static library has no parent: {}", lib.display())))?;
    let root = parent.join("zz_native_rt-snapshots");
    let key = format!("{len}-{mtime}-{}", if strip { "stripped" } else { "plain" });
    let dir = root.join(&key);
    let snap = dir.join(lib_file_name());

    // Reuse: the key pins the source archive version and the stripping
    // mode, and publishing is atomic, so any non-empty file in the key
    // dir is a complete copy of exactly this input.
    if let Some((snap_len, _)) = stamp(&snap) {
        if snap_len > 0 {
            return Ok(snap);
        }
        // Torn/garbage snapshot (killed mid-copy before the rename guard
        // existed): rebuild rather than link it.
        let _ = std::fs::remove_file(&snap);
    }

    let _guard = SNAPSHOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((snap_len, _)) = stamp(&snap) {
        if snap_len > 0 {
            return Ok(snap);
        }
    }
    std::fs::create_dir_all(&dir)
        .map_err(|e| FfiError(format!("cannot create {}: {e}", dir.display())))?;

    // Copy only from a stable source: a writer that changes the archive
    // mid-copy (cargo building another target, another process's build)
    // must be waited out, never published. Release static libs are ~200M
    // on a cold cache, hence the generous deadline.
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let before = stamp(lib);
        let tmp = dir.join(format!(
            ".{}.{}.tmp",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let copied = copy_shared(lib, &tmp).ok().and_then(|_| stamp(&tmp));
        let after = stamp(lib);
        let metadata_stable = matches!(
            (before, copied, after),
            (Some(b), Some(c), Some(a)) if b == a && c.0 == b.0 && c.0 > 0
        );
        let stable = if metadata_stable {
            // Byte-identity: the open-fd copy may have observed a torn mix
            // if the source was truncated+rewritten mid-copy (even changed
            // back within one mtime grain). Reject unless tmp equals lib now.
            same_content(lib, &tmp) && {
                // Settling window: the source must stay put across it —
                // length AND bytes. A writer preempted mid-`write_all` can
                // hold a torn length steady for the whole comparison pass
                // (observed tearing under parallel-suite load with a 2ms
                // window), so the window must dwarf a scheduler-scale
                // stall. A torn publish is cached under its content key and
                // reused, so it must be waited out, never published.
                std::thread::sleep(Duration::from_millis(25));
                stamp(lib) == Some(before.unwrap()) && same_content(lib, &tmp)
            }
        } else {
            false
        };
        if stable {
            if strip {
                strip_debug_symbols(&tmp);
            }
            match std::fs::rename(&tmp, &snap) {
                Ok(()) => {
                    prune_staticlib_snapshots(&root, &key);
                    return Ok(snap);
                }
                // Lost a publish race: adopt whatever won.
                Err(_) => {
                    let _ = std::fs::remove_file(&tmp);
                    if let Some((snap_len, _)) = stamp(&snap) {
                        if snap_len > 0 {
                            return Ok(snap);
                        }
                    }
                }
            }
        } else {
            let _ = std::fs::remove_file(&tmp);
        }
        if Instant::now() >= deadline {
            return Err(FfiError(format!(
                "native runtime archive keeps changing while snapshotting: {} ({:?})",
                lib.display(),
                stamp(lib)
            )));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Bound snapshot growth: superseded archive versions are dead weight
/// (~200M each in release). Keep the newest few — a concurrent process may
/// still be linking one it resolved moments ago — and only delete entries
/// past a grace window.
fn prune_staticlib_snapshots(root: &std::path::Path, keep: &str) {
    use std::time::{Duration, SystemTime};
    const KEEP: usize = 4;
    // A day of grace: any build that resolved an old snapshot has long
    // finished linking by then, so pruning can never pull a file out from
    // under a live `clang`.
    const GRACE: Duration = Duration::from_secs(24 * 60 * 60);
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut dirs: Vec<(SystemTime, PathBuf, String)> = entries
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .filter_map(|e| {
            let mtime = e.metadata().ok()?.modified().ok()?;
            let name = e.file_name().to_string_lossy().into_owned();
            Some((mtime, e.path(), name))
        })
        .collect();
    if dirs.len() <= KEEP {
        return;
    }
    dirs.sort_by_key(|d| std::cmp::Reverse(d.0));
    let now = SystemTime::now();
    for (mtime, path, name) in dirs.into_iter().skip(KEEP) {
        if name == keep {
            continue;
        }
        if now.duration_since(mtime).map(|d| d < GRACE).unwrap_or(true) {
            continue;
        }
        let _ = std::fs::remove_dir_all(&path);
    }
}

/// Drop DWARF/debug sections from `path` in place, keeping the symbol
/// table (linking unaffected). Returns whether anything was stripped.
/// Silent on all paths: failures (missing binutils, foreign formats)
/// just mean a heavier downstream link, never a build error.
fn strip_debug_symbols(path: &std::path::Path) -> bool {
    // COFF import/static libs are not handled here.
    if cfg!(windows) {
        return false;
    }
    // GNU strip uses -g, BSD/macOS strip uses -S for the same.
    let flag = if cfg!(target_vendor = "apple") {
        "-S"
    } else {
        "-g"
    };
    let before = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let status = std::process::Command::new("strip")
        .arg(flag)
        .arg(path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    match status {
        Ok(s) if s.success() => std::fs::metadata(path)
            .map(|m| m.len() < before)
            .unwrap_or(false),
        _ => false,
    }
}

/// Return the modification time of a file, or `None` on error.
fn file_mtime(path: &std::path::Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).ok().and_then(|m| m.modified().ok())
}

/// True when any `.rs` file under `dir` is newer than `threshold`.
fn src_dir_mtime_newer_than(dir: &std::path::Path, threshold: std::time::SystemTime) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension().is_some_and(|e| e == "rs") {
            if let Ok(meta) = std::fs::metadata(&p) {
                if let Ok(mtime) = meta.modified() {
                    if mtime > threshold {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Static library file name for a platform family + Windows ABI.
///
/// MSVC on Windows → `zz_native_rt.lib` (cargo's staticlib output name).
/// GNU on Windows → `libzz_native_rt_gnu.a` (distinct from cargo's
/// `libzz_native_rt.a` so both ABIs coexist in one release zip).
/// Non-Windows → `libzz_native_rt.a`.
pub fn lib_file_name_for(os: TargetOs, windows_abi: Option<WindowsAbi>) -> &'static str {
    match (os, windows_abi) {
        (TargetOs::Windows, Some(WindowsAbi::Msvc)) => "zz_native_rt.lib",
        (TargetOs::Windows, Some(WindowsAbi::Gnu)) => "libzz_native_rt_gnu.a",
        // Windows without an explicit ABI: default to MSVC (system clang).
        (TargetOs::Windows, None) => "zz_native_rt.lib",
        _ => "libzz_native_rt.a",
    }
}

/// Static library file name for the current host platform.
///
/// Host Windows defaults to the MSVC ABI (system clang); callers that know
/// the provider/ABI should use [`lib_file_name_for`] instead.
pub fn lib_file_name() -> &'static str {
    let os = target_os(None);
    let abi = if cfg!(windows) {
        Some(WindowsAbi::Msvc)
    } else {
        None
    };
    lib_file_name_for(os, abi)
}

/// System libraries appended after the Rust archives on every link.
///
/// Linux keeps the historical set (`-lpthread -ldl -lm`). The BSDs ship
/// `dlopen` in libc — there is no `libdl`, and passing `-ldl` breaks the
/// link — so they get `-lpthread -lm` only. macOS is Unix but its C
/// stacks live in frameworks, not flat libraries: `sysinfo` (memory/disk
/// stats) needs CoreFoundation and IOKit, and `ring`'s RNG path can call
/// into Security, so those are added explicitly (an unused `-framework`
/// costs nothing). The rlib name (`std-*.rlib` / `libstd-*.rlib`) and the
/// shared-object suffix are resolved by the target platform, never the
/// host.
/// System libraries the precompiled C runtime archive (`libzz_rt.a`) may
/// need at link time, independent of whether the Rust native staticlib is
/// linked. Added unconditionally on every AOT link so pthread/dl
/// resolution is available even for int-only programs that skip
/// `libzz_native_rt.a`.
pub fn sys_link_libs(os: TargetOs, windows_abi: Option<WindowsAbi>) -> &'static [&'static str] {
    match (os, windows_abi) {
        (TargetOs::Linux, _) => &["-lpthread", "-ldl", "-lm"],
        (TargetOs::Macos, _) => &[
            "-lpthread",
            "-ldl",
            "-lm",
            "-framework",
            "CoreFoundation",
            "-framework",
            "IOKit",
            "-framework",
            "Security",
        ],
        // FreeBSD / OpenBSD / NetBSD / DragonFly: no libdl.
        (TargetOs::Other, _) => &["-lpthread", "-lm"],
        // Windows: handled by `sys_link_libs_windows(abi)`; the C runtime
        // archive itself needs no extra Unix-style libs.
        (TargetOs::Windows, _) => &[],
    }
}

/// System libraries for Windows native FFI links, split by ABI.
///
/// MSVC: Rust std objects reference the MSVC CRT and Win32 import libs.
/// GNU: MinGW import libs only — no MSVC CRT archives (`libcmt`, `ucrt`,
/// etc.), which would be meaningless with a GNU toolchain.
///
/// `-l<name>` (not bare `<name>.lib`): bare file names only resolve when
/// the MSVC `LIB` directory happens to be in the environment, so a
/// clang/GNU-ABI link on Windows failed with "no such file or directory:
/// 'kernel32.lib'". clang maps `-l` to the right import library for both
/// the MSVC and the GNU driver.
pub fn sys_link_libs_windows(abi: WindowsAbi) -> &'static [&'static str] {
    match abi {
        WindowsAbi::Msvc => &[
            // Import libraries Rust's std needs on Windows MSVC. Linking
            // `std.rlib` (required for float formatting and any
            // `zz_native_rt` native) pulls in std objects that reference
            // the Windows API surface plus the MSVC CRT.
            // kernel32/user32/advapi32/ws2_32/crypt32 are the pre-existing
            // set; the rest mirror rustc's default windows-msvc link libs.
            // Order does not matter for lld-link.
            "-lkernel32",
            "-luser32",
            "-ladvapi32",
            "-lws2_32",
            "-lcrypt32",
            "-lbcrypt",
            "-lntdll",
            "-luserenv",
            "-lshell32",
            "-lole32",
            "-loleaut32",
            "-luuid",
            "-lversion",
            "-lshlwapi",
            // MSVC CRT static archives that Rust std object files reference
            // (memset, memcmp, __security_cookie, ...) when linked with
            // clang.
            "-lmsvcrt",
            "-llegacy_stdio_definitions",
            "-llibcmt",
            "-llibvcruntime",
            "-loldnames",
            "-lucrt",
        ],
        WindowsAbi::Gnu => &[
            // MinGW import libraries for the Win32 API surface Rust std
            // objects reference. No MSVC CRT archives — the GNU runtime
            // provides its own CRT.
            "-lkernel32",
            "-luser32",
            "-ladvapi32",
            "-lws2_32",
            "-lcrypt32",
            "-lbcrypt",
            "-lntdll",
            "-luserenv",
            "-lshell32",
            "-lole32",
            "-loleaut32",
            "-luuid",
            "-lversion",
            "-lshlwapi",
            "-lmingw32",
            "-lmingwex",
        ],
    }
}

/// `rustc`'s platform library directory (home of `libstd-*.rlib`).
/// With `target`, the target's libdir (`--target <triple>`); otherwise
/// the host's. Cross builds needing the native runtime must have the
/// target's std installed (`rustup target add <triple>`).
fn rustc_libdir_for_target(target: Option<&str>) -> Result<PathBuf, FfiError> {
    let mut cmd = Command::new("rustc");
    cmd.arg("--print").arg("target-libdir");
    if let Some(t) = target {
        cmd.arg("--target").arg(t);
    }
    let out = cmd
        .output()
        .map_err(|e| FfiError(format!("cannot run rustc: {e}")))?;
    if !out.status.success() {
        return Err(FfiError("rustc --print target-libdir failed".into()));
    }
    Ok(PathBuf::from(
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
    ))
}

/// Exact `libstd` static archive file name in `libdir`
/// (`libstd-<hash>.rlib` on Unix/GNU, `std-<hash>.rlib` on MSVC). The
/// rlib links directly through `cc` like a normal archive (verified:
/// `clang main.c libstd-<hash>.rlib` yields no `libstd` NEEDED entry), so
/// AOT binaries carry no libstd dependency and no RUNPATH.
fn find_std_rlib(libdir: &std::path::Path) -> Result<String, FfiError> {
    let entries =
        std::fs::read_dir(libdir).map_err(|e| FfiError(format!("cannot read {libdir:?}: {e}")))?;
    let mut found: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| is_std_rlib_name(n))
        .collect();
    found.sort();
    found.pop().ok_or_else(|| {
        FfiError(format!(
            "no std-*.rlib in {} (rustc libdir); native FFI link needs the static libstd",
            libdir.display()
        ))
    })
}

/// All of rustc's standard-library rlibs in `libdir` (std, alloc, core,
/// panic_unwind, unicode_*, hashbrown, cfg_if, compiler_builtins, ...).
///
/// rustc links all of these for a program that uses std; linking only
/// `libstd-*.rlib` leaves its undefined symbols (`__rust_alloc`,
/// `core::panicking`, `alloc::*`, ...) unresolved on Windows, where the
/// `zz_native_rt.lib` staticlib does not bake them in.
///
/// Excluded: `librustc_std_workspace_std` (dupes libstd), `libtest` (defines
/// `main`), `libpanic_abort` (dupes libpanic_unwind), `libproc_macro` and
/// `libprofiler_builtins` (not needed by a std program).
fn rust_std_rlibs(rustc_dir: &Path) -> Result<Vec<String>, FfiError> {
    let excluded = [
        "rustc_std_workspace_std",
        "libtest",
        "libpanic_abort",
        "libproc_macro",
        "libprofiler_builtins",
    ];
    let entries = std::fs::read_dir(rustc_dir)
        .map_err(|e| FfiError(format!("cannot read {rustc_dir:?}: {e}")))?;
    let mut rlibs: Vec<_> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "rlib"))
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            !excluded.iter().any(|x| name.contains(x))
        })
        .map(|p| p.display().to_string())
        .collect();
    rlibs.sort();
    Ok(rlibs)
}

/// Exact `libstd` shared-object file name in `libdir` (`-l:` needs the full
/// name because rustc hashes it: `libstd-<hash>.so`).
/// Fallback for pre-#303 toolchains that shipped only the shared object.
fn find_libstd(libdir: &std::path::Path, os: TargetOs) -> Result<String, FfiError> {
    let suffix = match os {
        TargetOs::Macos => ".dylib",
        TargetOs::Windows => ".dll",
        _ => ".so",
    };
    let entries =
        std::fs::read_dir(libdir).map_err(|e| FfiError(format!("cannot read {libdir:?}: {e}")))?;
    let mut found: Vec<String> = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| (n.starts_with("libstd-") || n.starts_with("std-")) && n.ends_with(suffix))
        .collect();
    found.sort();
    found.pop().ok_or_else(|| {
        FfiError(format!(
            "no std-*{suffix} in {} (rustc libdir); native FFI link needs the shared libstd",
            libdir.display()
        ))
    })
}

/// Extra `cc` flags to link the native runtime: the static library, the
/// static libstd archive (no NEEDED entry, no RUNPATH — #303), and
/// thread/dl helpers.
///
/// Returned flags are appended after the program object on the `cc` command
/// line. Windows targets get the archive by absolute path plus MSVC import
/// libraries (the driver is GNU-flavoured `clang`/`zig cc`, not clang-cl).
///
/// `features` is the sorted, deduplicated set of `zz_native_rt` Cargo
/// features used to build the archive (passed through to `resolve_staticlib`).
pub fn link_args(
    provider: ClangProvider,
    target: Option<&str>,
    release: bool,
    features: &[String],
) -> Result<(Vec<String>, PathBuf), FfiError> {
    link_args_for_target(provider, target, release, features)
}

/// [`link_args`] scoped to a `--target=<triple>` cross triple: the
/// target's std rlib is used so cross builds never mix host objects in.
pub fn link_args_for_target(
    provider: ClangProvider,
    target: Option<&str>,
    release: bool,
    features: &[String],
) -> Result<(Vec<String>, PathBuf), FfiError> {
    let (lib, _source) = resolve_staticlib(provider, target, release, features)?;
    let libdir = lib
        .parent()
        .map(|p| p.to_path_buf())
        .ok_or_else(|| FfiError(format!("static library has no parent: {}", lib.display())))?;

    // Target-aware platform detection: use the --target triple when
    // provided, otherwise fall back to the host. This matters for
    // cross-compilation (e.g. building Windows targets from Linux).
    let os = target_os(target);
    let abi = windows_abi_for(provider, target);

    // Windows/MSVC linking. The compiler driver is the GNU-flavoured
    // `clang` (or `zig cc`), not clang-cl: only `-L`/`-l` are translated to
    // `/LIBPATH:`/`foo.lib`. Passing `/LIBPATH:` or a bare relative
    // `foo.lib` makes the driver treat them as input files
    // (`error: no such file`), so the archive goes in by absolute path.
    if os == TargetOs::Windows {
        // `zz_native_rt.lib` (the `staticlib` crate-type) provides
        // `zz_float_format_raw`; rustc's std/alloc/core rlibs provide
        // everything else the std objects reference
        // (`__rust_alloc`, `alloc::*`, `core::panicking`, ...). Linking only
        // `libstd-*.rlib` leaves those undefined on Windows, so link the full
        // rustc rlib set, plus the CRT/Win32 import libs the std objects
        // reference externally (memset, HeapAlloc, __security_cookie, ...).
        let mut base = vec![libdir
            .join(lib_file_name_for(os, abi))
            .display()
            .to_string()];
        base.extend(
            sys_link_libs_windows(abi.unwrap_or(WindowsAbi::Msvc))
                .iter()
                .map(|s| s.to_string()),
        );
        // Prefer shipped per-ABI rlibs (release zip: lib/rust-msvc/ or
        // lib/rust-gnu/ next to the archive) so installs never need rustc.
        // Fall back to the rustc target libdir (dev checkout with rustc),
        // then to a flat lib/ layout for backwards compatibility.
        if let Some(subdir) = shipped_rlib_subdir(provider, target) {
            let shipped_dir = libdir.join(subdir);
            if let Ok(rlibs) = rust_std_rlibs(&shipped_dir) {
                base.extend(rlibs);
                return Ok((base, lib));
            }
        }
        if let Ok(rustc_dir) = rustc_libdir_for_target(target) {
            if let Ok(rlibs) = rust_std_rlibs(&rustc_dir) {
                base.extend(rlibs);
                return Ok((base, lib));
            }
        }
        // Flat lib/ layout (pre-3.2 releases, or rustc libdir copied in).
        if let Ok(rlibs) = rust_std_rlibs(&libdir) {
            base.extend(rlibs);
            return Ok((base, lib));
        }
        return Err(FfiError(format!(
            "no std-*.rlib for Windows ABI {:?}; native FFI link needs the static libstd",
            abi.unwrap_or(WindowsAbi::Msvc)
        )));
    }

    // Unix/macOS linking: -L and -l flags.
    // Base flags shared by every branch: the archive search path, the
    // native runtime itself, then the platform system libs
    // (`-ldl` omitted on the BSDs — `dlopen` lives in libc there).
    let mut base = vec![
        format!("-L{}", libdir.display()),
        "-lzz_native_rt".to_string(),
    ];
    base.extend(sys_link_libs(os, abi).iter().map(|s| s.to_string()));
    // Release installs ship the static libstd next to the archive: link
    // it by absolute path — no rustc, no RUNPATH, no sidecar. The `ldd`
    // output shows no `libstd` line (glibc/libm dynamic is fine).
    if let Some(shipped) = find_shipped_std_rlib(&libdir) {
        let mut flags = base.clone();
        flags.insert(2, libdir.join(&shipped).display().to_string());
        return Ok((flags, lib));
    }
    if let Ok(rustc_dir) = rustc_libdir_for_target(target) {
        if let Ok(rlib) = find_std_rlib(&rustc_dir) {
            let mut flags = base.clone();
            flags.insert(2, rustc_dir.join(&rlib).display().to_string());
            return Ok((flags, lib));
        }
    }
    // Fallback: pre-#303 layout with only the shared object (old release
    // zips, or a toolchain without rlibs). Native-only like the static
    // shipped path above — cross builds error loudly on the target
    // sysroot instead of mixing host objects.
    if let Some(shipped) = find_shipped_libstd(&libdir, os) {
        let mut flags = base.clone();
        flags.insert(2, format!("-L{}", libdir.display()));
        flags.insert(3, format!("-l:{shipped}"));
        return Ok((flags, lib));
    }
    let rustc_dir = rustc_libdir_for_target(target).map_err(|e| {
        FfiError(format!(
            "{e}{}",
            target
                .map(|t| format!(" (`rustup target add {t}` for --target {t})"))
                .unwrap_or_default()
        ))
    })?;
    // Static rlib preferred; shared object only as a last resort.
    if let Ok(rlib) = find_std_rlib(&rustc_dir) {
        let mut flags = base.clone();
        flags.insert(2, rustc_dir.join(&rlib).display().to_string());
        return Ok((flags, lib));
    }
    if let Ok(libstd) = find_libstd(&rustc_dir, os) {
        let mut flags = base;
        flags.insert(2, format!("-L{}", rustc_dir.display()));
        flags.insert(3, format!("-l:{libstd}"));
        flags.insert(4, format!("-Wl,-rpath,{}", rustc_dir.display()));
        return Ok((flags, lib));
    }
    Err(FfiError(format!(
        "no libstd-*.rlib in {} (rustc libdir); native FFI link needs the static libstd{}",
        rustc_dir.display(),
        target
            .map(|t| format!(" for --target {t} (`rustup target add {t}`)"))
            .unwrap_or_default()
    )))
}

/// Copy shipped shared libs next to the output binary and return the
/// loader path flag. Static links (#303 default) stage nothing — there
/// is no shared object to sidecar. Only the legacy shared-libstd
/// fallback produces a sidecar; dev checkouts keep the rustc rpath from
/// [`link_args`] in that fallback.
///
/// Target-aware: a cross build stages the *target's* sidecar and emits
/// the target's loader flag (`@loader_path` on macOS, `$ORIGIN` on
/// Linux/BSD, nothing on Windows — the exe directory is searched first).
pub fn stage_shared_libs(
    lib_path: &std::path::Path,
    out_bin: &std::path::Path,
    target: Option<&str>,
) -> Result<Vec<String>, FfiError> {
    let os = target_os(target);
    let Some(libdir) = lib_path.parent() else {
        return Ok(vec![]);
    };
    let Some(shipped) = find_shipped_libstd(libdir, os) else {
        return Ok(vec![]);
    };
    let Some(out_dir) = out_bin.parent() else {
        return Ok(vec![]);
    };
    let dest = out_dir.join(&shipped);
    let copy = match (
        std::fs::metadata(libdir.join(&shipped)),
        std::fs::metadata(&dest),
    ) {
        (Ok(src), Ok(dst)) => src.len() != dst.len(),
        _ => true,
    };
    if copy {
        std::fs::copy(libdir.join(&shipped), &dest)
            .map_err(|e| FfiError(format!("cannot stage {}: {e}", dest.display())))?;
    }
    match os {
        // Windows searches the exe directory for DLLs — no rpath needed.
        TargetOs::Windows => Ok(vec![]),
        // `$ORIGIN` (Linux/BSD) / `@loader_path` (macOS): the binary finds
        // its sidecar wherever the user puts the pair. No LD_LIBRARY_PATH,
        // no absolute toolchain paths.
        TargetOs::Macos => Ok(vec!["-Wl,-rpath,@loader_path".to_string()]),
        TargetOs::Linux | TargetOs::Other => Ok(vec!["-Wl,-rpath,$ORIGIN".to_string()]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prelude_empty_without_ffi_natives() {
        let natives: HashSet<String> = ["println".to_string(), "std.time.now_ms".to_string()]
            .into_iter()
            .collect();
        assert!(!needs_native_rt(&natives, &HashSet::new()));
        assert_eq!(ffi_prelude(&natives), "");
        // Unknown future names without a registry entry stay embedded-only.
        assert_eq!(ffi_impl("std.quic.connect"), None);
    }

    #[test]
    fn prelude_declares_used_ffi_symbols() {
        let natives: HashSet<String> = [
            "std.regexp.compile".to_string(),
            "regexp.is_match".to_string(),
        ]
        .into_iter()
        .collect();
        assert!(needs_native_rt(&natives, &HashSet::new()));
        let pre = ffi_prelude(&natives);
        assert!(pre.contains("zz_rt_handle_alloc"));
        assert!(pre.contains("zz_value zz_regexp_compile(zz_value pat, int *err);"));
        assert!(pre.contains("zz_value zz_regexp_is_match(zz_value re, zz_value s, int *err);"));
        assert!(!pre.contains("zz_regexp_find"));
    }

    #[test]
    fn bundled_libdir_detection() {
        let base = std::env::temp_dir().join(format!(
            "zz-ffi-bundled-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let libdir = base.join("lib");
        std::fs::create_dir_all(&libdir).expect("mkdir");
        // Empty dir: no shipped libstd of either kind.
        assert_eq!(find_shipped_std_rlib(&libdir), None);
        let host_os = target_os(None);
        assert_eq!(find_shipped_libstd(&libdir, host_os), None);
        // Archive alone: still no shared objects.
        std::fs::write(libdir.join(lib_file_name()), b"fake-archive").expect("write");
        assert_eq!(find_shipped_std_rlib(&libdir), None);
        assert_eq!(find_shipped_libstd(&libdir, host_os), None);
        // Shipped static rlib detected, newest wins (#303 default).
        std::fs::write(libdir.join("libstd-aaa.rlib"), b"old").expect("write");
        std::fs::write(libdir.join("libstd-zzz.rlib"), b"new").expect("write");
        assert_eq!(
            find_shipped_std_rlib(&libdir),
            Some("libstd-zzz.rlib".to_string())
        );
        // MSVC ships `std-<hash>.rlib` (no `lib` prefix) — must be found too.
        std::fs::write(libdir.join("std-mmm.rlib"), b"msvc").expect("write");
        assert_eq!(
            find_shipped_std_rlib(&libdir),
            Some("std-mmm.rlib".to_string())
        );
        std::fs::remove_file(libdir.join("std-mmm.rlib")).ok();
        // Legacy shared object still detected as a fallback.
        let (prefix, suffix) = match host_os {
            TargetOs::Macos => ("libstd-", ".dylib"),
            TargetOs::Windows => ("std-", ".dll"),
            _ => ("libstd-", ".so"),
        };
        std::fs::write(libdir.join(format!("{prefix}aaa{suffix}")), b"old").expect("write");
        std::fs::write(libdir.join(format!("{prefix}zzz{suffix}")), b"new").expect("write");
        assert_eq!(
            find_shipped_libstd(&libdir, host_os),
            Some(format!("{prefix}zzz{suffix}"))
        );
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn std_rlib_names_cover_msvc_and_gnu() {
        assert!(is_std_rlib_name("libstd-1a2b.rlib"));
        assert!(is_std_rlib_name("std-1a2b.rlib"));
        assert!(!is_std_rlib_name("libstd-1a2b.rlib.bak"));
        assert!(!is_std_rlib_name("std-1a2b.dll"));
        assert!(!is_std_rlib_name("other.rlib"));
    }

    #[test]
    fn target_os_classifies_triples() {
        assert_eq!(target_os(Some("x86_64-pc-windows-msvc")), TargetOs::Windows);
        assert_eq!(
            target_os(Some("aarch64-pc-windows-msvc")),
            TargetOs::Windows
        );
        assert_eq!(target_os(Some("aarch64-apple-darwin")), TargetOs::Macos);
        assert_eq!(target_os(Some("x86_64-unknown-linux-gnu")), TargetOs::Linux);
        assert_eq!(target_os(Some("x86_64-unknown-freebsd")), TargetOs::Other);
    }

    #[test]
    fn force_undef_symbol_underscores_on_darwin() {
        // `ld -u` takes the linker symbol: Mach-O prefixes C names with `_`.
        assert_eq!(
            force_undef_symbol("zz_float_format_raw", Some("aarch64-apple-darwin")),
            "_zz_float_format_raw"
        );
        assert_eq!(
            force_undef_symbol("zz_float_format_raw", Some("x86_64-unknown-linux-gnu")),
            "zz_float_format_raw"
        );
        assert_eq!(
            force_undef_symbol("zz_float_format_raw", Some("x86_64-pc-windows-msvc")),
            "zz_float_format_raw"
        );
    }

    #[test]
    fn static_link_prefers_rlib_without_rpath() {
        // The #303 contract: static libstd, no `-l:`, no RUNPATH.
        let (args, _lib) = link_args(ClangProvider::Clang, None, false, &[]).expect("link_args");
        let joined = args.join(" ");
        assert!(
            joined.contains(".rlib"),
            "static link must pass the rlib path: {joined}"
        );
        assert!(
            !joined.contains("-l:"),
            "static link must not use -l:libstd.so: {joined}"
        );
        assert!(
            !args.iter().any(|a| a.contains("-rpath")),
            "static link must emit no rpath: {joined}"
        );
    }

    #[test]
    fn stage_shared_libs_sidecars() {
        let base = std::env::temp_dir().join(format!(
            "zz-ffi-stage-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let libdir = base.join("lib");
        let outdir = base.join("out");
        std::fs::create_dir_all(&libdir).expect("mkdir");
        std::fs::create_dir_all(&outdir).expect("mkdir");
        std::fs::write(libdir.join(lib_file_name()), b"fake-archive").expect("write");
        let host_os = target_os(None);
        let (prefix, suffix) = match host_os {
            TargetOs::Macos => ("libstd-", ".dylib"),
            TargetOs::Windows => ("std-", ".dll"),
            _ => ("libstd-", ".so"),
        };
        let so = format!("{prefix}zzz{suffix}");
        std::fs::write(libdir.join(&so), b"fake-so").expect("write");
        let out_bin = outdir.join("prog");
        let flags =
            stage_shared_libs(&libdir.join(lib_file_name()), &out_bin, None).expect("stage");
        assert!(outdir.join(&so).is_file(), "sidecar copied");
        match host_os {
            TargetOs::Macos => {
                assert_eq!(flags, vec!["-Wl,-rpath,@loader_path".to_string()])
            }
            TargetOs::Windows => assert!(flags.is_empty(), "no rpath on Windows: {flags:?}"),
            _ => assert_eq!(flags, vec!["-Wl,-rpath,$ORIGIN".to_string()]),
        }
        // No shipped objects: empty flags, nothing copied.
        std::fs::remove_file(libdir.join(&so)).ok();
        std::fs::remove_file(outdir.join(&so)).ok();
        let flags =
            stage_shared_libs(&libdir.join(lib_file_name()), &out_bin, None).expect("stage");
        assert!(flags.is_empty());
        assert!(!outdir.join(&so).is_file());
        // Cross-target: a Windows target stages a `.dll` and emits no rpath,
        // regardless of the host.
        std::fs::write(libdir.join("std-cross.dll"), b"fake-dll").expect("write");
        let flags = stage_shared_libs(
            &libdir.join(lib_file_name()),
            &out_bin,
            Some("x86_64-pc-windows-msvc"),
        )
        .expect("stage");
        assert!(flags.is_empty(), "Windows cross build needs no rpath");
        assert!(outdir.join("std-cross.dll").is_file());
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn system_lib_needs_follow_reachability() {
        let set =
            |names: &[&str]| -> HashSet<String> { names.iter().map(|s| s.to_string()).collect() };
        // Plain programs need neither system lib.
        let plain = set(&["println", "std.time.now_ms"]);
        assert!(!needs_curl_link(&plain));
        assert!(!needs_sqlite_link(&plain));
        // Outbound client needs curl only (bare + std spellings).
        for n in ["http.fetch", "std.http.fetch", "http.get", "std.http.post"] {
            let s = set(&[n]);
            assert!(needs_curl_link(&s), "{n} must need curl");
            assert!(!needs_sqlite_link(&s), "{n} must not need sqlite");
        }
        // Queries need sqlite only (all handle spellings + transaction).
        for n in [
            "sqlz.open",
            "std.sqlz.open",
            "pg.query",
            "std.sqlz.postgres.connect",
        ] {
            let s = set(&[n]);
            assert!(needs_sqlite_link(&s), "{n} must need sqlite");
            assert!(!needs_curl_link(&s), "{n} must not need curl");
        }
        // Server-only HTTP surface needs neither (plain epoll + libc).
        let server = set(&["http.server", "std.http.listen", "http.route_get"]);
        assert!(!needs_curl_link(&server));
        assert!(!needs_sqlite_link(&server));
    }

    #[test]
    fn header_declares_handle_primitives() {
        for sym in [
            "zz_rt_version",
            "zz_rt_handle_alloc",
            "zz_rt_handle_drop",
            "zz_rt_handle_live",
            "zz_rt_handle_tag_eq",
        ] {
            assert!(FFI_H.contains(sym), "FFI_H missing {sym}");
        }
        assert_eq!(FFI_VERSION, zz_native_rt::FFI_VERSION);
    }

    /// `strip_debug_symbols` shrinks a debug-laden archive and fails
    /// gracefully on non-archives. This is the link-time OOM guard for
    /// small boxes: the release `libzz_native_rt.a` carries ~200M with
    /// DWARF (workspace profile keeps debuginfo) and every downstream
    /// `-O3 -flto=thin` link pages it in.
    #[test]
    #[cfg(not(windows))]
    fn strip_debug_symbols_shrinks_debug_archive() {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let tmp = std::env::temp_dir().join(format!(
            "zz-strip-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let cleanup = || {
            std::fs::remove_dir_all(&tmp).ok();
        };
        let src = tmp.join("tiny.c");
        std::fs::write(&src, "int zz_strip_probe_fn(void){return 41;}\n").unwrap();
        // No C toolchain here (minimal images): skip, don't fail —
        // the helper itself degrades gracefully by contract.
        // ABI-aware object/archive extensions: MSVC → .obj/.lib, GNU → .o/.a.
        let use_lib = cfg!(windows);
        let obj_ext = if use_lib { "obj" } else { "o" };
        let arch_ext = if use_lib { "lib" } else { "a" };
        let obj_path = tmp.join(format!("tiny.{obj_ext}"));
        let arch_path = tmp.join(format!("tiny.{arch_ext}"));
        let cc = std::process::Command::new("cc")
            .arg("-g")
            .arg("-c")
            .arg(&src)
            .arg("-o")
            .arg(&obj_path)
            .output();
        let Ok(cc) = cc else {
            cleanup();
            return;
        };
        if !cc.status.success() {
            cleanup();
            return;
        }
        // Create the archive with the platform-appropriate archiver.
        let archived = if use_lib {
            let mut last_err: Option<std::io::Error> = None;
            let mut ok = false;
            for archiver in ["lib.exe", "llvm-lib.exe", "llvm-lib"] {
                match std::process::Command::new(archiver)
                    .arg(format!("/out:{}", arch_path.display()))
                    .arg(&obj_path)
                    .status()
                {
                    Ok(status) if status.success() => {
                        ok = true;
                        break;
                    }
                    Ok(_) => break, // real failure, don't fall back
                    Err(e) => last_err = Some(e),
                }
            }
            if !ok {
                eprintln!("warning: no MSVC archiver found (tried lib.exe, llvm-lib.exe, llvm-lib: {last_err:?})");
            }
            ok
        } else {
            let archivers: Vec<&str> = vec!["llvm-ar", "ar"];
            let mut last_err: Option<std::io::Error> = None;
            let mut ok = false;
            for archiver in &archivers {
                match std::process::Command::new(*archiver)
                    .arg("rcs")
                    .arg(&arch_path)
                    .arg(&obj_path)
                    .status()
                {
                    Ok(status) if status.success() => {
                        ok = true;
                        break;
                    }
                    Ok(_) => break,
                    Err(e) => last_err = Some(e),
                }
            }
            if !ok {
                eprintln!("warning: no GNU archiver found (tried llvm-ar, ar: {last_err:?})");
            }
            ok
        };
        if !archived {
            cleanup();
            return;
        }
        let arch = arch_path;
        let before = std::fs::metadata(&arch).unwrap().len();
        assert!(
            strip_debug_symbols(&arch),
            "expected the debug archive to shrink"
        );
        let after = std::fs::metadata(&arch).unwrap().len();
        assert!(
            after < before,
            "stripped archive ({after}) not smaller than debug one ({before})"
        );
        // Non-archives fail gracefully (false, no panic, no rewrite):
        // link inputs stay usable, downstream links just stay heavy.
        assert!(!strip_debug_symbols(&src));
        // Snapshot publishing (#548): the linker gets a stripped private
        // copy under a content-keyed name, the cargo archive is never
        // mutated, and a second call reuses the published snapshot.
        let tiny2 = tmp.join(format!("tiny2.{arch_ext}"));
        let ar2_ok = if use_lib {
            let mut last_err: Option<std::io::Error> = None;
            let mut ok = false;
            for archiver in ["lib.exe", "llvm-lib.exe", "llvm-lib"] {
                match std::process::Command::new(archiver)
                    .arg(format!("/out:{}", tiny2.display()))
                    .arg(&obj_path)
                    .status()
                {
                    Ok(status) if status.success() => {
                        ok = true;
                        break;
                    }
                    Ok(_) => break,
                    Err(e) => last_err = Some(e),
                }
            }
            if !ok {
                eprintln!("warning: no MSVC archiver found for tiny2 (tried lib.exe, llvm-lib.exe, llvm-lib: {last_err:?})");
            }
            ok
        } else {
            let archivers: Vec<&str> = vec!["llvm-ar", "ar"];
            let mut last_err: Option<std::io::Error> = None;
            let mut ok = false;
            for archiver in &archivers {
                match std::process::Command::new(*archiver)
                    .arg("rcs")
                    .arg(&tiny2)
                    .arg(&obj_path)
                    .status()
                {
                    Ok(status) if status.success() => {
                        ok = true;
                        break;
                    }
                    Ok(_) => break,
                    Err(e) => last_err = Some(e),
                }
            }
            if !ok {
                eprintln!(
                    "warning: no GNU archiver found for tiny2 (tried llvm-ar, ar: {last_err:?})"
                );
            }
            ok
        };
        assert!(ar2_ok);
        let src_len = std::fs::metadata(&tiny2).unwrap().len();
        let snapshot = snapshot_staticlib(&tiny2, true).expect("snapshot");
        assert_ne!(snapshot, tiny2);
        assert_eq!(
            std::fs::metadata(&tiny2).unwrap().len(),
            src_len,
            "snapshot must not mutate the cargo archive"
        );
        let snap_len = std::fs::metadata(&snapshot).unwrap().len();
        assert!(
            snap_len < src_len,
            "snapshot not stripped: {snap_len} >= {src_len}"
        );
        let snap_mtime = std::fs::metadata(&snapshot).unwrap().modified().unwrap();
        assert_eq!(
            snapshot_staticlib(&tiny2, true).expect("snapshot"),
            snapshot
        );
        assert_eq!(
            std::fs::metadata(&snapshot).unwrap().modified().unwrap(),
            snap_mtime,
            "reuse must not rewrite the snapshot"
        );
        cleanup();
    }

    /// #548, reader half: parallel snapshotting while the archive is being
    /// replaced must never yield a torn copy or the live path. Guards the
    /// retry/stability logic — a snapshot is always exactly one complete
    /// writer payload.
    #[test]
    fn snapshot_staticlib_publishes_immutable_copies() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        use std::time::Duration;
        static N: AtomicU64 = AtomicU64::new(0);
        let tmp = std::env::temp_dir().join(format!(
            "zz-snapshot-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let lib = tmp.join(lib_file_name());
        // Two distinct payloads (different lengths on purpose), both
        // written by truncate + write — how cargo replaces the archive.
        let a = vec![b'a'; 48 * 1024];
        let b: Vec<u8> = (0..32 * 1024).map(|i| (i % 251) as u8).collect();
        std::fs::write(&lib, &a).unwrap();

        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                for round in 0..2000usize {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    std::fs::write(&lib, if round % 2 == 0 { &a } else { &b }).unwrap();
                    // Leave windows where the archive is stable, so this
                    // exercises both "copy now" and "wait out the writer".
                    std::thread::sleep(Duration::from_micros(200));
                }
            });
            let readers: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| {
                        for _ in 0..25 {
                            let snap = snapshot_staticlib(&lib, false).expect("snapshot");
                            assert_ne!(snap, lib, "snapshot must never be the live archive");
                            let bytes = std::fs::read(&snap).expect("read snapshot");
                            assert!(
                                bytes == a || bytes == b,
                                "torn snapshot: {} bytes",
                                bytes.len()
                            );
                        }
                    })
                })
                .collect();
            for h in readers {
                h.join().unwrap();
            }
            stop.store(true, Ordering::Relaxed);
        });
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn native_rt_resolution_returns_archive_path() {
        // native_rt_resolution should either resolve an archive (cargo
        // checkout or bundled libdir) or fail cleanly with all strategies
        // named. On this dev checkout it resolves via the cargo target dir.
        match native_rt_resolution(ClangProvider::Clang, None, false, &[]) {
            Ok((lib, source, strategy)) => {
                assert!(
                    lib.is_file(),
                    "resolved archive must exist: {}",
                    lib.display()
                );
                assert!(matches!(
                    source,
                    RtSource::Cargo | RtSource::Cached | RtSource::Prebuilt
                ));
                assert!(!strategy.is_empty(), "strategy must be described");
            }
            Err(e) => {
                // On a checkout without a built archive, this is acceptable
                // — but the error must name every strategy tried.
                let msg = e.0;
                assert!(
                    msg.contains("ZZ_NATIVE_RT_DIR") || msg.contains("workspace root"),
                    "error must name strategies, got: {msg}"
                );
            }
        }
    }

    #[test]
    fn runtime_checkout_root_finds_workspace() {
        // From within the zz checkout, runtime_checkout_root must find the
        // workspace root (the dir containing Cargo.toml with
        // crates/zz_native_rt/Cargo.toml).
        let root = runtime_checkout_root();
        assert!(root.is_some(), "must find workspace root from CWD");
        let root = root.unwrap();
        assert!(
            root.join("Cargo.toml").is_file(),
            "root must have Cargo.toml"
        );
        assert!(
            root.join("crates")
                .join("zz_native_rt")
                .join("Cargo.toml")
                .is_file(),
            "root must contain crates/zz_native_rt"
        );
    }

    #[test]
    fn lib_file_name_platform_correct() {
        let name = lib_file_name();
        if cfg!(windows) {
            assert_eq!(name, "zz_native_rt.lib", "Windows uses .lib");
        } else {
            assert_eq!(name, "libzz_native_rt.a", "Unix/macOS uses .a");
        }
        assert!(!name.is_empty());
    }

    /// ABI-aware archive naming: MSVC and GNU Windows archives coexist with
    /// distinct names in one release zip.
    #[test]
    fn lib_file_name_for_windows_abi() {
        // MSVC keeps cargo's staticlib output name.
        assert_eq!(
            lib_file_name_for(TargetOs::Windows, Some(WindowsAbi::Msvc)),
            "zz_native_rt.lib"
        );
        // GNU gets a distinct name so both ABIs ship side by side.
        assert_eq!(
            lib_file_name_for(TargetOs::Windows, Some(WindowsAbi::Gnu)),
            "libzz_native_rt_gnu.a"
        );
        // Non-Windows is always the Unix name regardless of ABI.
        assert_eq!(
            lib_file_name_for(TargetOs::Linux, None),
            "libzz_native_rt.a"
        );
        assert_eq!(
            lib_file_name_for(TargetOs::Macos, None),
            "libzz_native_rt.a"
        );
    }

    /// System libraries split by ABI: MSVC gets the CRT static archives,
    // GNU gets MinGW import libs only.
    #[test]
    fn sys_link_libs_windows_split_by_abi() {
        let msvc = sys_link_libs_windows(WindowsAbi::Msvc);
        let gnu = sys_link_libs_windows(WindowsAbi::Gnu);
        // Both share the Win32 import libs.
        assert!(msvc.contains(&"-lkernel32"));
        assert!(gnu.contains(&"-lkernel32"));
        assert!(msvc.contains(&"-lws2_32"));
        assert!(gnu.contains(&"-lws2_32"));
        // MSVC has the CRT archives; GNU does not.
        assert!(msvc.contains(&"-llibcmt"));
        assert!(msvc.contains(&"-llibvcruntime"));
        assert!(msvc.contains(&"-lucrt"));
        assert!(!gnu.contains(&"-llibcmt"));
        assert!(!gnu.contains(&"-llibvcruntime"));
        assert!(!gnu.contains(&"-lucrt"));
        // GNU has MinGW libs; MSVC does not.
        assert!(gnu.contains(&"-lmingw32"));
        assert!(gnu.contains(&"-lmingwex"));
        assert!(!msvc.contains(&"-lmingw32"));
        assert!(!msvc.contains(&"-lmingwex"));
    }

    /// Provider→ABI mapping on Windows: Clang → MSVC, Zig → GNU.
    #[test]
    fn windows_abi_for_provider() {
        let host_windows = "x86_64-pc-windows-msvc";
        let host_linux = "x86_64-unknown-linux-gnu";

        // Clang on Windows → MSVC.
        assert_eq!(
            windows_abi_for(ClangProvider::Clang, Some(host_windows)),
            Some(WindowsAbi::Msvc)
        );
        // Zig on Windows → GNU.
        assert_eq!(
            windows_abi_for(ClangProvider::Zig, Some(host_windows)),
            Some(WindowsAbi::Gnu)
        );
        // Any defaults to MSVC on Windows.
        assert_eq!(
            windows_abi_for(ClangProvider::Any, Some(host_windows)),
            Some(WindowsAbi::Msvc)
        );
        // Non-Windows targets → None regardless of provider.
        assert_eq!(
            windows_abi_for(ClangProvider::Clang, Some(host_linux)),
            None
        );
        assert_eq!(windows_abi_for(ClangProvider::Zig, Some(host_linux)), None);
        assert_eq!(windows_abi_for(ClangProvider::Clang, None), None);
    }

    /// Throw-away workspace layout: `<dir>/Cargo.toml`, `Cargo.lock`, and a
    /// `crates/zz_native_rt` tree. Caller removes the dir.
    fn temp_workspace(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "zz-ffi-rt-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let crate_dir = dir.join("crates").join("zz_native_rt");
        std::fs::create_dir_all(crate_dir.join("src")).expect("mkdir");
        std::fs::write(dir.join("Cargo.toml"), "[workspace]\n").expect("manifest");
        std::fs::write(dir.join("Cargo.lock"), "version = 3\n").expect("lock");
        std::fs::write(
            crate_dir.join("Cargo.toml"),
            "[package]\nname = \"zz_native_rt\"\n",
        )
        .expect("crate manifest");
        std::fs::write(crate_dir.join("src").join("lib.rs"), "pub fn a() {}\n").expect("source");
        dir
    }

    #[test]
    fn native_rt_cache_key_is_content_addressed() {
        let root = temp_workspace("key");
        let key = native_rt_cache_key(&root, ClangProvider::Clang, None, true, &[])
            .expect("workspace key");
        assert_eq!(
            key,
            native_rt_cache_key(&root, ClangProvider::Clang, None, true, &[]).unwrap()
        );
        // 128-bit hex + a readable version prefix.
        assert!(key.starts_with(NATIVE_RT_CACHE_VERSION));
        assert_eq!(key.len(), NATIVE_RT_CACHE_VERSION.len() + 1 + 32);

        // Profile, source bytes, and the locked dependency graph all feed it.
        assert_ne!(
            key,
            native_rt_cache_key(&root, ClangProvider::Clang, None, false, &[]).unwrap()
        );
        std::fs::write(
            root.join("crates")
                .join("zz_native_rt")
                .join("src")
                .join("lib.rs"),
            "pub fn a() { let _ = 1; }\n",
        )
        .unwrap();
        assert_ne!(
            key,
            native_rt_cache_key(&root, ClangProvider::Clang, None, true, &[]).unwrap()
        );
        let changed = native_rt_cache_key(&root, ClangProvider::Clang, None, true, &[]).unwrap();
        std::fs::write(root.join("Cargo.lock"), "version = 4\n").unwrap();
        assert_ne!(
            changed,
            native_rt_cache_key(&root, ClangProvider::Clang, None, true, &[]).unwrap()
        );

        // A directory that is not the workspace layout is never cached.
        let plain = root.join("elsewhere");
        std::fs::create_dir_all(&plain).unwrap();
        assert_eq!(
            native_rt_cache_key(&plain, ClangProvider::Clang, None, true, &[]),
            None
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn native_rt_cache_publish_and_reuse() {
        let root = temp_workspace("publish");
        let base = root.join("cache");
        let snapshot = root.join("snapshot.a");
        let mut bytes = b"!<arch>\n".to_vec();
        bytes.resize(4096, 0x7f);
        std::fs::write(&snapshot, &bytes).unwrap();

        assert_eq!(
            cached_native_rt(&base, &root, ClangProvider::Clang, None, true, &[]),
            None
        );
        let published = publish_native_rt(
            &base,
            &root,
            ClangProvider::Clang,
            None,
            true,
            &[],
            &snapshot,
        )
        .expect("publish");
        assert!(published.starts_with(base.join("native-rt")));
        assert_eq!(std::fs::read(&published).unwrap(), bytes);
        assert_eq!(
            cached_native_rt(&base, &root, ClangProvider::Clang, None, true, &[]).as_ref(),
            Some(&published)
        );
        // Empty or non-archive snapshots are never published.
        let empty = root.join("empty.a");
        std::fs::write(&empty, b"").unwrap();
        assert_eq!(
            publish_native_rt(&base, &root, ClangProvider::Clang, None, false, &[], &empty,),
            None
        );
        let garbage = root.join("garbage.a");
        std::fs::write(&garbage, vec![0x7fu8; 4096]).unwrap();
        assert_eq!(
            publish_native_rt(
                &base,
                &root,
                ClangProvider::Clang,
                None,
                false,
                &[],
                &garbage,
            ),
            None
        );
        assert_eq!(
            cached_native_rt(&base, &root, ClangProvider::Clang, None, false, &[]),
            None
        );
        // A corrupted cache entry (right key, wrong bytes) is not linked.
        let key = native_rt_cache_key(&root, ClangProvider::Clang, None, true, &[]).unwrap();
        let abi = windows_abi_for(ClangProvider::Clang, None);
        let corrupt = base
            .join("native-rt")
            .join(key)
            .join(lib_file_name_for(target_os(None), abi));
        std::fs::write(&corrupt, b"not an archive").unwrap();
        assert_eq!(
            cached_native_rt(&base, &root, ClangProvider::Clang, None, true, &[]),
            None
        );

        // Moving the source bumps the key: the old entry is not reused.
        std::fs::write(
            root.join("crates")
                .join("zz_native_rt")
                .join("src")
                .join("lib.rs"),
            "pub fn b() {}\n",
        )
        .unwrap();
        assert_eq!(
            cached_native_rt(&base, &root, ClangProvider::Clang, None, true, &[]),
            None
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    /// Bounded growth: superseded archives are deleted only after the grace
    /// window, so a build that resolved a key moments ago still links.
    #[cfg(unix)]
    #[test]
    fn native_rt_cache_prunes_old_entries() {
        let root = temp_workspace("prune");
        let rt = root.join("cache").join("native-rt");
        for i in 0..5 {
            let dir = rt.join(format!("k{i}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("lib.a"), b"x").unwrap();
        }
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(48 * 3600);
        for i in 0..4 {
            let dir = rt.join(format!("k{i}"));
            std::fs::File::open(&dir)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }

        prune_native_rt_cache(&rt, "k4");

        let mut left: Vec<String> = std::fs::read_dir(&rt)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left.len(), 3, "newest 3 kept: {left:?}");
        assert!(rt.join("k4").exists(), "just-published entry survives");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn needs_native_runtime_link_matches_inline_gate() {
        // Matrix over (native_rt, float_link): helper must equal the
        // historical inline `opts.native_rt || opts.float_link` so the
        // refactor is behavior-identical at every combination.
        let matrix = [
            (false, false, false),
            (false, true, true),
            (true, false, true),
            (true, true, true),
        ];
        for (native_rt, float_link, expected) in matrix {
            let opts = BuildOptions {
                native_rt,
                float_link,
                ..BuildOptions::dev()
            };
            assert_eq!(
                needs_native_runtime_link(&opts),
                expected,
                "native_rt={native_rt} float_link={float_link}"
            );
            assert_eq!(
                needs_native_runtime_link(&opts),
                opts.native_rt || opts.float_link,
                "helper must equal the inline gate"
            );
        }
        // pg_link does not affect the helper: only native_rt / float_link do.
        let mut pg_only = BuildOptions::dev();
        pg_only.pg_link = true;
        assert!(!needs_native_runtime_link(&pg_only));
    }
}
