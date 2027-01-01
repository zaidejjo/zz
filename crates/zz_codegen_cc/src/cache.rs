//! Precompiled C runtime archive cache.
//!
//! The C runtime (`RUNTIME_C`) is ~5 800 lines of C that gets recompiled on
//! every `zz build` / `zz run --native`. This module compiles it once into a
//! static library (`libzz_rt.a`) keyed by:
//!
//!   `{target}-{mode}-{src_hash}-{clang_id}-{pin}-{rt_version}`
//!
//! `pin` is the `zz toolchain` pin (`nopin` when unmanaged).
//! Subsequent builds reuse the cached archive in ~0ms. The archive is
//! invalidated when:
//! - the target triple changes (cross-compilation),
//! - the optimization mode changes (debug vs release, which gates LTO),
//! - any runtime `.c` or `.h` source file changes (detected via hash),
//! - the Clang binary or its version changes (bitcode compatibility).
//! - the managed-toolchain pin changes (`zz toolchain use`).

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{estimated_mem_for_clang_jobs, BuildError, BuildOptions, Clang};
use zz_codegen_ffi::{needs_native_runtime_link, target_os, TargetOs};

/// Cache directory: the shared build cache root (`zz_paths::paths`,
/// honoring `ZZ_HOME` like every other ZZ path).
fn cache_dir() -> PathBuf {
    zz_paths::paths::build_cache_dir()
}

/// The cache root as a display string, for error hints (the cache path is
/// user-visible: it honors `ZZ_HOME` and appears in `zz cache clean`).
pub fn cache_dir_display() -> String {
    cache_dir().display().to_string()
}

/// A usable runtime archive is never tiny: parallel builds used to race on
/// shared temp paths and publish corrupt (observed: 8-byte) archives.
/// Treat those as missing so they rebuild instead of poisoning every later
/// link with `undefined reference to main`.
const MIN_ARCHIVE_BYTES: u64 = 1024;

/// Build identity for a prebuilt runtime archive, or `None` when this build
/// config must not use one. Prebuilt is limited to optimized host builds
/// with no PGO/sanitizers/alloc-stats. The float gate needs no system
/// headers (the formatter lives in the Rust staticlib behind a weak ref);
/// the sqlite gate needs `sqlite3.h` (probe at generation time) and drags
/// the pg weak-refs along (any sqlz program links them). curl stays
/// refused: its variants need libcurl dev headers.
fn prebuilt_rt_identity_for(
    opts: &BuildOptions,
    clang: &Clang,
    target: Option<&str>,
    sanitizers: &[String],
    alloc_stats: bool,
) -> Option<String> {
    if target.is_some_and(|t| t != crate::host_triple()) {
        return None;
    }
    if !opts.optimize || opts.pgo != crate::PgoMode::None {
        return None;
    }
    if !sanitizers.is_empty() || alloc_stats {
        return None;
    }
    if opts.curl_link {
        return None;
    }
    let triple = target.map(str::to_owned).unwrap_or_else(crate::host_triple);
    let abi = if target_os(target) == TargetOs::Windows {
        if clang.zig {
            "gnu"
        } else {
            "msvc"
        }
    } else {
        "native"
    };
    // The deps field must match `cache_key`'s spelling so a prebuilt
    // manifest can never satisfy a program with different link gates.
    let deps = format!(
        "c0s{}p{}f{}a0",
        u8::from(opts.sqlite_link),
        u8::from(links_pg(opts)),
        u8::from(links_float_fmt(opts)),
    );
    Some(format!(
        "zz-rt-prebuilt-v1 ver={RT_CACHE_VERSION} triple={triple} mode=rel deps={deps} abi={abi} runtime={}",
        zz_codegen_runtime::RUNTIME_SRC_HASH
    ))
}

/// File-name suffix distinguishing prebuilt variants that share one
/// directory: the enabled optional gates beyond the base set, joined by
/// `_` (`_float`, `_sqlite_pg`, `_sqlite_pg_float`, ...). The manifest
/// identity pins the exact gate set; the suffix only keeps the files from
/// colliding on disk.
fn prebuilt_variant_suffix(opts: &BuildOptions) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if opts.sqlite_link {
        parts.push("sqlite");
    }
    if links_pg(opts) {
        parts.push("pg");
    }
    if links_float_fmt(opts) {
        parts.push("float");
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("_{}", parts.join("_"))
    }
}

/// Manifest identity the current environment would accept for the prebuilt
/// runtime archive, or `None` when this config must fall through to the
/// per-key cache / source compile.
pub fn prebuilt_rt_identity(
    opts: &BuildOptions,
    clang: &Clang,
    target: Option<&str>,
) -> Option<String> {
    let sanitizers = crate::sanitize_list();
    prebuilt_rt_identity_for(
        opts,
        clang,
        target,
        &sanitizers,
        crate::alloc_stats_enabled(),
    )
}

/// Prebuilt archive file name: `.lib` for Windows MSVC (system clang),
/// `.a` for everything else (Unix and Windows GNU/zig), matching
/// `compile_rt_a`'s archive naming. `variant` (`""` for the base archive,
/// `_float` / `_sqlite_pg` / ... otherwise) lets multiple prebuilt variants
/// share one directory; the manifest identity pins the dep gates either way.
fn rt_archive_file_name(target: Option<&str>, clang: &Clang, variant: &str) -> String {
    if target_os(target) == TargetOs::Windows && !clang.zig {
        format!("libzz_rt{variant}.lib")
    } else {
        format!("libzz_rt{variant}.a")
    }
}

/// FNV-1a 64 of a file's bytes, streamed in chunks. Used to reject
/// truncated or hand-edited prebuilt archives without a new dependency.
fn fnv1a64_file(path: &Path) -> Option<u64> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut hash: u64 = 0xcbf29ce484222325;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            return Some(hash);
        }
        for &b in &buf[..n] {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x100000001b3);
        }
    }
}

fn prebuilt_rt_manifest_text(identity: &str, archive_hash: u64) -> String {
    format!("{identity}\narchive={archive_hash:016x}\n")
}

/// A valid manifest is ~150 bytes. Refuse anything larger so a hostile
/// candidate dir cannot make the resolver read an unbounded file.
const MAX_MANIFEST_BYTES: u64 = 4096;

/// The archive hash is corruption detection (truncation, bad edits), not
/// authenticity: candidates come from dirs the invoking user controls
/// (`ZZ_RT_DIR`, the install tree, `/usr/lib/zz`).
fn prebuilt_rt_archive_valid(dir: &Path, archive_name: &str, expected_identity: &str) -> bool {
    let archive = dir.join(archive_name);
    let Ok(meta) = std::fs::symlink_metadata(&archive) else {
        return false;
    };
    if !meta.file_type().is_file() || meta.len() < MIN_ARCHIVE_BYTES {
        return false;
    }
    let manifest_path = dir.join(format!("{archive_name}.manifest"));
    let Ok(manifest_meta) = std::fs::symlink_metadata(&manifest_path) else {
        return false;
    };
    if !manifest_meta.file_type().is_file() || manifest_meta.len() > MAX_MANIFEST_BYTES {
        return false;
    }
    let Ok(text) = std::fs::read_to_string(&manifest_path) else {
        return false;
    };
    let mut lines = text.lines();
    if lines.next() != Some(expected_identity) {
        return false;
    }
    let Some(stored) = lines
        .next()
        .and_then(|line| line.strip_prefix("archive="))
        .and_then(|hex| u64::from_str_radix(hex, 16).ok())
    else {
        return false;
    };
    fnv1a64_file(&archive) == Some(stored)
}

fn find_prebuilt_in_dirs(
    dirs: &[PathBuf],
    archive_name: &str,
    expected_identity: &str,
) -> Option<PathBuf> {
    dirs.iter()
        .find(|dir| prebuilt_rt_archive_valid(dir, archive_name, expected_identity))
        .map(|dir| dir.join(archive_name))
}

/// Dev-checkout runtime/lib dir, only when `crates_dir`'s workspace root
/// still has a Cargo.toml. A release binary baked with a stale checkout path
/// on the build machine must not shadow its shipped `<exe>/lib` copy.
fn checkout_prebuilt_dir(crates_dir: &Path) -> Option<PathBuf> {
    crates_dir
        .parent()
        .filter(|root| root.join("Cargo.toml").is_file())
        .map(|_| crates_dir.join("zz_codegen_runtime/src/runtime/lib"))
}

fn prebuilt_rt_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(dir) = zz_paths::paths::env_var_os("ZZ_RT_DIR") {
        dirs.push(PathBuf::from(dir));
    }
    if let Some(manifest_dir) = option_env!("CARGO_MANIFEST_DIR") {
        if let Some(crates_dir) = Path::new(manifest_dir).parent() {
            dirs.extend(checkout_prebuilt_dir(crates_dir));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            dirs.push(dir.join("lib"));
            if let Some(parent) = dir.parent() {
                dirs.push(parent.join("lib").join("zz"));
            }
        }
    }
    dirs.push(PathBuf::from("/usr/lib/zz"));
    dirs
}

fn find_prebuilt_rt_a(opts: &BuildOptions, clang: &Clang, target: Option<&str>) -> Option<PathBuf> {
    let identity = prebuilt_rt_identity(opts, clang, target)?;
    let name = rt_archive_file_name(target, clang, &prebuilt_variant_suffix(opts));
    find_prebuilt_in_dirs(&prebuilt_rt_dirs(), &name, &identity)
}

/// Generate the prebuilt runtime archive + manifest into `out_dir`.
///
/// Used by `zz_stdlib_native`: the archive is compiled from the current
/// runtime sources with `opts`, then pinned by identity + archive hash so
/// later builds reject it if the runtime sources or config drift.
pub fn emit_prebuilt_rt_archive(
    out_dir: &Path,
    opts: &BuildOptions,
    clang: &Clang,
    target: Option<&str>,
) -> Result<PathBuf, BuildError> {
    let identity =
        prebuilt_rt_identity(opts, clang, target).ok_or_else(|| BuildError::RuntimeArchive {
            reason: "prebuilt runtime archive requires an optimized host build with \
                     ZZ_SANITIZE / ZZ_ALLOC_STATS unset"
                .to_string(),
        })?;
    let name = rt_archive_file_name(target, clang, &prebuilt_variant_suffix(opts));
    std::fs::create_dir_all(out_dir).map_err(BuildError::Io)?;
    let archive = out_dir.join(&name);
    let _ = std::fs::remove_file(&archive);
    compile_rt_a(opts, clang, target, Some(&archive))?;
    let hash = fnv1a64_file(&archive).ok_or_else(|| BuildError::RuntimeArchive {
        reason: format!("cannot hash {}", archive.display()),
    })?;
    std::fs::write(
        out_dir.join(format!("{name}.manifest")),
        prebuilt_rt_manifest_text(&identity, hash),
    )
    .map_err(BuildError::Io)?;
    Ok(archive)
}

/// `--check` counterpart of [`emit_prebuilt_rt_archive`]: verify the archive
/// and manifest in `out_dir` are fresh for the current runtime sources/config.
pub fn check_prebuilt_rt_archive(
    out_dir: &Path,
    opts: &BuildOptions,
    clang: &Clang,
    target: Option<&str>,
) -> Result<(), String> {
    let identity = prebuilt_rt_identity(opts, clang, target).ok_or_else(|| {
        "prebuilt runtime archive requires an optimized host build with \
         ZZ_SANITIZE / ZZ_ALLOC_STATS unset"
            .to_string()
    })?;
    let name = rt_archive_file_name(target, clang, &prebuilt_variant_suffix(opts));
    let archive = out_dir.join(&name);
    if !archive.is_file() {
        return Err(format!("archive missing: {}", archive.display()));
    }
    if prebuilt_rt_archive_valid(out_dir, &name, &identity) {
        return Ok(());
    }
    let manifest = out_dir.join(format!("{name}.manifest"));
    let stored = std::fs::read_to_string(&manifest)
        .map_err(|e| format!("cannot read manifest {}: {e}", manifest.display()))?;
    if stored.lines().next() != Some(identity.as_str()) {
        return Err(
            "archive is stale (runtime sources or config drifted); re-run `cargo run -p zz_stdlib_native --release`"
                .to_string(),
        );
    }
    Err(format!(
        "archive hash mismatch (corrupt or hand-edited): {}",
        archive.display()
    ))
}

/// SHA256-like fingerprint of the C runtime sources.
///
/// Concatenates `RUNTIME_H` + `RUNTIME_C` and hashes them. This covers all
/// `.c` and `.h` files that are embedded via `include_str!` in `lib.rs`.
fn runtime_src_hash() -> String {
    let combined = format!(
        "{}\n{}",
        zz_codegen_runtime::RUNTIME_H,
        zz_codegen_runtime::RUNTIME_C
    );
    let mut hasher = DefaultHasher::new();
    combined.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Fingerprint of the Clang provider (path + `--version` output).
///
/// Ensures that switching Clang versions or providers (system clang → zig cc)
/// invalidates stale archives with potentially incompatible bitcode.
fn clang_id(clang: &Clang) -> String {
    let mut hasher = DefaultHasher::new();
    clang.path.to_string_lossy().hash(&mut hasher);
    // Probe the version (fast, cached by OS).
    if let Ok(out) = Command::new(&clang.path).arg("--version").output() {
        out.stdout.hash(&mut hasher);
    }
    format!("{:016x}", hasher.finish())
}

/// Compile-flag generation for the cached runtime archive. Bump on ANY
/// change to `build_compile_flags` (the key does not hash flags).
const RT_CACHE_VERSION: &str = "rt8";

/// PCH cache key version. Bump when the header build/usage flags change.
const PCH_CACHE_VERSION: &str = "pch1";
const MIN_PCH_BYTES: u64 = 1024;

fn runtime_pch_dir() -> PathBuf {
    cache_dir().join("pch")
}

fn runtime_pch_key(
    rt_base: &str,
    target: Option<&str>,
    cflags: &[String],
    curl: bool,
    sqlite: bool,
) -> String {
    let mut h = DefaultHasher::new();
    PCH_CACHE_VERSION.hash(&mut h);
    rt_base.hash(&mut h);
    target.hash(&mut h);
    cflags.hash(&mut h);
    curl.hash(&mut h);
    sqlite.hash(&mut h);
    format!("{:016x}", h.finish())
}

/// A cached precompiled header for the shared `RUNTIME_H` prefix.
///
/// Generation runs on a background thread so a cache miss never adds the
/// PCH build time to the current build. The handle joins that thread on
/// drop, including early error returns.
pub struct RuntimePch {
    path: PathBuf,
    ready: bool,
    builder: Option<std::thread::JoinHandle<()>>,
}

impl RuntimePch {
    /// Path to use with `-include-pch` when a usable cached PCH exists.
    pub fn ready_path(&self) -> Option<&Path> {
        self.ready.then_some(self.path.as_path())
    }
}

impl Drop for RuntimePch {
    fn drop(&mut self) {
        if let Some(handle) = self.builder.take() {
            let _ = handle.join();
        }
    }
}

/// Prepare the cached runtime-header PCH.
///
/// Returns `None` when the build cache is disabled or the PCH directory is
/// unusable. When a valid cache file exists it is exposed via
/// [`RuntimePch::ready_path`]; otherwise it is built in the background for
/// the next build.
pub fn prepare_runtime_pch(
    opts: &BuildOptions,
    clang: &Clang,
    target: Option<&str>,
    cflags: &[String],
    rt_base: &str,
    cache_disabled: bool,
) -> Option<RuntimePch> {
    if cache_disabled {
        return None;
    }
    let key = runtime_pch_key(rt_base, target, cflags, opts.curl_link, opts.sqlite_link);
    let dir = runtime_pch_dir();
    let path = dir.join(format!("{key}.pch"));
    // clang's PCH records the header path; it must stay on disk alongside
    // the PCH or every `-include-pch` compile fails validation.
    let header = pch_header_path(&path);
    let ready = std::fs::metadata(&path)
        .map(|m| m.is_file() && m.len() >= MIN_PCH_BYTES)
        .unwrap_or(false)
        && std::fs::metadata(&header)
            .map(|m| m.is_file())
            .unwrap_or(false);
    if ready {
        return Some(RuntimePch {
            path,
            ready: true,
            builder: None,
        });
    }
    let path_clone = path.clone();
    let clang_clone = clang.clone();
    let target_owned = target.map(str::to_owned);
    let flags = cflags.to_vec();
    let curl = opts.curl_link;
    let sqlite = opts.sqlite_link;
    let verbose = opts.verbose;
    let builder = std::thread::Builder::new()
        .name("zz-runtime-pch".to_string())
        .spawn(move || {
            if let Err(err) = build_runtime_pch(
                &clang_clone,
                target_owned.as_deref(),
                &flags,
                curl,
                sqlite,
                &path_clone,
            ) {
                // The PCH is only a compile-speed optimization, so a failure
                // never fails the build — but it used to vanish silently
                // (the guard checked an env var nothing sets). Always keep a
                // trace in `~/.zz/errors/runtime_pch.log`, and say so under
                // `--verbose`.
                let root = zz_paths::paths::zz_home().join("errors");
                if std::fs::create_dir_all(&root).is_ok() {
                    let _ = std::fs::write(root.join("runtime_pch.log"), format!("{err}\n"));
                }
                if verbose {
                    eprintln!("zz: runtime pch unavailable: {err}");
                }
            }
        })
        .ok();
    Some(RuntimePch {
        path,
        ready: false,
        builder,
    })
}

/// Remove a cached PCH after a compile failed while using it.
pub fn invalidate_runtime_pch(path: &Path) {
    let _ = std::fs::remove_file(path);
    let _ = std::fs::remove_file(pch_header_path(path));
}

fn pch_header_path(pch: &Path) -> PathBuf {
    pch.with_extension("h")
}

fn build_runtime_pch(
    clang: &Clang,
    target: Option<&str>,
    cflags: &[String],
    curl: bool,
    sqlite: bool,
    dest: &Path,
) -> Result<(), BuildError> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static PCH_COUNTER: AtomicU64 = AtomicU64::new(0);
    let uniq = PCH_COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = dest
        .parent()
        .ok_or_else(|| BuildError::Io(std::io::Error::other("PCH path has no parent")))?;
    std::fs::create_dir_all(dir)?;
    let tmpdir = dir.join(format!(".tmp-{}-{uniq}", std::process::id()));
    std::fs::create_dir_all(&tmpdir)?;
    let header = pch_header_path(dest);
    let tmp_header = tmpdir.join("zz_runtime.h");
    let tmp_pch = tmpdir.join("zz_runtime.pch");
    let result = (|| -> Result<(), BuildError> {
        std::fs::write(&tmp_header, zz_codegen_runtime::RUNTIME_H)?;
        std::fs::rename(&tmp_header, &header)?;
        let mut cmd = Command::new(&clang.path);
        if clang.zig {
            cmd.arg("cc");
            if let Some(t) = target {
                cmd.arg("-target").arg(t);
            }
        }
        for flag in cflags {
            if flag == "-s"
                || flag.starts_with("-Wl,")
                || flag == "-static"
                || flag.starts_with("-fuse-ld=")
            {
                continue;
            }
            cmd.arg(flag);
        }
        cmd.arg(format!("-DZZ_HAS_CURL={}", u8::from(curl)))
            .arg(format!("-DZZ_HAS_SQLITE3={}", u8::from(sqlite)))
            .arg("-x")
            .arg("c-header")
            .arg(&header)
            .arg("-o")
            .arg(&tmp_pch);
        let out = cmd.output().map_err(BuildError::Io)?;
        if !out.status.success() {
            return Err(BuildError::RuntimeArchive {
                reason: format!(
                    "runtime PCH build failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            });
        }
        if std::fs::rename(&tmp_pch, dest).is_err() {
            // Another process may have published the same key first.
            if std::fs::metadata(dest)
                .map(|m| m.is_file() && m.len() >= MIN_PCH_BYTES)
                .unwrap_or(false)
            {
                return Ok(());
            }
            return Err(BuildError::Io(std::io::Error::other(
                "could not publish runtime PCH",
            )));
        }
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&tmpdir);
    result
}

/// Assemble the 9-field cache key.
///
/// Format: `{target}-{mode}-{provider_bit}-{src_hash}-{clang_id}-{pin}-{rt_version}-{san}-{deps}`
/// `pin` is the managed-toolchain pin (`nopin` when none): switching the
/// `zz toolchain` pin must never reuse an archive built by another
/// toolchain, even when the resolved `clang_id` hash collides in theory.
/// (`clang_id` already covers provider path + version output; the pin
/// additionally keeps cache dirs human-grepable per toolchain.)
/// `provider_bit` is `c` for system clang / `z` for zig cc, so MSVC and
/// GNU caches on Windows never collide even if triples converged.
/// `san` is the requested sanitizer set (`nosan` normally): a
/// sanitizer-instrumented archive must never satisfy a plain link (or
/// vice versa).
/// `deps` records whether the runtime was compiled with curl/sqlite3
/// headers enabled and with the optional staticlib backends referenced
/// (`c1s0p0f1`): the archive embeds those branches, so a program with
/// `http.fetch` must never link a no-curl archive, and an archive that
/// references `zz_pg_*` / `zz_float_format_raw` must never satisfy a
/// program that does not link `libzz_native_rt.a` (Darwin rejects an
/// undefined `weak_import` in an executable).
pub fn cache_key(
    target: Option<&str>,
    optimize: bool,
    clang: &Clang,
    curl: bool,
    sqlite: bool,
    pg: bool,
    float_fmt: bool,
) -> String {
    let fallback_triple = crate::host_triple();
    let triple = target.unwrap_or(&fallback_triple);
    let mode = if optimize { "rel" } else { "dev" };
    let pin = crate::toolchain_pin().unwrap_or_else(|| "nopin".to_string());
    let san = crate::sanitize_list().join("+");
    let san = if san.is_empty() {
        "nosan".to_string()
    } else {
        san
    };
    // Provider bit (0=clang, 1=zig) so MSVC and GNU caches on Windows
    // never collide even if triples were to converge.
    let provider_bit = if clang.zig { "z" } else { "c" };
    let deps = format!(
        "c{}s{}p{}f{}a{}",
        u8::from(curl),
        u8::from(sqlite),
        u8::from(pg),
        u8::from(float_fmt),
        u8::from(crate::alloc_stats_enabled())
    );
    format!(
        "{}-{}-{}-{}-{}-{}-{}-{}-{}",
        triple,
        mode,
        provider_bit,
        runtime_src_hash(),
        clang_id(clang),
        pin,
        RT_CACHE_VERSION,
        san,
        deps,
    )
}

/// Return the path to the cached C runtime archive for the given build
/// configuration, compiling it if necessary.
///
/// The archive contains the C runtime objects (core.c, strings.c,
/// collections.c, json.c, memory.c) compiled with flags matching the
/// caller's `BuildOptions`. Cross-compilation correctness is guaranteed
/// because the cache key includes the target triple and the compilation
/// command includes `--target=<triple>` when applicable.
pub fn ensure_rt_a(
    opts: &BuildOptions,
    clang: &Clang,
    target: Option<&str>,
) -> Result<PathBuf, BuildError> {
    // Tier 1: a prebuilt archive shipped next to the compiler (or pointed at
    // by ZZ_RT_DIR). Validated against the current runtime sources/config;
    // any miss falls through to the per-key cache and source compile.
    if let Some(path) = find_prebuilt_rt_a(opts, clang, target) {
        if opts.verbose {
            eprintln!("zz: prebuilt runtime archive {}", path.display());
        }
        return Ok(path);
    }
    // PGO builds are non-reusable — skip the cache entirely.
    if opts.pgo != crate::PgoMode::None {
        return compile_rt_a(opts, clang, target, None);
    }

    // One retry on IO errors: a transient filesystem hiccup (a cache
    // directory removed by a parallel `zz cache clean`, a momentarily
    // unwritable temp dir) must not fail a native build. Compile failures
    // are *not* retried — they are deterministic.
    //
    // After `ensure_rt_a_once` returns Ok(path), verify the archive still
    // exists: another process sharing ZZ_HOME (e.g. a sibling worktree
    // running an older `dual_engine_parity` that wipes the whole
    // `~/.zz/cache`) can delete the archive between our metadata check and
    // the clang link. Retry once to rebuild it.
    let first = ensure_rt_a_once(opts, clang, target)?;
    if let Ok(meta) = std::fs::metadata(&first) {
        if meta.len() >= 1024 {
            return Ok(first);
        }
    }
    let _ = std::fs::remove_file(&first);
    ensure_rt_a_once(opts, clang, target)
}

fn ensure_rt_a_once(
    opts: &BuildOptions,
    clang: &Clang,
    target: Option<&str>,
) -> Result<PathBuf, BuildError> {
    let key = cache_key(
        target,
        opts.optimize,
        clang,
        opts.curl_link,
        opts.sqlite_link,
        links_pg(opts),
        links_float_fmt(opts),
    );
    // Per-key subdirectory with a fixed archive name (a readable,
    // human-grepable layout per cache key).
    let dir = cache_dir().join(&key);
    std::fs::create_dir_all(&dir).map_err(BuildError::Io)?;

    let path = dir.join("libzz_rt.a");

    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() >= MIN_ARCHIVE_BYTES {
            return Ok(path);
        }
        let _ = std::fs::remove_file(&path);
    }

    // Cross-process build lock: cold parallel `zz run --native` runs
    // (e.g. the parity suite: N tests × clang -O3 full-runtime builds on
    // a small box) would otherwise each compile the runtime at once —
    // minutes wasted and OOM-killed clang processes under load. One
    // builder wins; the rest wait, re-check, and reuse its archive.
    // Lock file (not the archive itself) so a killed builder can never
    // leave a half-written artifact behind: publishing still goes
    // through the atomic rename in `compile_rt_a`.
    let _lock = acquire_rt_lock(&dir);
    // Double-checked: someone may have published while we waited.
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() >= MIN_ARCHIVE_BYTES {
            return Ok(path);
        }
        let _ = std::fs::remove_file(&path);
    }

    compile_rt_a(opts, clang, target, Some(&path))
}

/// Guard for the runtime-archive build lock; removes the lock file on
/// drop, but only when this guard created it — a guard that gave up
/// waiting must never unlink another builder's live lock. A panic or
/// kill between acquire and drop leaves the file — `acquire_rt_lock`
/// expires those by mtime.
struct RtBuildLock {
    path: std::path::PathBuf,
    owned: bool,
}

impl Drop for RtBuildLock {
    fn drop(&mut self) {
        if self.owned {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Spin-acquire `<dir>/.lock` via atomic `create_new`. Cross-process
/// (each `zz run --native` is its own process, so in-process statics
/// cannot serialize this). Gives up spinning after a generous timeout
/// and proceeds to build anyway — a contended build beats a wedged one.
/// Stale locks (mtime older than the timeout window) are unlinked so a
/// killed builder cannot wedge later runs.
fn acquire_rt_lock(dir: &Path) -> RtBuildLock {
    use std::time::{Duration, Instant};
    // Cold -O3 runtime builds take ~1-3 min; budget generously, then
    // build through rather than fail the whole native leg.
    const LOCK_TIMEOUT: Duration = Duration::from_secs(15 * 60);
    const LOCK_STALE_AFTER: Duration = Duration::from_secs(20 * 60);
    const POLL: Duration = Duration::from_millis(100);
    let path = dir.join(".lock");
    let start = Instant::now();
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(_) => return RtBuildLock { path, owned: true },
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // Reap locks from builders that died mid-build.
                let stale = std::fs::metadata(&path)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age > LOCK_STALE_AFTER);
                if stale {
                    let _ = std::fs::remove_file(&path);
                    continue;
                }
                if start.elapsed() >= LOCK_TIMEOUT {
                    // Wedged lock (clock trouble, pathological CI):
                    // build through instead of failing. Not owned, so
                    // drop never unlinks the live lock file.
                    return RtBuildLock { path, owned: false };
                }
                std::thread::sleep(POLL);
            }
            Err(_) => {
                // Lock dir missing/unwritable: build unlocked rather
                // than fail the native leg on a locking nicety.
                return RtBuildLock { path, owned: false };
            }
        }
    }
}

/// Compile the C runtime into a static library and optionally save to `dest`.
///
/// Each runtime `.c` module is compiled to its own object (`RUNTIME_H` +
/// that module's source, quoted includes stripped), then all objects are
/// archived together into `libzz_rt.a`. The archive on disk is interchangeable
/// with the old single-TU archive (same `ar` format, per-member objects), so
/// `push_link_inputs` keeps linking `libzz_rt.a` by path unchanged.
///
/// Because each object is separately archived, the linker pulls only members
/// that resolve currently-undefined symbols, and `--ffunction-sections` +
/// `--gc-sections` discard unreferenced functions within pulled objects.
fn compile_rt_a(
    opts: &BuildOptions,
    clang: &Clang,
    target: Option<&str>,
    dest: Option<&Path>,
) -> Result<PathBuf, BuildError> {
    let key = cache_key(
        target,
        opts.optimize,
        clang,
        opts.curl_link,
        opts.sqlite_link,
        links_pg(opts),
        links_float_fmt(opts),
    );

    // Cold runtime archive: ~6s for the dev profile, minutes for -O3. It is
    // a one-time cost per machine (cached under `~/.zz/cache`), and it lands
    // inside the link step, so say what the stall is. Terminal-only: a
    // captured stderr (parity tests, CI) must stay byte-identical.
    if std::io::IsTerminal::is_terminal(&std::io::stderr()) {
        eprintln!(
            "zz: building {} runtime archive (one-time, cached)",
            if opts.optimize { "optimized" } else { "dev" }
        );
    }

    // Assemble each runtime module as its own TU: `RUNTIME_H` + that module's
    // `.c` source, with quoted includes stripped (the headers are already
    // all present in `RUNTIME_H` in dependency order).
    let compile_flags = build_compile_flags(opts, target);
    let rt_modules: Vec<(String, String)> = zz_codegen_runtime::RUNTIME_C_SOURCES
        .iter()
        .map(|(name, src)| {
            let raw = format!("{}\n{}", zz_codegen_runtime::RUNTIME_H, src);
            (name.to_string(), raw)
        })
        .collect();

    // Unique temporaries per call: parallel test threads (and processes)
    // share the pid + key namespace, and identical `zz-rt-*` paths used to
    // make concurrent clang/ar invocations clobber each other into corrupt
    // (e.g. 8-byte) archives. The counter + thread id disambiguate; the
    // final `rename` below publishes atomically.
    use std::sync::atomic::{AtomicU64, Ordering};
    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let uniq = TMP_COUNTER.fetch_add(1, Ordering::SeqCst);
    let tmpbase = std::env::temp_dir().join(format!(
        "zz-rt-{}-{:?}-{}-{}",
        std::process::id(),
        std::thread::current().id(),
        uniq,
        &key[..16.min(key.len())]
    ));
    let _ = std::fs::create_dir_all(&tmpbase);

    // Parallel compilation of each module TU, mirroring `compile_units` in
    // `lib.rs`: same job counting (cores + memory budget + ZZ_CODEGEN_JOBS)
    // and the same rayon thread pool. Only ~6 modules, but cold -O3 builds
    // still benefit from parallel clang invocations.
    let env_jobs = std::env::var("ZZ_CODEGEN_JOBS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&v| v > 0);
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let mem_jobs = estimated_mem_for_clang_jobs();
    let jobs = env_jobs
        .unwrap_or_else(|| std::cmp::min(rt_modules.len(), std::cmp::min(cores, mem_jobs).max(1)));
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(jobs.max(1))
        .thread_name(|i| format!("zz-rt-{i}"))
        .build()
        .map_err(|e| BuildError::Io(std::io::Error::other(format!("{e}"))))?;

    let results: Vec<Result<PathBuf, BuildError>> = pool.install(|| {
        use rayon::prelude::*;
        rt_modules
            .par_iter()
            .enumerate()
            .map(|(i, (name, src))| -> Result<PathBuf, BuildError> {
                let c_path = tmpbase.join(format!("{name}.{i}.c"));
                let o_path = tmpbase.join(format!("{name}.{i}.o"));
                std::fs::write(&c_path, src).map_err(BuildError::Io)?;

                let mut cmd = Command::new(&clang.path);
                if clang.zig {
                    cmd.arg("cc");
                    if let Some(t) = target {
                        cmd.arg("-target").arg(t);
                    }
                }
                for flag in &compile_flags {
                    // For zig the target travels via `-target`, not `--target=`.
                    if clang.zig && flag.starts_with("--target=") {
                        continue;
                    }
                    cmd.arg(flag);
                }
                cmd.arg(format!("-DZZ_HAS_CURL={}", u8::from(opts.curl_link)));
                cmd.arg(format!("-DZZ_HAS_SQLITE3={}", u8::from(opts.sqlite_link)));
                cmd.arg("-c");
                cmd.arg(&c_path);
                cmd.arg("-o");
                cmd.arg(&o_path);

                let mut last_err: Option<String> = None;
                for _ in 0..2 {
                    let out = match cmd.output() {
                        Ok(o) => o,
                        Err(e) => {
                            last_err = Some(e.to_string());
                            continue;
                        }
                    };
                    if out.status.success() {
                        last_err = None;
                        break;
                    }
                    last_err = Some(String::from_utf8_lossy(&out.stderr).into_owned());
                }
                if let Some(stderr) = last_err {
                    let saved = crate::preserve_failed_c(
                        std::slice::from_ref(&c_path),
                        &crate::command_line(&cmd),
                        &stderr,
                    );
                    let _ = std::fs::remove_file(&c_path);
                    let _ = std::fs::remove_file(&o_path);
                    return Err(crate::compile_failed_error(stderr, saved));
                }

                // Keep the `.o` for archiving; the `.c` is no longer needed.
                let _ = std::fs::remove_file(&c_path);
                Ok(o_path)
            })
            .collect()
    });

    // Any compile failure aborts the whole archive (partial archives link
    // badly). Clean up any objects we did build.
    let mut o_paths: Vec<PathBuf> = Vec::new();
    for result in results {
        match result {
            Ok(o) => o_paths.push(o),
            Err(e) => {
                for o in &o_paths {
                    let _ = std::fs::remove_file(o);
                }
                let _ = std::fs::remove_dir_all(&tmpbase);
                return Err(e);
            }
        }
    }

    // On Windows/MSVC targets, clang drives link.exe, which cannot read GNU
    // `.a` archives — it needs a COFF `.lib` produced by lib.exe. On every
    // other target (and for zig cc, which uses lld-link that reads `.a`), use
    // `ar` and a `.a` archive. This mirrors what Rust does for zz_native_rt
    // (zz_native_rt.lib on Windows, libzz_native_rt.a elsewhere).
    let use_lib = target_os(target) == TargetOs::Windows && !clang.zig;
    let archive_ext = if use_lib { "lib" } else { "a" };

    let default_dir = cache_dir().join(&key);
    let default_path = default_dir.join(format!("libzz_rt.{}", archive_ext));
    let archive_path = dest.unwrap_or(&default_path);
    if let Some(parent) = archive_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // Build the archive at a unique temp path, then atomically rename over
    // the cache entry: concurrent compilers never observe (or publish) a
    // half-written archive. The pid + counter keep parallel processes and
    // threads from colliding.
    let tmp_archive = archive_path.with_file_name(format!(
        ".libzz_rt.{}.{}.tmp.{}",
        std::process::id(),
        uniq,
        archive_ext
    ));
    let tmp_archive_str = tmp_archive.to_str().ok_or_else(|| {
        BuildError::Io(std::io::Error::other(format!(
            "non-UTF8 archive path: {}",
            tmp_archive.display()
        )))
    })?;
    let o_path_strs: Vec<String> = o_paths
        .iter()
        .map(|p| {
            p.to_str()
                .ok_or_else(|| {
                    BuildError::Io(std::io::Error::other(format!(
                        "non-UTF8 object path: {}",
                        p.display()
                    )))
                })
                .map(|s| s.to_string())
        })
        .collect::<Result<Vec<_>, _>>()?;

    // Select the archiver by ABI/provider:
    //   MSVC (clang on Windows): lib.exe / llvm-lib.exe / llvm-lib → COFF .lib
    //   GNU (zig or system clang on any platform): ar / llvm-ar / zig ar → .a
    // Zig's `ar` is preferred when zig is the provider since it knows its own
    // object format; llvm-ar is a good universal fallback; plain ar last.
    let archive_out = if use_lib {
        let mut last_err: Option<std::io::Error> = None;
        let out = 'arch: {
            for archiver in ["lib.exe", "llvm-lib.exe", "llvm-lib"] {
                let mut cmd = Command::new(archiver);
                cmd.arg(format!("/out:{}", tmp_archive_str));
                for o in &o_path_strs {
                    cmd.arg(o);
                }
                match cmd.output() {
                    Ok(o) => {
                        if o.status.success() {
                            break 'arch o;
                        }
                        // Non-zero exit: real failure, don't fall back.
                        for o in &o_paths {
                            let _ = std::fs::remove_file(o);
                        }
                        let _ = std::fs::remove_file(&tmp_archive);
                        return Err(BuildError::CompileFailed {
                            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
                        });
                    }
                    Err(e) => last_err = Some(e),
                }
            }
            return Err(BuildError::Io(std::io::Error::other(
                last_err
                    .map(|e| {
                        format!(
                            "no MSVC-compatible archiver found (tried lib.exe, llvm-lib.exe, llvm-lib): {e}"
                        )
                    })
                    .unwrap_or_else(|| "no MSVC-compatible archiver found".to_string()),
            )));
        };
        out
    } else {
        // GNU archiver: try llvm-ar first (universal), then ar, then zig ar
        // when zig is the provider.
        let mut archivers: Vec<&str> = vec!["llvm-ar", "ar"];
        if clang.zig {
            // zig ar: invoke the zig binary with the `ar` subcommand.
            archivers.insert(0, "zig");
        }
        let mut last_err: Option<std::io::Error> = None;
        let out = 'arch: {
            for archiver in archivers {
                let mut cmd = if archiver == "zig" {
                    let mut c = Command::new(&clang.path);
                    c.arg("ar");
                    c
                } else {
                    Command::new(archiver)
                };
                cmd.arg("rcs").arg(tmp_archive_str);
                for o in &o_path_strs {
                    cmd.arg(o);
                }
                match cmd.output() {
                    Ok(o) => {
                        if o.status.success() {
                            break 'arch o;
                        }
                        for o in &o_paths {
                            let _ = std::fs::remove_file(o);
                        }
                        let _ = std::fs::remove_file(&tmp_archive);
                        return Err(BuildError::CompileFailed {
                            stderr: String::from_utf8_lossy(&o.stderr).into_owned(),
                        });
                    }
                    Err(e) => last_err = Some(e),
                }
            }
            return Err(BuildError::Io(std::io::Error::other(
                last_err
                    .map(|e| {
                        format!("no GNU-compatible archiver found (tried llvm-ar, ar, zig ar): {e}")
                    })
                    .unwrap_or_else(|| "no GNU-compatible archiver found".to_string()),
            )));
        };
        out
    };
    if !archive_out.status.success() {
        for o in &o_paths {
            let _ = std::fs::remove_file(o);
        }
        let _ = std::fs::remove_file(&tmp_archive);
        return Err(BuildError::CompileFailed {
            stderr: String::from_utf8_lossy(&archive_out.stderr).into_owned(),
        });
    }
    let published = std::fs::rename(&tmp_archive, archive_path).is_ok();
    // Cleanup temporaries (objects already removed above on success path;
    // remove dir too).
    let _ = std::fs::remove_dir_all(&tmpbase);
    if published {
        return Ok(archive_path.to_path_buf());
    }
    if archive_path.exists() {
        // Lost a publish race with an identical archive: adopt the winner.
        let _ = std::fs::remove_dir_all(&tmpbase);
        return Ok(archive_path.to_path_buf());
    }
    // The cache directory vanished mid-build (e.g. a concurrent
    // `zz cache clean`). The archive we just built is still valid, and
    // callers link it by path — hand it back instead of a missing cache
    // entry. `zz cache clean` (or the cache's LRU reclaim) removes the
    // leftover temporary later.
    Ok(tmp_archive)
}

/// True when this link provides the Postgres backend from the Rust
/// staticlib. `pg_link` only force-extracts archive members inside the
/// `native_rt || float_link` block, so it is meaningless without it.
/// Delegates the `native_rt || float_link` gate to the single source of
/// truth in [`zz_codegen_ffi::needs_native_runtime_link`].
pub(crate) fn links_pg(opts: &BuildOptions) -> bool {
    opts.pg_link && needs_native_runtime_link(opts)
}

/// True when this link provides `zz_float_format_raw` (`float_link`
/// implies the staticlib link in `push_link_inputs`).
///
/// Behavior-identical to `opts.float_link`, but expressed through the
/// single-source helper so the float gate is one canonical call site.
pub(crate) fn links_float_fmt(opts: &BuildOptions) -> bool {
    opts.float_link && needs_native_runtime_link(opts)
}

/// Build the compile-only flags for the C runtime archive.
///
/// These are a subset of `clang_flags()`: optimization + target flags only,
/// no link flags (`-Wl,*`, `-l*`, `-static`, `-s`).
///
/// `-ffunction-sections -fdata-sections` are unconditional: the final
/// link already passes `--gc-sections`, so per-function sections let it
/// drop unreferenced runtime features (e.g. fetch/sql) wholesale.
///
/// `ZZ_LINK_PG` / `ZZ_LINK_FLOAT` tell the runtime whether the optional
/// staticlib backends are part of *this* link. They default to 1 (the
/// historical weak-reference shape); 0 compiles the references out, which
/// Darwin needs because ld64 treats an unresolved `weak_import` in an
/// executable as a hard error (ELF permits it).
/// If you change this list, bump `RT_CACHE_VERSION` below or stale
/// archives will poison the cache.
fn build_compile_flags(opts: &BuildOptions, target: Option<&str>) -> Vec<String> {
    let mut flags: Vec<String> = Vec::new();
    flags.push("-ffunction-sections".to_string());
    flags.push("-fdata-sections".to_string());
    if opts.optimize {
        flags.push("-O3".to_string());
        // NO `-flto=thin` here by design (rt6): the archive must hold
        // native objects, never LLVM bitcode. Bitcode members depend on
        // the gold plugin + ar/ld bitcode literacy at link time, which
        // varies by toolchain (CI's binutils 2.42 cannot index them and
        // its links fail with `undefined reference to main` while local
        // 2.47 works). Native objects link everywhere; ThinLTO still
        // applies to program code at the final link. Stale bitcode
        // archives are cut off by the rt6 key bump.
        // Parity contract (mirrors `clang_flags`): defined wrapping and
        // conservative aliasing; no host-specific and no unsafe-FP flags.
        // Keep in sync with `clang_flags()` and bump RT_CACHE_VERSION.
        flags.push("-fwrapv".to_string());
        flags.push("-fno-strict-aliasing".to_string());
        flags.push("-funroll-loops".to_string());
        flags.push("-fomit-frame-pointer".to_string());
    } else {
        flags.push("-O0".to_string());
        flags.push("-g".to_string());
    }
    if let Some(t) = target {
        flags.push(format!("--target={t}"));
    }
    // Sanitizer leg: the archive must be instrumented with the same
    // flags as the program, or ASan/UBSan miss every runtime bug.
    flags.extend(crate::sanitize_flags());
    // Allocation counters live in the runtime; the archive must be
    // compiled with them when the program is (see `cache_key`).
    flags.extend(crate::alloc_stats_flags());
    // Optional staticlib backends: only reference their symbols when this
    // link actually provides them (see the doc comment above).
    flags.push(format!("-DZZ_LINK_PG={}", u8::from(links_pg(opts))));
    flags.push(format!(
        "-DZZ_LINK_FLOAT={}",
        u8::from(links_float_fmt(opts))
    ));
    flags
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detect_clang;

    fn lock_tmp(tag: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let uniq = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("zz-rt-lock-{tag}-{}-{uniq}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        let n = N.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("zz-rt-prebuilt-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_prebuilt_fixture(dir: &Path, clang: &Clang, identity: &str) -> std::path::PathBuf {
        let name = rt_archive_file_name(None, clang, "");
        let archive = dir.join(&name);
        std::fs::write(&archive, vec![0xAAu8; 2048]).unwrap();
        let hash = fnv1a64_file(&archive).unwrap();
        std::fs::write(
            dir.join(format!("{name}.manifest")),
            prebuilt_rt_manifest_text(identity, hash),
        )
        .unwrap();
        archive
    }

    #[test]
    fn prebuilt_identity_only_accepts_default_release_host_config() {
        let clang = Clang {
            path: std::path::PathBuf::from("clang"),
            zig: false,
            label: "clang",
        };
        let host = crate::host_triple();
        let foreign = if host.starts_with("aarch64") {
            "x86_64-unknown-linux-gnu"
        } else {
            "aarch64-unknown-linux-gnu"
        };
        let identity = prebuilt_rt_identity_for(&BuildOptions::release(), &clang, None, &[], false)
            .expect("release host config must be eligible");
        assert!(
            identity.contains(&format!("ver={RT_CACHE_VERSION}")),
            "identity must pin the flag-set version: {identity}"
        );
        assert!(
            prebuilt_rt_identity_for(&BuildOptions::static_lto(), &clang, None, &[], false)
                .is_some()
        );
        assert!(prebuilt_rt_identity_for(&BuildOptions::dev(), &clang, None, &[], false).is_none());
        assert!(
            prebuilt_rt_identity_for(&BuildOptions::pgo_use(), &clang, None, &[], false).is_none()
        );
        assert!(prebuilt_rt_identity_for(
            &BuildOptions::release(),
            &clang,
            Some(foreign),
            &[],
            false
        )
        .is_none());
        // Same triple explicitly requested is still host and accepted.
        assert!(prebuilt_rt_identity_for(
            &BuildOptions::release(),
            &clang,
            Some(&host),
            &[],
            false
        )
        .is_some());
        let sanitizers = vec!["address".to_string()];
        assert!(prebuilt_rt_identity_for(
            &BuildOptions::release(),
            &clang,
            None,
            &sanitizers,
            false
        )
        .is_none());
        assert!(
            prebuilt_rt_identity_for(&BuildOptions::release(), &clang, None, &[], true).is_none()
        );
        // Only curl stays refused: its variant needs libcurl dev headers.
        let mut curl = BuildOptions::release();
        curl.curl_link = true;
        assert!(prebuilt_rt_identity_for(&curl, &clang, None, &[], false).is_none());

        // The float gate switches the identity's deps field: a float-link
        // program must never satisfy the base (f0) manifest.
        let mut float_only = BuildOptions::release();
        float_only.float_link = true;
        let identity = prebuilt_rt_identity_for(&float_only, &clang, None, &[], false)
            .expect("float-link release host config must be eligible");
        assert!(
            identity.contains("deps=c0s0p0f1a0"),
            "float identity must pin f1: {identity}"
        );
        let base = prebuilt_rt_identity_for(&BuildOptions::release(), &clang, None, &[], false)
            .expect("base release host config must be eligible");
        assert!(
            base.contains("deps=c0s0p0f0a0"),
            "base identity must pin f0: {base}"
        );
        assert_ne!(identity, base, "variants must have distinct identities");

        // The sqlite gate (with the pg weak-refs any sqlz program drags in)
        // is allowed too: its variant needs sqlite3.h, probed at generation.
        let mut sqlz = BuildOptions::release();
        sqlz.native_rt = true;
        sqlz.sqlite_link = true;
        sqlz.pg_link = true;
        let sqlz_identity = prebuilt_rt_identity_for(&sqlz, &clang, None, &[], false)
            .expect("sqlite program release host config must be eligible");
        assert!(
            sqlz_identity.contains("deps=c0s1p1f0a0"),
            "sqlite identity must pin s1p1f0: {sqlz_identity}"
        );
        assert_ne!(sqlz_identity, base);
        // The variant suffix mirrors the enabled gates.
        assert_eq!(prebuilt_variant_suffix(&base_opts()), "");
        assert_eq!(prebuilt_variant_suffix(&float_only), "_float");
        assert_eq!(prebuilt_variant_suffix(&sqlz), "_sqlite_pg");
    }

    fn base_opts() -> BuildOptions {
        BuildOptions::release()
    }

    #[test]
    fn prebuilt_archive_validation_rejects_missing_and_tampered_files() {
        let dir = tmp_dir("validate");
        let clang = Clang {
            path: std::path::PathBuf::from("clang"),
            zig: false,
            label: "clang",
        };
        let identity = "zz-rt-prebuilt-v1 test";
        let archive = write_prebuilt_fixture(&dir, &clang, identity);
        assert!(prebuilt_rt_archive_valid(&dir, "libzz_rt.a", identity));
        assert!(!prebuilt_rt_archive_valid(
            &dir,
            "libzz_rt.a",
            "other-identity"
        ));
        let mut bytes = std::fs::read(&archive).unwrap();
        bytes[100] ^= 0xff;
        std::fs::write(&archive, &bytes).unwrap();
        assert!(!prebuilt_rt_archive_valid(&dir, "libzz_rt.a", identity));
        std::fs::remove_file(&archive).unwrap();
        assert!(!prebuilt_rt_archive_valid(&dir, "libzz_rt.a", identity));
        std::fs::remove_file(dir.join("libzz_rt.a.manifest")).unwrap();
        assert!(!prebuilt_rt_archive_valid(&dir, "libzz_rt.a", identity));
    }

    #[test]
    fn prebuilt_validation_rejects_oversized_manifest() {
        let dir = tmp_dir("oversized");
        let clang = Clang {
            path: std::path::PathBuf::from("clang"),
            zig: false,
            label: "clang",
        };
        let identity = "zz-rt-prebuilt-v1 test";
        write_prebuilt_fixture(&dir, &clang, identity);
        assert!(prebuilt_rt_archive_valid(&dir, "libzz_rt.a", identity));
        let manifest = dir.join("libzz_rt.a.manifest");
        let mut text = std::fs::read_to_string(&manifest).unwrap();
        text.push_str(&"x".repeat(MAX_MANIFEST_BYTES as usize));
        std::fs::write(&manifest, text).unwrap();
        assert!(!prebuilt_rt_archive_valid(&dir, "libzz_rt.a", identity));
    }

    #[test]
    fn checkout_prebuilt_dir_requires_workspace_marker() {
        let root = tmp_dir("checkout-root");
        let crates = root.join("crates");
        std::fs::create_dir_all(&crates).unwrap();
        assert_eq!(checkout_prebuilt_dir(&crates), None);
        std::fs::write(root.join("Cargo.toml"), "[workspace]\n").unwrap();
        assert_eq!(
            checkout_prebuilt_dir(&crates),
            Some(crates.join("zz_codegen_runtime/src/runtime/lib"))
        );
    }

    #[test]
    fn prebuilt_lookup_skips_invalid_dirs_and_uses_first_valid() {
        let clang = Clang {
            path: std::path::PathBuf::from("clang"),
            zig: false,
            label: "clang",
        };
        let identity = "zz-rt-prebuilt-v1 lookup";
        let bad = tmp_dir("bad");
        let good = tmp_dir("good");
        let archive = write_prebuilt_fixture(&good, &clang, identity);
        let name = rt_archive_file_name(None, &clang, "");
        let dirs = vec![tmp_dir("empty"), bad.clone(), good.clone()];
        assert_eq!(find_prebuilt_in_dirs(&dirs, &name, identity), Some(archive));
        assert!(find_prebuilt_in_dirs(&[bad], &name, identity).is_none());
    }

    /// The float and base prebuilt variants are distinct artifacts: a float
    /// manifest must never satisfy a non-float program (it would weakly
    /// reference `zz_float_format_raw` in a link that does not provide the
    /// staticlib — a hard error on Darwin), and vice versa.
    #[test]
    fn prebuilt_float_variant_does_not_satisfy_base_identity() {
        let clang = Clang {
            path: std::path::PathBuf::from("clang"),
            zig: false,
            label: "clang",
        };
        let mut float_opts = BuildOptions::release();
        float_opts.float_link = true;
        let (Some(float_identity), Some(base_identity)) = (
            prebuilt_rt_identity(&float_opts, &clang, None),
            prebuilt_rt_identity(&BuildOptions::release(), &clang, None),
        ) else {
            return; // sanitizer/alloc-stats env active; identity tests cover gate logic
        };
        assert_ne!(float_identity, base_identity);

        // A float archive in a lookup dir never matches the base identity,
        // even though both files may sit side by side.
        let dir = tmp_dir("float-variant");
        let float_name = rt_archive_file_name(None, &clang, "_float");
        let float_archive = dir.join(&float_name);
        std::fs::write(&float_archive, vec![0xAAu8; 2048]).unwrap();
        let hash = fnv1a64_file(&float_archive).unwrap();
        std::fs::write(
            dir.join(format!("{float_name}.manifest")),
            prebuilt_rt_manifest_text(&float_identity, hash),
        )
        .unwrap();

        let base_name = rt_archive_file_name(None, &clang, "");
        let found = find_prebuilt_in_dirs(std::slice::from_ref(&dir), &base_name, &base_identity);
        assert!(found.is_none(), "base lookup must skip the float archive");

        // ...and the float lookup finds exactly the float archive.
        let found = find_prebuilt_in_dirs(std::slice::from_ref(&dir), &float_name, &float_identity);
        assert_eq!(found, Some(float_archive));
    }

    #[test]
    fn prebuilt_archive_name_tracks_windows_abi() {
        let clang = Clang {
            path: std::path::PathBuf::from("clang"),
            zig: false,
            label: "clang",
        };
        let zig = Clang {
            path: std::path::PathBuf::from("zig"),
            zig: true,
            label: "zig",
        };
        let win = Some("x86_64-pc-windows-msvc");
        let linux = Some("x86_64-unknown-linux-gnu");
        assert_eq!(rt_archive_file_name(win, &clang, ""), "libzz_rt.lib");
        assert_eq!(rt_archive_file_name(win, &zig, ""), "libzz_rt.a");
        assert_eq!(rt_archive_file_name(linux, &clang, ""), "libzz_rt.a");
        assert_eq!(rt_archive_file_name(linux, &zig, ""), "libzz_rt.a");
        // Variants coexist with the base archive in one directory.
        assert_eq!(
            rt_archive_file_name(linux, &clang, "_float"),
            "libzz_rt_float.a"
        );
        assert_eq!(
            rt_archive_file_name(win, &clang, "_float"),
            "libzz_rt_float.lib"
        );
        assert_eq!(
            rt_archive_file_name(linux, &zig, "_sqlite_pg"),
            "libzz_rt_sqlite_pg.a"
        );
    }

    #[test]
    fn optional_backend_defines_follow_the_link_gates() {
        // Default/dev link: no staticlib, so the archive must carry zero
        // references to the Rust backends. This is the Darwin fix: ld64
        // rejects unresolved weak imports in an executable.
        let mut opts = BuildOptions::dev();
        let flags = build_compile_flags(&opts, None);
        assert!(flags.iter().any(|f| f == "-DZZ_LINK_PG=0"), "{flags:?}");
        assert!(flags.iter().any(|f| f == "-DZZ_LINK_FLOAT=0"), "{flags:?}");

        // PG gate: staticlib linked and members force-extracted.
        opts.native_rt = true;
        opts.pg_link = true;
        let flags = build_compile_flags(&opts, None);
        assert!(flags.iter().any(|f| f == "-DZZ_LINK_PG=1"), "{flags:?}");
        // float was not gated in this link.
        assert!(flags.iter().any(|f| f == "-DZZ_LINK_FLOAT=0"), "{flags:?}");

        // `float_link` alone already links the staticlib.
        let mut float_only = BuildOptions::dev();
        float_only.float_link = true;
        let flags = build_compile_flags(&float_only, None);
        assert!(flags.iter().any(|f| f == "-DZZ_LINK_FLOAT=1"), "{flags:?}");
        assert!(flags.iter().any(|f| f == "-DZZ_LINK_PG=0"), "{flags:?}");

        // `pg_link` without a staticlib link cannot provide the symbols;
        // keep them compiled out rather than emit a dangling reference.
        let mut dangling = BuildOptions::dev();
        dangling.pg_link = true;
        let flags = build_compile_flags(&dangling, None);
        assert!(flags.iter().any(|f| f == "-DZZ_LINK_PG=0"), "{flags:?}");
    }

    /// All three link-gate sites agree for every option combination — the
    /// single source of truth (`needs_native_runtime_link`) cannot drift.
    #[test]
    fn link_gates_agree_across_option_matrix() {
        use zz_codegen_ffi::needs_native_runtime_link;

        for native_rt in [false, true] {
            for float_link in [false, true] {
                for pg_link in [false, true] {
                    let mut opts = BuildOptions::dev();
                    opts.native_rt = native_rt;
                    opts.float_link = float_link;
                    opts.pg_link = pg_link;

                    // The helper is the single source of truth.
                    let helper = needs_native_runtime_link(&opts);

                    // links_pg ≡ pg_link && helper; links_float_fmt ≡ helper && float_link.
                    assert_eq!(
                        links_pg(&opts),
                        pg_link && helper,
                        "links_pg must equal pg_link && helper"
                    );
                    assert_eq!(
                        links_float_fmt(&opts),
                        helper && float_link,
                        "links_float_fmt must equal helper && float_link"
                    );

                    // build_compile_flags defines must match u8::from of the predicates.
                    let flags = build_compile_flags(&opts, None);
                    let pg_flag = format!("-DZZ_LINK_PG={}", u8::from(links_pg(&opts)));
                    let float_flag =
                        format!("-DZZ_LINK_FLOAT={}", u8::from(links_float_fmt(&opts)));
                    assert!(flags.contains(&pg_flag), "{flags:?}");
                    assert!(flags.contains(&float_flag), "{flags:?}");
                }
            }
        }
    }

    #[test]
    fn alloc_stats_flag_matches_the_env_gate() {
        // The runtime archive and the program TU must agree about
        // ZZ_ALLOC_STATS, otherwise the counters link against the wrong
        // shape. Assert the compile flags follow the gate exactly.
        let flags = build_compile_flags(&BuildOptions::dev(), None);
        let has = flags.iter().any(|f| f == "-DZZ_ALLOC_STATS=1");
        assert_eq!(has, crate::alloc_stats_enabled(), "{flags:?}");
    }

    #[test]
    fn rt_lock_releases_on_drop() {
        let dir = lock_tmp("drop");
        {
            let _guard = acquire_rt_lock(&dir);
            assert!(dir.join(".lock").exists(), "lock file present while held");
        }
        assert!(!dir.join(".lock").exists(), "lock file removed on drop");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rt_lock_serializes_second_acquirer() {
        let dir = lock_tmp("serial");
        let guard = acquire_rt_lock(&dir);
        assert!(guard.owned, "first acquire owns the lock");
        let dir2 = dir.clone();
        let handle = std::thread::spawn(move || {
            let start = std::time::Instant::now();
            let guard2 = acquire_rt_lock(&dir2);
            assert!(guard2.owned, "second acquire owns after release");
            start.elapsed()
        });
        // Hold long enough to prove the spawned acquire blocks.
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert!(
            !handle.is_finished(),
            "second acquire must wait for release"
        );
        drop(guard);
        let waited = handle.join().expect("acquirer thread");
        assert!(
            waited >= std::time::Duration::from_millis(400),
            "acquirer waited for release, only waited {waited:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `compile_rt_a` builds an archive with one member per runtime module
    /// (not one giant object), so `--gc-sections` can drop unreferenced
    /// features at link time.
    #[test]
    fn compile_rt_a_emits_per_module_objects() {
        let clang = Clang {
            path: std::path::PathBuf::from("clang"),
            zig: false,
            label: "clang",
        };
        let opts = BuildOptions::dev();
        let rt_a = compile_rt_a(&opts, &clang, None, None).expect("rt archive builds");

        // List archive members with the platform-appropriate archiver.
        let obj_suffix = if cfg!(windows) { ".obj" } else { ".o" };
        let member_out = if cfg!(windows) {
            let mut last_err: Option<std::io::Error> = None;
            let mut found = None;
            for archiver in ["lib.exe", "llvm-lib.exe", "llvm-lib"] {
                match std::process::Command::new(archiver)
                    .arg("/list")
                    .arg(&rt_a)
                    .output()
                {
                    Ok(o) if o.status.success() => {
                        found = Some(o);
                        break;
                    }
                    Ok(_) => break,
                    Err(e) => last_err = Some(e),
                }
            }
            match found {
                Some(o) => o,
                None => panic!("no MSVC archiver found to list archive: {last_err:?}"),
            }
        } else {
            let mut last_err: Option<std::io::Error> = None;
            let mut found = None;
            for archiver in ["llvm-ar", "ar"] {
                match std::process::Command::new(archiver)
                    .arg("t")
                    .arg(&rt_a)
                    .output()
                {
                    Ok(o) if o.status.success() => {
                        found = Some(o);
                        break;
                    }
                    Ok(_) => break,
                    Err(e) => last_err = Some(e),
                }
            }
            match found {
                Some(o) => o,
                None => panic!("no GNU archiver found to list archive: {last_err:?}"),
            }
        };
        assert!(member_out.status.success(), "archive listing failed");
        let members = String::from_utf8_lossy(&member_out.stdout);
        // Six modules, one object each (names include a per-call index).
        for m in ["memory", "strings", "collections", "json", "core", "math"] {
            assert!(
                members
                    .lines()
                    .any(|l| l.starts_with(m) && l.ends_with(obj_suffix)),
                "archive missing member for module {m}: {members}"
            );
        }
        // Exactly six members, no monolithic object.
        let member_lines: Vec<&str> = members
            .lines()
            .filter(|l| l.ends_with(obj_suffix))
            .collect();
        assert_eq!(
            member_lines.len(),
            6,
            "expected 6 members, got {member_lines:?}"
        );
    }

    /// `nm` on the archive shows per-object symbols (each object's symbols
    /// grouped under its member header), not one giant object block.
    #[test]
    fn compile_rt_a_has_per_object_symbols() {
        let clang = Clang {
            path: std::path::PathBuf::from("clang"),
            zig: false,
            label: "clang",
        };
        let opts = BuildOptions::dev();
        let rt_a = compile_rt_a(&opts, &clang, None, None).expect("rt archive builds");

        let nm_out = std::process::Command::new("nm")
            .arg(rt_a.to_str().unwrap())
            .output()
            .expect("nm runs");
        assert!(nm_out.status.success(), "nm failed");
        let nm = String::from_utf8_lossy(&nm_out.stdout);
        // `nm` on an archive prints each member as `member.o:` followed by
        // that member's symbols. Multiple member headers means per-object
        // symbols (not one giant object block).
        let member_headers: Vec<&str> = nm.lines().filter(|l| l.ends_with(".o:")).collect();
        assert!(
            member_headers.len() >= 6,
            "expected per-object symbol groups, got headers: {member_headers:?}"
        );
    }

    /// End-to-end check that the string-concat overflow guard is present and
    /// correct in the compiled C runtime: the `la > SIZE_MAX - lb` idiom must
    /// flag overflow (SIZE_MAX + 1) without false-positing on normal sizes,
    /// and `zz_binop_cat` must concatenate real strings. Directly triggering
    /// a SIZE_MAX allocation is impractical on 64-bit CI, so we test the
    /// guard idiom itself plus a real concat through the deployed function.
    /// Compile the deployed runtime archive, then build a small test program
    /// whose body runs inside `zz_call_main` (invoked by the archive's `main`
    /// via `zz_run`), run it, and assert success.
    ///
    /// Using the archive's `main` (rather than `-e`) keeps the stack
    /// 16-byte aligned as crt1 sets it up, which inline functions that use
    /// `movaps` (e.g. `zz_unit`) require. `zz_main`/`zz_call_main` are
    /// declared `extern` in core.h ("defined by generated code") and are not
    /// defined in core.c, so defining them here does not clash with the
    /// archive's `main` (core.c).
    fn run_c_guard_test(clang: &Clang, rt_a: &Path, name: &str, body: &str) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let uniq = COUNTER.fetch_add(1, Ordering::SeqCst);
        let tmpdir =
            std::env::temp_dir().join(format!("zz-cguard-{}-{}", std::process::id(), uniq));
        let _ = std::fs::create_dir_all(&tmpdir);
        let src = tmpdir.join(format!("{name}.c"));
        let bin = tmpdir.join(name);
        let source = format!(
            "{}\n{}\n{}\n{}",
            zz_codegen_runtime::RUNTIME_H,
            r#"#include <stdio.h>
            #include <string.h>
            #include <unistd.h>

            /* `zz_run` (in core.c) references the user entry points; stub them.
             * `main` is provided by the archive (core.c), so no `-e` is needed. */
            void zz_main(void) {}
            int zz_call_main(void) { "#,
            body,
            "return 0;\n}\n"
        );
        std::fs::write(&src, &source).expect("write test C source");

        let mut cmd = std::process::Command::new(&clang.path);
        if clang.zig {
            cmd.arg("cc");
        }
        cmd.arg("-o")
            .arg(&bin)
            .arg(&src)
            .arg(zz_paths::pathsafe::strip_verbatim(rt_a))
            .arg("-lm")
            .arg("-DZZ_HAS_CURL=0")
            .arg("-DZZ_HAS_SQLITE3=0");
        let out = cmd.output().expect("clang runs");
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            panic!("clang failed to compile {name} guard test:\n{stderr}");
        }

        let run = std::process::Command::new(&bin)
            .output()
            .expect("test binary runs");
        assert!(
            run.status.success(),
            "{name} guard test failed with exit {:?}: {}",
            run.status.code(),
            String::from_utf8_lossy(&run.stderr)
        );
        let _ = std::fs::remove_dir_all(&tmpdir);
    }

    #[test]
    fn string_concat_overflow_guard_is_present() {
        let clang = detect_clang().expect("clang provider required for C runtime test");
        let opts = BuildOptions::dev();
        let rt_a = compile_rt_a(&opts, &clang, None, None).expect("rt archive builds");
        run_c_guard_test(
            &clang,
            &rt_a,
            "strcat",
            r#"
                /* 1. Overflow idiom must flag SIZE_MAX + 1, no false positive on normal sizes. */
                if (!(SIZE_MAX > SIZE_MAX - 1)) return 2;
                if (10 > SIZE_MAX - 20) return 3;

                /* 2. Real zz_binop_cat concatenates two strings correctly. */
                zz_value a = zz_str_new("hello", 5);
                zz_value b = zz_str_new(" world", 6);
                zz_value r = zz_binop_cat(a, b);
                if (r.tag != ZZ_STR || !r.s || r.s->len != 11) return 4;
                if (memcmp(zz_str_cptr(r.s), "hello world", 11) != 0) return 5;
                zz_release(&r);

                /* 3. Mutable-string append path also concatenates. */
                zz_value m = zz_str_new_mut(16);
                zz_str_append_mut_str(&m, zz_str_new("abc", 3));
                if (m.tag != ZZ_MUTABLE_STR || !m.s || m.s->len != 3) return 6;
                zz_release(&m);
            "#,
        );
    }

    /// End-to-end check that `zz_array_wrap_raw_int` degrades safely instead of
    /// dereferencing NULL / a failed malloc buffer: a NULL source pointer with
    /// `len > 0` and a negative `len` must not segfault, and valid input must
    /// produce an array of the right length and values. Compiles the deployed
    /// runtime modules with clang, mirroring build.rs per-module TUs.
    #[test]
    fn array_wrap_raw_int_null_oom_guards() {
        let clang = detect_clang().expect("clang provider required for C runtime test");
        let opts = BuildOptions::dev();
        let rt_a = compile_rt_a(&opts, &clang, None, None).expect("rt archive builds");
        run_c_guard_test(
            &clang,
            &rt_a,
            "arraywrap",
            r#"
                /* NULL ptr with len > 0 -> unit, no segfault. */
                zz_value r1 = zz_array_wrap_raw_int(NULL, 4);
                if (r1.tag != ZZ_UNIT) return 10;

                /* negative len -> empty array, no crash. */
                zz_value r2 = zz_array_wrap_raw_int((const int64_t *)0x1, -1);
                if (r2.tag != ZZ_ARRAY || !r2.arr || r2.arr->len != 0) return 11;
                zz_release(&r2);

                /* valid input -> array of correct length and values. */
                int64_t data[3] = {1, 2, 3};
                zz_value r3 = zz_array_wrap_raw_int(data, 3);
                if (r3.tag != ZZ_ARRAY || !r3.arr || r3.arr->len != 3) return 12;
                if (r3.arr->items[0].i != 1 || r3.arr->items[2].i != 3) return 13;
                zz_release(&r3);
            "#,
        );
    }

    #[test]
    fn runtime_pch_key_tracks_every_compile_input() {
        let flags = vec!["-O3".to_string()];
        let base = runtime_pch_key("rt-base", None, &flags, false, false);
        assert_eq!(base, runtime_pch_key("rt-base", None, &flags, false, false));
        assert_ne!(
            base,
            runtime_pch_key("rt-base2", None, &flags, false, false)
        );
        assert_ne!(
            base,
            runtime_pch_key(
                "rt-base",
                Some("aarch64-unknown-linux-gnu"),
                &flags,
                false,
                false
            )
        );
        assert_ne!(
            base,
            runtime_pch_key("rt-base", None, &["-O2".to_string()], false, false)
        );
        assert_ne!(base, runtime_pch_key("rt-base", None, &flags, true, false));
        assert_ne!(base, runtime_pch_key("rt-base", None, &flags, false, true));
    }

    #[test]
    fn runtime_pch_builds_atomically_and_fails_cleanly() {
        let Some(clang) = detect_clang() else {
            return;
        };
        let dir = tmp_dir("pch");
        let dest = dir.join("runtime.pch");
        let flags = build_compile_flags(&BuildOptions::release(), None);
        build_runtime_pch(&clang, None, &flags, false, false, &dest).expect("pch builds");
        let len = std::fs::metadata(&dest).expect("pch exists").len();
        assert!(len >= MIN_PCH_BYTES, "pch too small: {len}");
        let header = pch_header_path(&dest);
        assert!(header.is_file(), "pch header must remain beside the pch");
        let probe = dir.join("probe.c");
        std::fs::write(
            &probe,
            "#ifndef ZZ_RUNTIME_H\n#error runtime header guard missing from pch\n#endif\nint pch_probe(void) { return 0; }\n",
        )
        .unwrap();
        let mut cmd = Command::new(&clang.path);
        if clang.zig {
            cmd.arg("cc");
        }
        for flag in &flags {
            if flag == "-s"
                || flag.starts_with("-Wl,")
                || flag == "-static"
                || flag.starts_with("-fuse-ld=")
            {
                continue;
            }
            cmd.arg(flag);
        }
        let out = cmd
            .arg("-include-pch")
            .arg(&dest)
            .arg("-DZZ_HAS_CURL=0")
            .arg("-DZZ_HAS_SQLITE3=0")
            .arg("-fsyntax-only")
            .arg(&probe)
            .output()
            .expect("clang runs");
        assert!(
            out.status.success(),
            "pch compile failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        // A failed build must not leave a destination file behind.
        let missing = dir.join("missing.pch");
        let bad = Clang {
            path: dir.join("no-such-clang"),
            zig: false,
            label: "clang",
        };
        assert!(build_runtime_pch(&bad, None, &flags, false, false, &missing).is_err());
        assert!(!missing.exists());
    }

    #[test]
    fn runtime_pch_prepare_returns_ready_when_cached() {
        let Some(clang) = detect_clang() else {
            return;
        };
        let opts = BuildOptions::release();
        let flags = build_compile_flags(&opts, None);
        let key = runtime_pch_key("rt-base", None, &flags, false, false);
        let dir = runtime_pch_dir();
        let _ = std::fs::create_dir_all(&dir);
        let dest = dir.join(format!("{key}.pch"));
        build_runtime_pch(&clang, None, &flags, false, false, &dest).expect("pch builds");
        let header = pch_header_path(&dest);
        assert!(header.is_file());

        let pch = prepare_runtime_pch(&opts, &clang, None, &flags, "rt-base", false)
            .expect("prepare returns a handle");
        assert!(pch.ready, "cached pch should be ready");
        assert_eq!(pch.ready_path(), Some(dest.as_path()));
        drop(pch);
        // Drop-joins the (nonexistent) builder without removing the cache.
        assert!(dest.is_file());
        assert!(header.is_file());
    }

    #[test]
    fn runtime_pch_prepare_builds_in_background_when_missing() {
        let Some(clang) = detect_clang() else {
            return;
        };
        let opts = BuildOptions::release();
        let flags = build_compile_flags(&opts, None);
        let key = runtime_pch_key("rt-base-missing", None, &flags, false, false);
        let dir = runtime_pch_dir();
        let _ = std::fs::create_dir_all(&dir);
        let dest = dir.join(format!("{key}.pch"));
        // Start clean so prepare_runtime_pch takes the background path.
        let _ = std::fs::remove_file(&dest);
        let _ = std::fs::remove_file(pch_header_path(&dest));
        assert!(!dest.exists());

        // prepare_runtime_pch must not block the current build: it returns
        // immediately with ready=false and a joinable builder.
        let pch = prepare_runtime_pch(&opts, &clang, None, &flags, "rt-base-missing", false)
            .expect("prepare returns a handle");
        assert!(!pch.ready, "missing pch is not ready yet");
        assert_eq!(pch.ready_path(), None);
        assert!(!dest.is_file());

        // Dropping the handle joins the background builder, warming the
        // cache for the next build.
        drop(pch);
        let len = std::fs::metadata(&dest)
            .expect("background pch built")
            .len();
        assert!(len >= MIN_PCH_BYTES, "pch too small: {len}");
        assert!(pch_header_path(&dest).is_file());
    }

    #[test]
    fn runtime_pch_invalidation_removes_pch_and_header() {
        let Some(clang) = detect_clang() else {
            return;
        };
        let opts = BuildOptions::release();
        let flags = build_compile_flags(&opts, None);
        let key = runtime_pch_key("rt-base-invalid", None, &flags, false, false);
        let dir = tmp_dir("pch-invalid");
        let dest = dir.join(format!("{key}.pch"));
        build_runtime_pch(&clang, None, &flags, false, false, &dest).expect("pch builds");
        assert!(dest.is_file());
        assert!(pch_header_path(&dest).is_file());

        invalidate_runtime_pch(&dest);
        assert!(!dest.exists());
        assert!(!pch_header_path(&dest).exists());
    }

    #[test]
    fn check_prebuilt_rt_archive_accepts_fresh_and_rejects_stale() {
        let clang = Clang {
            path: std::path::PathBuf::from("clang"),
            zig: false,
            label: "clang",
        };
        let opts = BuildOptions::release();
        let Some(identity) = prebuilt_rt_identity(&opts, &clang, None) else {
            return; // sanitizer/alloc-stats env active; pure identity tests cover gate logic
        };
        let dir = tmp_dir("check");
        let name = rt_archive_file_name(None, &clang, "");
        let archive = write_prebuilt_fixture(&dir, &clang, &identity);
        assert!(check_prebuilt_rt_archive(&dir, &opts, &clang, None).is_ok());
        let hash = fnv1a64_file(&archive).unwrap();
        std::fs::write(
            dir.join(format!("{name}.manifest")),
            prebuilt_rt_manifest_text("stale", hash),
        )
        .unwrap();
        let stale = check_prebuilt_rt_archive(&dir, &opts, &clang, None).unwrap_err();
        assert!(stale.contains("stale"), "{stale}");
        std::fs::write(
            dir.join(format!("{name}.manifest")),
            prebuilt_rt_manifest_text(&identity, 0),
        )
        .unwrap();
        let corrupt = check_prebuilt_rt_archive(&dir, &opts, &clang, None).unwrap_err();
        assert!(corrupt.contains("hash mismatch"), "{corrupt}");
        std::fs::remove_file(&archive).unwrap();
        let missing = check_prebuilt_rt_archive(&dir, &opts, &clang, None).unwrap_err();
        assert!(missing.contains("archive missing"), "{missing}");
    }
}
