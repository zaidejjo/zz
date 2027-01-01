//! C compilation: turn generated C source into a native binary.
//!
//! Single-backend model: Clang everywhere (system `clang`, or `zig cc` as
//! the provider). One flag set for dev inspection (`-O0 -g`) and one for
//! release (`-O3 -flto=thin`, ThinLTO always). Cross-compilation goes
//! through `--target=<triple>`; the host toolchain is never required to
//! match the target.
//!
//! Cross edge-case rules (enforced by [`validate`]):
//! - `-march=native` is host-only: dropped whenever `--target` is present.
//! - `--pgo` with a foreign `--target` is rejected.
//! - `--static` on macOS (`apple-darwin`) targets is rejected.
//! - cross builds link with `-fuse-ld=lld`; Windows triples link `ws2_32`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Removes a temp directory on drop, ignoring errors. Used to guarantee
/// `zz-build-*` / `zz-units-*` scratch dirs are reaped even when clang
/// fails mid-build and the function returns early.
struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Keep at most this many failed-C artifact directories.
const KEEP_FAILED_C_DIRS: usize = 20;

fn failed_c_disabled() -> bool {
    let Some(v) = zz_paths::paths::env_var_os("ZZ_KEEP_FAILED_C") else {
        return false;
    };
    let v = v.to_string_lossy();
    v == "0" || v.eq_ignore_ascii_case("false")
}

fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=,+@%".contains(c))
    {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// Shell-quoted clang invocation saved as `cmd.txt` for a failed build.
pub(crate) fn command_line(cmd: &Command) -> String {
    let mut line = shell_quote(&cmd.get_program().to_string_lossy());
    for arg in cmd.get_args() {
        line.push(' ');
        line.push_str(&shell_quote(&arg.to_string_lossy()));
    }
    line.push('\n');
    line
}

fn prune_failed_c_dirs(root: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut dirs: Vec<(std::time::SystemTime, std::ffi::OsString, PathBuf)> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .map(|e| {
            let modified = e
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            (modified, e.file_name(), e.path())
        })
        .collect();
    if dirs.len() <= keep {
        return;
    }
    dirs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let remove = dirs.len() - keep;
    for (_, _, path) in dirs.into_iter().take(remove) {
        let _ = std::fs::remove_dir_all(path);
    }
}

/// Copy failing generated C files, the clang command, and stderr into
/// `$ZZ_HOME/errors/<timestamp>-<pid>/`. Returns the directory path, or
/// `None` when `ZZ_KEEP_FAILED_C=0` or nothing could be preserved.
pub(crate) fn preserve_failed_c(
    c_files: &[PathBuf],
    cmd_line: &str,
    stderr: &str,
) -> Option<PathBuf> {
    if failed_c_disabled() {
        return None;
    }
    let root = zz_paths::paths::zz_home().join("errors");
    std::fs::create_dir_all(&root).ok()?;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let pid = std::process::id();
    let mut dir = root.join(format!("{ts}-{pid}"));
    if dir.exists() {
        for n in 1u32.. {
            let candidate = root.join(format!("{ts}-{pid}-{n}"));
            if !candidate.exists() {
                dir = candidate;
                break;
            }
        }
    }
    std::fs::create_dir_all(&dir).ok()?;
    let mut copied = false;
    for file in c_files {
        let Some(name) = file.file_name() else {
            continue;
        };
        if std::fs::copy(file, dir.join(name)).is_ok() {
            copied = true;
        }
    }
    if !copied {
        let _ = std::fs::remove_dir_all(&dir);
        return None;
    }
    let _ = std::fs::write(dir.join("cmd.txt"), cmd_line);
    let _ = std::fs::write(dir.join("stderr.txt"), stderr);
    prune_failed_c_dirs(&root, KEEP_FAILED_C_DIRS);
    Some(dir)
}

/// Build the `CompileFailed` error, appending the preserved-C path when
/// one was saved.
pub(crate) fn compile_failed_error(stderr: String, saved: Option<PathBuf>) -> BuildError {
    let stderr = match saved {
        Some(dir) => format!(
            "{stderr}\n\nfailing generated C preserved in: {}\n\
             (set ZZ_KEEP_FAILED_C=0 to disable)",
            dir.display()
        ),
        None => stderr,
    };
    BuildError::CompileFailed { stderr }
}

pub mod cache;

pub use zz_codegen_types::*;

/// Pinned Clang major version from `ZZ_CLANG_VERSION` (e.g. `19` → probe
/// `clang-19` first). Set in CI so every sanitizer/bench build uses one
/// logged toolchain; unset locally (any detected provider works).
/// Returns the raw value when non-empty; callers validate the shape.
pub fn clang_pin() -> Option<String> {
    zz_paths::paths::env_var_os("ZZ_CLANG_VERSION")
        .map(|v| v.to_string_lossy().trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Sanitizer list from `ZZ_SANITIZE` (comma-separated, allowlist:
/// `address`, `undefined`), e.g. `address,undefined`. Empty/unset =
/// no sanitizers. Unknown tokens are dropped with a stderr warning.
/// When `ZZ_SANITIZE_STRICT=1`, unknown tokens cause an exit(1) so CI
/// catches typos instead of silently building without the sanitizer.
pub fn sanitize_list() -> Vec<String> {
    const ALLOWED: &[&str] = &["address", "undefined"];
    let raw = std::env::var("ZZ_SANITIZE").unwrap_or_default();
    let strict = std::env::var("ZZ_SANITIZE_STRICT")
        .map(|v| v == "1")
        .unwrap_or(false);
    let mut out = Vec::new();
    for tok in raw.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        if ALLOWED.contains(&tok) {
            if !out.iter().any(|t: &String| t == tok) {
                out.push(tok.to_string());
            }
        } else if strict {
            eprintln!(
                "zz: error: unknown sanitizer `{tok}` in ZZ_SANITIZE (want address,undefined); \
                 set ZZ_SANITIZE_STRICT=0 to disable strict mode"
            );
            std::process::exit(1);
        } else {
            eprintln!("zz: warning: ignoring unknown sanitizer `{tok}` (want address,undefined)");
        }
    }
    out
}

/// Extra C flags implied by [`sanitize_list`]: instrument + halt on any
/// report (UBSan recovers by default — without
/// `-fno-sanitize-recover=all` violations would print and continue with
/// exit 0, silently passing the leg).
pub fn sanitize_flags() -> Vec<String> {
    let list = sanitize_list();
    if list.is_empty() {
        return Vec::new();
    }
    vec![
        format!("-fsanitize={}", list.join(",")),
        "-fno-sanitize-recover=all".to_string(),
        // Symbolized, frame-pointer-complete traces.
        "-fno-omit-frame-pointer".to_string(),
        "-g".to_string(),
    ]
}

/// True when the `ZZ_ALLOC_STATS` environment variable requests the
/// runtime allocation counters (`ZZ_ALLOC_STATS=1`). The flag is passed to
/// both the program and the cached runtime archive (and hashed into the
/// archive cache key), so toggling it never reuses the other build's
/// objects.
pub fn alloc_stats_enabled() -> bool {
    std::env::var("ZZ_ALLOC_STATS")
        .map(|v| v == "1")
        .unwrap_or(false)
}

/// Extra C flags implied by [`alloc_stats_enabled`]: compile the runtime
/// counters in instead of out.
pub fn alloc_stats_flags() -> Vec<String> {
    if alloc_stats_enabled() {
        vec!["-DZZ_ALLOC_STATS=1".to_string()]
    } else {
        Vec::new()
    }
}

/// Probe whether fully-static linking works with `clang` (static
/// `libcurl`/`libsqlite3` present). Only the libraries the program
/// actually needs are probed: with conditional linking, programs that
/// neither fetch nor query need no static syslibs at all. Used to
/// downgrade a *default* static build to dynamic with a note instead of
/// failing it on machines without the static system libraries. Results
/// are cached per provider + lib set; a probe that cannot run fails open
/// (proceed static — the real link surfaces any problem).
pub fn static_syslibs_available(clang: &Clang) -> bool {
    static_syslibs_available_for(clang, true, true)
}

/// [`static_syslibs_available`] scoped to the program's actual needs.
/// `need_curl`/`need_sqlite` come from lowering (`curl_link`/
/// `sqlite_link`); when neither is needed the probe trivially passes.
pub fn static_syslibs_available_for(clang: &Clang, need_curl: bool, need_sqlite: bool) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    let key = format!(
        "{}:{}:{need_curl}:{need_sqlite}",
        clang.path.display(),
        clang.zig
    );
    if let Some(hit) = CACHE
        .get_or_init(Mutex::default)
        .lock()
        .ok()
        .and_then(|m| m.get(&key).copied())
    {
        return hit;
    }
    let ok = static_syslibs_probe(clang, need_curl, need_sqlite);
    if let Some(mut m) = CACHE.get().and_then(|c| c.lock().ok()) {
        m.insert(key, ok);
    }
    ok
}

fn static_syslibs_probe(clang: &Clang, need_curl: bool, need_sqlite: bool) -> bool {
    if !need_curl && !need_sqlite {
        return true;
    }
    use std::sync::atomic::{AtomicU64, Ordering};
    static PROBE_COUNTER: AtomicU64 = AtomicU64::new(0);
    let uniq = PROBE_COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = zz_paths::paths::zz_temp_dir().join(format!(
        "zz-static-probe-{}-{}",
        std::process::id(),
        uniq
    ));
    if std::fs::create_dir_all(&dir).is_err() {
        return true;
    }
    let out = dir.join("probe");
    let mut cmd = std::process::Command::new(&clang.path);
    if clang.zig {
        cmd.arg("cc");
    }
    // Empty TU + `-static` + needed system libs: succeeds only when the
    // static archives exist in the linker search path.
    cmd.arg("-static");
    if need_curl {
        cmd.arg("-lcurl");
    }
    if need_sqlite {
        cmd.arg("-lsqlite3");
    }
    let r = cmd
        .arg("-o")
        .arg(&out)
        .arg("-x")
        .arg("c")
        .arg("/dev/null")
        .output();
    let _ = std::fs::remove_dir_all(&dir);
    match r {
        Ok(o) => o.status.success(),
        Err(_) => true,
    }
}

/// Probe whether `sqlite3.h` compiles — the only thing the sqlite runtime
/// archive variants need at emit time (they are compiled + archived, never
/// linked). At link time the `sqlite3_*` symbols resolve from the Rust
/// staticlib's bundled sqlite, so no system libsqlite3 is required.
/// Fail-closed: without the header the variant cannot be compiled.
pub fn sqlite_header_available(clang: &Clang) -> bool {
    use std::sync::atomic::{AtomicU64, Ordering};
    static PROBE_COUNTER: AtomicU64 = AtomicU64::new(0);
    let uniq = PROBE_COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = zz_paths::paths::zz_temp_dir().join(format!(
        "zz-sqlite-probe-{}-{}",
        std::process::id(),
        uniq
    ));
    if std::fs::create_dir_all(&dir).is_err() {
        return false;
    }
    let mut cmd = Command::new(&clang.path);
    if clang.zig {
        cmd.arg("cc");
    }
    let r = cmd
        .arg("-fsyntax-only")
        .arg("-include")
        .arg("sqlite3.h")
        .arg("-x")
        .arg("c")
        .arg("/dev/null")
        .output();
    let _ = std::fs::remove_dir_all(&dir);
    matches!(r, Ok(o) if o.status.success())
}

/// Managed Zig toolchain root: `~/.zz/toolchain` (override with
/// `ZZ_TOOLCHAIN_ROOT`, used by hermetic tests). Layout:
/// `versions/<semver>/` holds one extracted Zig release (the `zig`
/// binary plus its adjacent `lib/`); a `pin` file names the active
/// version. Written by `zz toolchain install`; read here so builds and
/// the runtime-archive cache follow the pin.
pub fn toolchain_root() -> PathBuf {
    if let Some(root) = zz_paths::paths::env_var_os("ZZ_TOOLCHAIN_ROOT") {
        if !root.is_empty() {
            return PathBuf::from(root);
        }
    }
    toolchain_home_dir()
        .unwrap_or_else(|| std::env::temp_dir().join("zz"))
        .join(".zz")
        .join("toolchain")
}

fn toolchain_home_dir() -> Option<PathBuf> {
    zz_paths::paths::env_home_dir()
}

/// Pinned Zig version (`versions/<pin>/`), if `zz toolchain install` (or
/// `zz toolchain use`) recorded one. The file holds `X.Y.Z` plus a
/// trailing newline; anything unparseable is treated as unpinned.
pub fn toolchain_pin() -> Option<String> {
    let pin = std::fs::read_to_string(toolchain_root().join("pin")).ok()?;
    let pin = pin.trim().to_string();
    if pin.is_empty()
        || !pin.bytes().any(|b| b.is_ascii_alphanumeric())
        || !pin.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.')
    {
        return None;
    }
    Some(pin)
}

/// Path to the managed `zig` binary for the pinned version, when the
/// install is present and executable. Returns `None` when unpinned,
/// incompletely installed, or not executable (falls back to PATH probing).
/// Honors `ZZ_TEST_HIDE_CLANG` like [`detect_clang_with`].
pub fn managed_zig_path() -> Option<PathBuf> {
    if zz_paths::paths::env_var_os("ZZ_TEST_HIDE_CLANG").is_some() {
        return None;
    }
    let pin = toolchain_pin()?;
    let exe = if cfg!(windows) { "zig.exe" } else { "zig" };
    let path = toolchain_root().join("versions").join(&pin).join(exe);
    if !path.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::metadata(&path)
            .map(|m| m.permissions().mode() & 0o111 == 0)
            .unwrap_or(true)
        {
            return None;
        }
    }
    Some(path)
}

/// Bundled Zig shipping next to the `zz` binary in release zips
/// (`dist/zig` alongside `dist/zz`). Preferred over PATH zig so release
/// users need no system C compiler at all.
pub fn bundled_zig_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    zig_bundle_in(dir)
}

/// The `zig` binary in `dir`, when the bundle is complete.
///
/// Zig resolves `std`/libc from `<exe_dir>/lib`, so a zip that ships only
/// the executable fails every AOT build with
/// `unable to load "std.zig": FileNotFound`. Treating an incomplete
/// bundle as absent falls back to a PATH clang/zig instead of breaking
/// builds that used to work.
fn zig_bundle_in(dir: &Path) -> Option<PathBuf> {
    let exe_name = if cfg!(windows) { "zig.exe" } else { "zig" };
    let path = dir.join(exe_name);
    if !path.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::metadata(&path)
            .map(|m| m.permissions().mode() & 0o111 == 0)
            .unwrap_or(true)
        {
            return None;
        }
    }
    // `lib/std/std.zig` is the marker for a complete Zig distribution; the
    // release zips merge the Zig tree's `lib/` with the prebuilt runtime.
    if !dir.join("lib").join("std").join("std.zig").is_file() {
        return None;
    }
    Some(path)
}

/// Probe PATH for a Clang provider.
///
/// Order: managed `zig` (an explicit `zz toolchain install` pin always
/// wins), then `clang`, `clang-23`, `clang-22`, then PATH `zig`. Test hook: when the
/// environment variable `ZZ_TEST_HIDE_CLANG` is set, detection pretends
/// nothing is installed (used by the missing-toolchain fallback tests).
pub fn detect_clang() -> Option<Clang> {
    detect_clang_with(ClangProvider::Any)
}

/// Probe PATH for a Clang provider, honoring a `--cc` preference.
pub fn detect_clang_with(provider: ClangProvider) -> Option<Clang> {
    if zz_paths::paths::env_var_os("ZZ_TEST_HIDE_CLANG").is_some() {
        return None;
    }
    // `ZZ_CC_FORCE=zig` / `ZZ_CC_FORCE=clang` forces a provider for CI
    // provider lanes. Only applies when no explicit `--cc` was given
    // (provider == Any), so explicit `--cc` choices always win.
    let provider = if provider == ClangProvider::Any {
        match std::env::var_os("ZZ_CC_FORCE")
            .map(|v| v.to_string_lossy().trim().to_string())
            .as_deref()
        {
            Some("zig") => ClangProvider::Zig,
            Some("clang") => ClangProvider::Clang,
            _ => ClangProvider::Any,
        }
    } else {
        provider
    };
    let allow_clang = matches!(provider, ClangProvider::Any | ClangProvider::Clang);
    let allow_zig = matches!(provider, ClangProvider::Any | ClangProvider::Zig);
    // Pinned version wins when present (`ZZ_CLANG_VERSION=19` probes
    // `clang-19` first). Missing pin falls back to the normal order with
    // a warning — the sanitizer test asserts the match, so CI stays
    // strict while local builds never break over env leakage.
    if allow_clang {
        if let Some(pin) = clang_pin() {
            let name = format!("clang-{pin}");
            if let Some(path) = which(&name) {
                return Some(Clang {
                    path,
                    zig: false,
                    label: "clang",
                });
            }
            eprintln!("zz: warning: pinned clang `{name}` not found; falling back");
        }
    }
    // Explicit opt-in wins: a pinned managed toolchain outranks everything
    // on PATH (`--cc=clang` / `--cc=zig` still force their provider).
    if provider == ClangProvider::Any {
        if let Some(path) = managed_zig_path() {
            return Some(Clang {
                path,
                zig: true,
                label: "zig cc",
            });
        }
        // Bundled zig shipping with the release zip: no system clang
        // needed for end users.
        if let Some(path) = bundled_zig_path() {
            return Some(Clang {
                path,
                zig: true,
                label: "bundled zig cc",
            });
        }
    }
    if allow_clang {
        for name in ["clang", "clang-23", "clang-22"] {
            if let Some(path) = which(name) {
                return Some(Clang {
                    path,
                    zig: false,
                    label: "clang",
                });
            }
        }
    }
    if allow_zig {
        if let Some(path) = managed_zig_path()
            .or_else(bundled_zig_path)
            .or_else(|| which("zig"))
        {
            return Some(Clang {
                path,
                zig: true,
                label: "zig cc",
            });
        }
    }
    None
}

fn which(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{name}.exe"));
            if is_executable(&exe) {
                return Some(exe);
            }
        }
    }
    None
}

/// True when `p` is an executable file: present, non-empty, and (on Unix)
/// carrying at least one execute bit. Prevents accepting a non-executable
/// file named `zig`/`clang` on PATH that would fail at exec time.
fn is_executable(p: &Path) -> bool {
    let Ok(meta) = p.metadata() else {
        return false;
    };
    if !meta.is_file() || meta.len() == 0 {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Normalized `(arch, os)` pair for triple comparison.
///
/// Aliases are folded so `x86_64-pc-linux-gnu` and
/// `x86_64-unknown-linux-gnu` (or an explicit `--target` repeating the
/// host) compare equal instead of tripping the PGO-cross guard.
fn norm_triple(triple: &str) -> (String, String) {
    let t = triple.to_lowercase();
    let arch = t
        .split('-')
        .next()
        .unwrap_or("")
        .replace("amd64", "x86_64")
        .replace("arm64", "aarch64");
    let os = if t.contains("windows") || t.contains("win32") || t.contains("msvc") {
        "windows".to_string()
    } else if t.contains("darwin") || t.contains("macos") || t.contains("apple") {
        "macos".to_string()
    } else if t.contains("linux") {
        "linux".to_string()
    } else {
        t.clone()
    };
    (arch, os)
}

/// Host triple, e.g. `x86_64-unknown-linux-gnu`.
///
/// Prefers `rustc -vV` (`host: <triple>`); falls back to
/// `std::env::consts` mapping when rustc is unavailable.
pub fn host_triple() -> String {
    if let Ok(out) = Command::new("rustc").arg("-vV").output() {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                if let Some(host) = line.strip_prefix("host: ") {
                    let host = host.trim().to_string();
                    if !host.is_empty() {
                        return host;
                    }
                }
            }
        }
    }
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "aarch64",
        "arm" => "arm",
        "x86" => "i686",
        "riscv64" => "riscv64",
        other => other,
    };
    let os = match std::env::consts::OS {
        "linux" => "unknown-linux-gnu",
        "macos" => "apple-darwin",
        "windows" => "pc-windows-msvc",
        other => other,
    };
    format!("{arch}-{os}")
}

/// True when `target` names a macOS/Apple triple.
pub fn is_macos_target(target: &str) -> bool {
    norm_triple(target).1 == "macos"
}

/// True when `target` names a Windows triple.
pub fn is_windows_target(target: &str) -> bool {
    norm_triple(target).1 == "windows"
}

/// True when `target` differs from the host (arch or OS).
fn is_foreign_target(target: &str) -> bool {
    norm_triple(target) != norm_triple(&host_triple())
}

/// Enforce the cross-compilation edge-case rules.
///
/// - `--pgo` + foreign `--target` → [`BuildError::PgoCross`].
/// - `--static` on a macOS target (or macOS host without `--target`) →
///   [`BuildError::StaticMacos`].
/// - `ZZ_SANITIZE` with `--static`, `--full` (full LTO), or `zig cc`
///   provider → [`BuildError::SanitizerUnsupported`] (ASan/UBSan link
///   against unresolved runtime symbols in those modes; `--dynamic`/thin
///   LTO + `clang` works).
pub fn validate(
    opts: &BuildOptions,
    target: Option<&str>,
    provider: ClangProvider,
) -> Result<(), BuildError> {
    if opts.pgo != PgoMode::None {
        if let Some(t) = target {
            if is_foreign_target(t) {
                return Err(BuildError::PgoCross);
            }
        }
        // zig cc accepts -fprofile-generate/-fprofile-instr-generate for
        // clang compatibility but does not emit LLVM profile counters, so
        // training produces zero profile data. Require system clang.
        if matches!(provider, ClangProvider::Zig) {
            return Err(BuildError::PgoRequiresClang);
        }
    }
    if opts.static_link {
        let macos = match target {
            Some(t) => is_macos_target(t),
            // Native macOS host without --target: static link of system
            // libraries is equally unsupported.
            None => cfg!(target_os = "macos"),
        };
        if macos {
            return Err(BuildError::StaticMacos);
        }
    }
    // Sanitizers: static linking and full LTO each discard/omit the ASan
    // module-ctor runtimes the instrumented program needs, and `zig cc`
    // ships its own LLVM ASan build that mismatches clang's headers.
    if !sanitize_list().is_empty() {
        if opts.static_link {
            return Err(BuildError::SanitizerUnsupported {
                reason: "static linking discards the instrumented ASan/UBSan \
                         runtime modules; use --dynamic instead"
                    .to_string(),
            });
        }
        if opts.full_lto {
            return Err(BuildError::SanitizerUnsupported {
                reason: "full LTO discards the ASan/UBSan module-ctor \
                         sections; use --release (thin LTO) or --dynamic \
                         instead"
                    .to_string(),
            });
        }
        if matches!(provider, ClangProvider::Zig) {
            return Err(BuildError::SanitizerUnsupported {
                reason: "zig cc bundles its own LLVM/ASan build which \
                         mismatches clang's sanitizer headers; use --cc clang \
                         instead"
                    .to_string(),
            });
        }
    }
    Ok(())
}

/// Render embedded assets as C byte tables plus a static initializer that
/// registers each file with the runtime embed table before `main` runs.
/// Output is appended to the generated program C (per-binary data — never
/// part of the precompiled runtime archive).
pub fn embed_c(assets: &[EmbedAsset]) -> String {
    if assets.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "\n// ---- zz --embed assets (generated) ------------------------------------\n",
    );
    for (i, a) in assets.iter().enumerate() {
        out.push_str(&format!("static const unsigned char zz_embed_{i}[] = {{"));
        for (k, b) in a.bytes.iter().enumerate() {
            if k % 12 == 0 {
                out.push('\n');
            }
            out.push_str(&format!("{b},"));
        }
        out.push_str("\n};\n");
        // C-escape the virtual path for the string literal.
        let mut esc = String::with_capacity(a.name.len() + 2);
        for c in a.name.chars() {
            match c {
                '\\' => esc.push_str("\\\\"),
                '"' => esc.push_str("\\\""),
                '\n' => esc.push_str("\\n"),
                c => esc.push(c),
            }
        }
        out.push_str(&format!(
            "static void zz_embed_init_{i}(void) __attribute__((constructor));\n\
             static void zz_embed_init_{i}(void) {{\n\
             \x20   zz_embed_register(\"{esc}\", zz_embed_{i}, sizeof(zz_embed_{i}));\n\
             }}\n"
        ));
    }
    out
}

/// Linker flag that discards unreferenced sections for the *target*
/// linker, or `None` when the platform linker has no such spelling.
///
/// ELF linkers (GNU ld, lld) take `--gc-sections`; Apple's ld64 implements
/// the same feature as `-dead_strip` and aborts on the GNU name, which
/// broke every native test on macOS. MSVC's linker always runs `/OPT:REF`
/// and clang's MSVC driver refuses `-Wl,` link args for it, so Windows
/// gets no explicit flag — per-function sections still enable COMDAT
/// folding and dead-stripping there.
fn gc_sections_link_flag(target: Option<&str>) -> Option<&'static str> {
    match target {
        Some(t) if is_windows_target(t) => None,
        Some(t) if is_macos_target(t) => Some("-Wl,-dead_strip"),
        Some(_) => Some("-Wl,--gc-sections"),
        // Host build: the flags must match the linker that will run.
        None if cfg!(windows) => None,
        None if cfg!(target_os = "macos") => Some("-Wl,-dead_strip"),
        None => Some("-Wl,--gc-sections"),
    }
}

/// The single release flag set (ThinLTO always).
///
/// Integer arithmetic is defined-wrapping (`-fwrapv`) and aliasing is
/// conservative (`-fno-strict-aliasing`) in every mode: both engines
/// specify wrap semantics and the C runtime type-puns `zz_value`, so
/// aggressive assumptions would be miscompiles, not optimizations.
/// There is deliberately NO `-ffast-math` (it folds NaN guards and
/// reassociates floats — incompatible with the specified float
/// semantics) and NO `-march=native` (host-CPU-specific codegen breaks
/// reproducible parity and benchmarks).
///
/// - cross builds add `-fuse-ld=lld`; Windows triples add `-lws2_32`.
pub fn clang_flags(opts: &BuildOptions, target: Option<&str>) -> Vec<String> {
    clang_flags_with(opts, target, true)
}

/// [`clang_flags`] with control over the *driver* target flags.
///
/// `zig cc` spells the target as `-target <triple>` (added by the caller)
/// and drives its own linker, so it must not also receive `--target=` /
/// `-fuse-ld=lld`. Every linker-facing decision (gc-sections spelling,
/// winsock, libm) still follows the real target — passing `None` there
/// made a Linux host emit `-Wl,--gc-sections` for a Mach-O target and a
/// Windows host link `-lws2_32` into Linux binaries.
pub fn clang_flags_with(
    opts: &BuildOptions,
    target: Option<&str>,
    driver_target: bool,
) -> Vec<String> {
    let mut flags: Vec<String> = Vec::new();
    // Wrapping + aliasing contract first: applies to dev and release.
    flags.push("-fwrapv".to_string());
    flags.push("-fno-strict-aliasing".to_string());
    // Strict IEEE-754 float contract: disable FMA / multiply-add contraction
    // so `a * b + c` never fuses into `fma(a, b, c)`, which would produce
    // different results than the VM's strict f64 arithmetic (e.g. pow/log
    // Taylor series). The VM does not contract, so native must not either
    // for bit-identical parity.
    flags.push("-ffp-contract=off".to_string());
    if opts.optimize {
        flags.push("-O3".to_string());
        if opts.full_lto {
            // Max-opt (`--full`): whole-program LTO. Slower links, better
            // cross-TU inlining and elimination than ThinLTO.
            flags.push("-flto=full".to_string());
        } else if opts.thin_lto {
            // ThinLTO: cross-module inlining at link time. Opt-in via --full
            // or BuildOptions with thin_lto set; default release skips it
            // for fast builds (matches Zig/Rust default release behavior).
            flags.push("-flto=thin".to_string());
        }
        // Loop/codegen tuning (FP-safe only by default: no -ffast-math,
        // see above; opt-in via relaxed_float / ZZ_RELAXED_FLOAT).
        flags.push("-funroll-loops".to_string());
        flags.push("-fomit-frame-pointer".to_string());
        // SLP (basic-block) vectorizing paired scalar recurrences (e.g. the
        // two coupled axes of a Mandelbrot iteration) emits pack/unpack
        // shuffles every iteration and is markedly slower than the scalar
        // schedule clang picks without it. Loop-level vectorization stays
        // enabled; only the SLP pass is disabled.
        flags.push("-fno-slp-vectorize".to_string());
        // Host-native codegen: `-march=native` emits AVX2/AVX-512/BMI2, etc.
        // for the CPU this build runs on. Only for host builds (no
        // `--target`) so cross-compiled/redistributed binaries stay portable
        // and never hit illegal-instruction errors on other CPUs.
        if opts.native_cpu && target.is_none() {
            flags.push("-march=native".to_string());
        }
        // Relaxed float semantics: NaN-preserving middle ground
        // (`-fno-math-errno` + `-fno-trapping-math`) — errno is never set
        // on sqrt/pow domain errors and the compiler may assume no FP
        // exception side effects, allowing reordering/speculation. NaN
        // propagation and inf handling are preserved. Off by default so the
        // specified float contract holds; opt-in via `ZZ_RELAXED_FLOAT=1`.
        // `-ffast-math` is strictly NOT included here — it folds NaN guards
        // and breaks the float contract. Cross builds (--target) keep strict
        // IEEE for bit-identical results across toolchains/CPUs.
        if opts.relaxed_float && target.is_none() {
            flags.push("-fno-math-errno".to_string());
            flags.push("-fno-trapping-math".to_string());
        }
    } else {
        flags.push("-O0".to_string());
        flags.push("-g".to_string());
    }
    if opts.strip {
        flags.push("-s".to_string());
    }
    if opts.static_link {
        flags.push("-static".to_string());
    }
    if opts.gc_sections {
        flags.push("-ffunction-sections".to_string());
        flags.push("-fdata-sections".to_string());
        if let Some(flag) = gc_sections_link_flag(target) {
            flags.push(flag.to_string());
        }
    }
    // Symbol-visibility hardening (release builds only): hide all symbols by
    // default and tell the compiler they can't be interposed at runtime.
    // This lets clang inline across TU boundaries more aggressively and
    // shrinks the dynamic symbol table / binary size. Exported entry points
    // (`main`, plugin init, FFI entrypoints) are marked `#[export_name]`
    // / `__attribute__((visibility("default")))` in the generated C so they
    // remain visible. Safe for host and cross builds alike.
    if opts.optimize {
        flags.push("-fvisibility=hidden".to_string());
        flags.push("-fno-semantic-interposition".to_string());
    }
    match opts.pgo {
        PgoMode::Generate => {
            flags.push("-fprofile-generate".to_string());
        }
        PgoMode::Use => {
            // Use a specific profdata file when one was provided (ZZ_PGO_PROFILE);
            // otherwise clang defaults to ./default.profdata next to the CWD.
            if let Some(path) = &opts.profile_path {
                flags.push(format!("-fprofile-use={}", path.display()));
            } else {
                flags.push("-fprofile-use".to_string());
            }
            flags.push("-fno-peel-loops".to_string());
        }
        PgoMode::None => {}
    }
    // Sanitizer leg (`ZZ_SANITIZE=address,undefined`): instrument +
    // halt. Appended late so `-fno-omit-frame-pointer` wins over the
    // release `-fomit-frame-pointer` above.
    flags.extend(sanitize_flags());
    // Allocation counters (`ZZ_ALLOC_STATS=1`): keeps the program TU and
    // the runtime archive in agreement about the counter symbols.
    flags.extend(alloc_stats_flags());
    if let Some(t) = target {
        if driver_target {
            flags.push(format!("--target={t}"));
            // The system linker may not understand foreign triples.
            flags.push("-fuse-ld=lld".to_string());
        }
    } else {
        // Host build: use lld when available for faster linking
        // (especially noticeable with ThinLTO/full LTO). Falls back to the
        // system linker if lld is not installed.
        if !cfg!(windows) && !cfg!(target_os = "macos") {
            flags.push("-fuse-ld=lld".to_string());
        }
    }
    // Winsock: the C runtime's net layer calls WSAStartup/socket regardless
    // of the target, and a plain host build on Windows needs the import
    // library just as much as a cross build does.
    if target.map_or(cfg!(windows), is_windows_target) {
        flags.push("-lws2_32".to_string());
    }
    flags
}

/// `zig cc` links Mach-O with its own Mach-O linker, which refuses LTO
/// outright (`error: LTO requires using LLD`) — reproduced with zig
/// 0.17.0 for `*-macos` targets; `-fuse-ld=lld` makes no difference. ELF
/// and COFF targets link through LLD and keep ThinLTO, so only Mach-O
/// drops the flags. Plain clang is untouched: its driver picks a
/// plugin-capable linker per platform.
fn strip_unsupported_lto(flags: &mut Vec<String>, zig: bool, target: Option<&str>) {
    if !zig {
        return;
    }
    if target.map_or(cfg!(target_os = "macos"), is_macos_target) {
        // Both `-flto=thin` and `-flto=full` (and a bare `-flto`) must go:
        // the compile step would otherwise emit bitcode the linker cannot
        // consume.
        flags.retain(|f| !f.starts_with("-flto"));
    }
}

/// Compile C source (already including the runtime) to a binary at
/// `output_path` using the detected Clang provider.
///
/// `target` is the `--target=<triple>` cross triple, or `None` for a
/// native host build.
pub fn build(
    source: &str,
    output_path: &Path,
    opts: BuildOptions,
    target: Option<&str>,
) -> Result<Clang, BuildError> {
    let clang = detect_clang().ok_or(BuildError::NoClang)?;
    build_with(source, output_path, opts, target, &clang)
}

/// [`build`] with an explicit provider (honors `--cc` selection).
pub fn build_with(
    source: &str,
    output_path: &Path,
    opts: BuildOptions,
    target: Option<&str>,
    clang: &Clang,
) -> Result<Clang, BuildError> {
    let provider = if clang.zig {
        ClangProvider::Zig
    } else {
        ClangProvider::Clang
    };
    validate(&opts, target, provider)?;
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let uniq = COUNTER.fetch_add(1, Ordering::SeqCst);

    // Write the source to a unique temp .c file (tests run in parallel).
    let tmpdir = TempDir(
        zz_paths::paths::zz_temp_dir().join(format!("zz-build-{}-{uniq}", std::process::id())),
    );
    std::fs::create_dir_all(&tmpdir.0)?;
    let src_path = tmpdir.0.join("prog.c");
    // Per-binary `--embed` tables ride along in the program TU (never in
    // the precompiled archive, which is shared across programs).
    let full_source = if opts.embed_assets.is_empty() {
        source.to_string()
    } else {
        format!("{source}\n{}", embed_c(&opts.embed_assets))
    };
    std::fs::write(&src_path, &full_source)?;

    // Debug aid: ZZ_DUMP_C=/some/path.c writes the generated C to that path
    // before compilation. Used by perf investigations; no production code
    // depends on it.
    if let Ok(path) = std::env::var("ZZ_DUMP_C") {
        let _ = std::fs::write(&path, &full_source);
    }

    let mut cmd = Command::new(&clang.path);
    if clang.zig {
        cmd.arg("cc");
        if let Some(t) = target {
            // zig cc takes the target as a separate `-target` flag.
            cmd.arg("-target").arg(t);
        }
    }
    // Zig gets its target through `-target`, so these flags deliberately
    // omit the clang driver's `--target=`/`-fuse-ld=lld`.
    let mut cflags = clang_flags_with(&opts, target, !clang.zig);
    strip_unsupported_lto(&mut cflags, clang.zig, target);
    for flag in &cflags {
        cmd.arg(flag);
    }
    cmd.arg("-o")
        .arg(zz_paths::pathsafe::strip_verbatim(output_path))
        .arg(&src_path);
    // libm is unconditional off Windows (archive members like float
    // binops need it regardless of position). The MSVC CRT has no `m.lib`
    // and ships the math routines in its default libraries.
    if !target.map_or(cfg!(windows), is_windows_target) {
        cmd.arg("-lm");
    }
    cmd
        // curl/sqlz: header + link deps only when the program reaches
        // those natives. Defaulting both to 1 (the pre-2026 behavior)
        // made every AOT build require dev headers even for `println`,
        // which broke out-of-box builds on Windows.
        .arg(format!("-DZZ_HAS_CURL={}", u8::from(opts.curl_link)))
        .arg(format!("-DZZ_HAS_SQLITE3={}", u8::from(opts.sqlite_link)));
    push_link_inputs(&mut cmd, &opts, target, clang, output_path)?;
    let t_cc = std::time::Instant::now();
    let out = cmd.output().map_err(BuildError::Io)?;
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if opts.float_link {
        let args: Vec<_> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        eprintln!("ZZ_DEBUG_LINK_CMD: {args:?}");
        eprintln!("ZZ_LINK_STDERR: {stderr}");
    }
    if opts.verbose {
        eprintln!("zz: timing cc_link={}ms", t_cc.elapsed().as_millis());
    }
    if !out.status.success() {
        let saved = preserve_failed_c(
            std::slice::from_ref(&src_path),
            &command_line(&cmd),
            &stderr,
        );
        return Err(compile_failed_error(stderr, saved));
    }
    Ok(clang.clone())
}

/// Result of a `clang -fsyntax-only` pass over generated C.
#[derive(Debug, Clone)]
pub struct SyntaxCheck {
    pub ok: bool,
    pub stderr: String,
}

/// Parse-check generated C with the same compiler and flags as a real
/// build (`-fsyntax-only`: no object, no link). Returns `Ok(None)` when no
/// Clang/Zig provider is installed so tests can skip gracefully.
///
/// Test/dev helper only: never called from `cargo build` or `build.rs`.
pub fn syntax_check(
    source: &str,
    opts: &BuildOptions,
    target: Option<&str>,
) -> Result<Option<SyntaxCheck>, BuildError> {
    let Some(clang) = detect_clang() else {
        return Ok(None);
    };
    syntax_check_with(source, opts, target, &clang).map(Some)
}

/// [`syntax_check`] with an explicit provider (mirrors [`build_with`]).
pub fn syntax_check_with(
    source: &str,
    opts: &BuildOptions,
    target: Option<&str>,
    clang: &Clang,
) -> Result<SyntaxCheck, BuildError> {
    let provider = if clang.zig {
        ClangProvider::Zig
    } else {
        ClangProvider::Clang
    };
    validate(opts, target, provider)?;
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let uniq = COUNTER.fetch_add(1, Ordering::SeqCst);
    let tmpdir = TempDir(
        zz_paths::paths::zz_temp_dir().join(format!("zz-syntax-{}-{uniq}", std::process::id())),
    );
    std::fs::create_dir_all(&tmpdir.0)?;
    let src_path = tmpdir.0.join("syntax.c");
    std::fs::write(&src_path, source)?;

    let mut cmd = Command::new(&clang.path);
    if clang.zig {
        cmd.arg("cc");
        if let Some(t) = target {
            cmd.arg("-target").arg(t);
        }
    }
    let mut cflags = clang_flags_with(opts, target, !clang.zig);
    strip_unsupported_lto(&mut cflags, clang.zig, target);
    for flag in &cflags {
        // Link-only flags are unused under `-fsyntax-only`; drop them so
        // the driver does not emit `-Wunused-command-line-argument` noise.
        if flag == "-s"
            || flag == "-static"
            || flag.starts_with("-Wl,")
            || flag.starts_with("-fuse-ld=")
            || flag.starts_with("-l")
        {
            continue;
        }
        cmd.arg(flag);
    }
    cmd.arg("-fsyntax-only")
        .arg(format!("-DZZ_HAS_CURL={}", u8::from(opts.curl_link)))
        .arg(format!("-DZZ_HAS_SQLITE3={}", u8::from(opts.sqlite_link)))
        .arg(&src_path);
    let out = cmd.output().map_err(BuildError::Io)?;
    Ok(SyntaxCheck {
        ok: out.status.success(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

/// Linker flag that force-extracts `symbol` from a static archive.
///
/// Must travel through `-Wl,`: `zig cc` — the compiler shipped inside the
/// release zips — does not accept a bare `-u <symbol>` and treats the
/// symbol as an input file (`error: zz_float_format_raw: unrecognized
/// file extension`), so every float-printing program failed to link for
/// users of the bundled toolchain. Clang forwards `-Wl,` verbatim to
/// whichever linker it drives; lld-link/link.exe spell the same request
/// `/INCLUDE:<sym>`, which `zig cc` rejects, so zig always gets
/// `-Wl,-u,<sym>` (lld-link understands it identically on every platform,
/// including Windows). Windows has no weak symbols, so `zz_float_format_raw`
/// is a strong reference in `strings.o` (pulled from libzz_rt.a) that must
/// be resolved from zz_native_rt.lib. A bare `/INCLUDE:<sym>` would be read
/// by clang as an input file path, not a linker flag, so it never works.
pub(crate) fn force_undef_flag(symbol: &str, target: Option<&str>, _zig: bool) -> Option<String> {
    let sym = zz_codegen_ffi::force_undef_symbol(symbol, target);
    Some(format!("-Wl,-u,{sym}"))
}

/// Shared link inputs for single-TU and multi-TU builds: precompiled
/// runtime archive, Rust native runtime, plugin artifacts, conditional
/// system libs. Object files / TU sources are added by the caller.
fn push_link_inputs(
    cmd: &mut Command,
    opts: &BuildOptions,
    target: Option<&str>,
    clang: &Clang,
    output_path: &std::path::Path,
) -> Result<(), BuildError> {
    // Precompiled C runtime archive: the runtime sources (core.c, strings.c,
    // collections.c, json.c, memory.c) are compiled once and cached. The
    // generated C only contains headers (declarations) + user code.
    //
    // Linking the archive by path (rather than `-L<dir> -lzz_rt`) keeps the
    // link valid even if the cache directory disappears in between — a
    // concurrent `zz cache clean`, or a temp home that another test removed.
    // A failure here must fail the build: the generated source is lowered
    // against the precompiled runtime, so proceeding without it can only
    // produce a nonsense link error (`Undefined symbols: _main`).
    let rt_a =
        crate::cache::ensure_rt_a(opts, clang, target).map_err(|e| BuildError::RuntimeArchive {
            reason: e.to_string(),
        })?;
    // Windows may hand us a verbatim (`\\?\`) path, which clang/zig reject;
    // strip it exactly like the previous `-L` spelling did.
    cmd.arg(zz_paths::pathsafe::strip_verbatim(&rt_a));
    // Precompiled ZZ stdlib archive: stdlib functions (factorial, gcd, lcm,
    // ...) are compiled from ZZ source to native objects and archived here.
    // The AOT linker resolves zz_math_* symbols from this archive so calls
    // to stdlib math functions compile to direct C calls instead of being
    // interpreted. Built by `cargo run -p zz_stdlib_native --release`.
    // Archive extension follows the target ABI: .lib on Windows/MSVC, .a otherwise.
    let use_lib =
        zz_codegen_ffi::target_os(target) == zz_codegen_ffi::TargetOs::Windows && !clang.zig;
    let stdlib_ext = if use_lib { "lib" } else { "a" };
    if let Some(manifest_dir) = option_env!("CARGO_MANIFEST_DIR") {
        let stdlib_a = Path::new(manifest_dir)
            .parent()
            .unwrap_or(Path::new(""))
            .join(format!(
                "zz_codegen_runtime/src/runtime/lib/libzz_stdlib.{stdlib_ext}"
            ));
        if stdlib_a.is_file() {
            cmd.arg(zz_paths::pathsafe::strip_verbatim(&stdlib_a));
            // libzz_stdlib.a duplicates runtime symbols from libzz_rt.a
            // (each stdlib module object includes RUNTIME_C). Allow multiple
            // definitions — the first definition (libzz_rt.a) wins.
            // GNU ld: `--allow-multiple-definition`. ld64 (macOS):
            // `-Wl,-multiply_defined,suppress`. Windows linker: handled by
            // COMDAT folding, no flag needed.
            match zz_codegen_ffi::target_os(target) {
                zz_codegen_ffi::TargetOs::Macos => {
                    let _ = cmd.arg("-Wl,-multiply_defined,suppress");
                }
                zz_codegen_ffi::TargetOs::Windows => {}
                _ => {
                    // `--allow-multiple-definition` lets libzz_stdlib.a and
                    // libzz_rt.a share runtime symbols (first definition wins).
                    // GNU ld and lld accept it; zig cc (0.17.x) rejects it with
                    // "unsupported linker arg". The prebuilt archives don't
                    // actually define conflicting global symbols, so skip it
                    // when driving the link through zig cc.
                    if !clang.zig {
                        let _ = cmd.arg("-Wl,--allow-multiple-definition");
                    }
                }
            }
        }
    }
    // System libraries the C runtime archive may need (pthread, dl, ...).
    // Independent of the Rust native staticlib: link them on every AOT
    // build so int-only programs that skip `libzz_native_rt.a` still
    // resolve the C runtime's symbols. Duplicates with the flags returned
    // by `link_args_for_target` (below) are harmless.
    let os = zz_codegen_ffi::target_os(target);
    let abi = zz_codegen_ffi::windows_abi_for(
        if clang.zig {
            zz_codegen_ffi::ClangProvider::Zig
        } else {
            zz_codegen_ffi::ClangProvider::Clang
        },
        target,
    );
    for lib in zz_codegen_ffi::sys_link_libs(os, abi) {
        cmd.arg(*lib);
    }
    // Unified Rust native runtime: link the static library providing FFI
    // natives and the Rust-core float formatter. Only linked when the
    // program actually needs Rust-staticlib symbols (a reachable native
    // like regex/crypto/http/process, or float Display/JSON stringify).
    // Int-only programs skip the `libzz_native_rt.a` link entirely, which
    // avoids a multi-minute `cargo build` on a cold cache.
    let provider = if clang.zig {
        zz_codegen_ffi::ClangProvider::Zig
    } else {
        zz_codegen_ffi::ClangProvider::Clang
    };
    if zz_codegen_ffi::needs_native_runtime_link(opts) {
        let (extra, rt_lib) = zz_codegen_ffi::link_args_for_target(
            provider,
            target,
            opts.optimize,
            &opts.native_rt_features,
        )
        .map_err(|e| BuildError::NativeRt { reason: e.0 })?;
        // Pre-#303 fallback (shared libstd): sidecar the shipped shared
        // libs next to the output binary (`$ORIGIN` rpath on Unix,
        // DLL next to .exe on Windows) so it runs with no toolchain.
        // No-op for static links (nothing to stage) and for dev
        // checkouts (rustc rpath above already applies).
        let rpath = zz_codegen_ffi::stage_shared_libs(&rt_lib, output_path, target)
            .map_err(|e| BuildError::NativeRt { reason: e.0 })?;
        for a in &rpath {
            cmd.arg(a);
        }
        // Postgres backend: the C dispatcher references the symbols
        // weakly (so sqlite-only programs link cleanly without the
        // staticlib); force-extract the objects whenever the gate fired.
        // The flag precedes the archive that satisfies it (linker order).
        if opts.pg_link {
            for sym in zz_codegen_ffi::PG_LINK_SYMBOLS {
                if let Some(flag) = force_undef_flag(sym, target, clang.zig) {
                    cmd.arg(flag);
                }
            }
        }
        // Float Display (spec §4): same weak-ref situation — pull the
        // Rust-core formatter explicitly when the gate fired.
        if opts.float_link {
            if let Some(flag) =
                force_undef_flag(zz_codegen_ffi::FLOAT_FMT_SYMBOL, target, clang.zig)
            {
                cmd.arg(flag);
            }
        }
        for a in &extra {
            cmd.arg(a);
        }
        // Zig ships libunwind but — unlike clang, which adds `-lgcc_s`
        // implicitly on GNU targets — does not link it into a plain C
        // link. The Rust staticlib references `_Unwind_*` (panic
        // unwinding, backtraces), so every AOT binary failed with
        // `ld.lld: error: undefined symbol: _Unwind_Backtrace` when the
        // bundled zig was the provider. Darwin and Windows take their
        // unwinder from libSystem / SEH, so the flag is GNU-only.
        if clang.zig
            && !matches!(
                zz_codegen_ffi::target_os(target),
                zz_codegen_ffi::TargetOs::Macos | zz_codegen_ffi::TargetOs::Windows
            )
        {
            cmd.arg("-lunwind");
        }
    }
    // Link plugin package artifacts (compiled .o / .a from build hooks).
    for artifact in &opts.plugin_artifacts {
        // Windows `canonicalize` adds a `\\?\` prefix; the MSVC linker
        // rejects that spelling.
        cmd.arg(zz_paths::pathsafe::strip_verbatim(artifact));
    }
    // Link plugin dependency libraries (e.g. `-lvips` from ldflags.txt).
    for arg in &opts.plugin_link_args {
        cmd.arg(arg);
    }
    // Winsock for zig cross builds: clang_flags was called with `None`
    // (the target travels via `-target`), so the flag would be missing.
    // Duplicate `-lws2_32` on the regular path is harmless.
    if zz_codegen_ffi::target_os(target) == zz_codegen_ffi::TargetOs::Windows {
        cmd.arg("-lws2_32");
    }
    // Scoped --as-needed LAST: with per-function sections + --gc-sections,
    // programs that never fetch/sql drop those runtime functions, so the
    // heavy libs (curl/TLS tree, sqlite) are skipped instead of faulting
    // ~1 MB of constructors at load. Placed after the runtime archive
    // (and every staticlib/plugin) so genuinely-needed refs keep them.
    // libm stays unconditional above (position-independent for shared).
    // Conditional link (fix/link-hygiene): `-lcurl`/`-lsqlite3` are added
    // only when reachable natives need them (`curl_link`/`sqlite_link`
    // from lowering). Previously both were unconditional, and the
    // single-TU runtime archive defeated `--as-needed` for sqlite: the
    // whole TU's undefined refs (including `sqlite3_*`) were visible at
    // the `--as-needed` decision point, so `DT_NEEDED libsqlite3` stuck
    // even when `--gc-sections` later removed every `zz_db_*` section.
    // Omitting the flag entirely leaves no NEEDED entry and links fine.
    if opts.curl_link || opts.sqlite_link {
        let os = zz_codegen_ffi::target_os(target);
        // `--as-needed` is a GNU ld/lld (ELF) flag; ld64 and link.exe
        // reject it outright.
        let elf_linker = matches!(
            os,
            zz_codegen_ffi::TargetOs::Linux | zz_codegen_ffi::TargetOs::Other
        );
        if elf_linker {
            cmd.arg("-Wl,--as-needed");
        }
        if opts.curl_link {
            // vcpkg names the curl import library `libcurl.lib`; the
            // driver's `-lcurl` would look for `curl.lib`.
            cmd.arg(if os == zz_codegen_ffi::TargetOs::Windows {
                "-llibcurl"
            } else {
                "-lcurl"
            });
        }
        if opts.sqlite_link {
            cmd.arg("-lsqlite3");
        }
        if elf_linker {
            cmd.arg("-Wl,--no-as-needed");
        }
    }
    Ok(())
}

/// Multi-TU build: compile each unit TU to an object file (serially;
/// parallel fan-out is a planned follow-up), then link all objects with
/// the same inputs as [`build_with`]. `units` are (namespace, code) pairs;
/// `header` is prepended to every TU. Link-only flags (`-s`, `-Wl,*`,
/// `-static`) are withheld from the `-c` steps and applied at link.
/// Unique file stem for a unit namespace: sanitized, with a numeric
/// suffix on collision (`a-b` and `a_b` both sanitize to `a_b`).
pub fn unit_file_stem(ns: &str, used: &mut std::collections::HashSet<String>) -> String {
    let base: String = ns
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let base = if base.is_empty() {
        "_unit".to_string()
    } else {
        base
    };
    let mut stem = base.clone();
    let mut n = 1u32;
    while used.contains(&stem) {
        n += 1;
        stem = format!("{base}_{n}");
    }
    used.insert(stem.clone());
    stem
}

/// Cache slug for one unit object: runtime/toolchain base + option
/// fingerprint + the exact translation-unit bytes.
///
/// Hash the TU (header + code) that clang actually sees, so two units share
/// an object iff their inputs and flags are identical. Two independently
/// salted SipHash passes give a 128-bit slug: a collision would silently
/// reuse a wrong object, and 64 bits leaves that possibility non-zero on a
/// multi-year cache.
fn unit_obj_slug(rt_base: &str, flags_hash: u64, tu: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut lo = std::collections::hash_map::DefaultHasher::new();
    0u8.hash(&mut lo);
    rt_base.hash(&mut lo);
    flags_hash.hash(&mut lo);
    tu.hash(&mut lo);
    let mut hi = std::collections::hash_map::DefaultHasher::new();
    1u8.hash(&mut hi);
    tu.hash(&mut hi);
    format!("u{:016x}{:016x}", lo.finish(), hi.finish())
}

/// Compute a fingerprint hash of a [`BuildOptions`] for cache key generation.
/// Includes all flags that affect compilation output, plus the target
/// triple (a cross build must never collide with a native one, and
/// `-march=native` presence differs between them).
pub fn build_options_fingerprint(opts: &zz_codegen_types::BuildOptions) -> u64 {
    build_options_fingerprint_with(opts, None)
}

/// Fingerprint including the `--target` triple, plus the identity of
/// this build (a rebuilt compiler invalidates its own artifacts).
pub fn build_options_fingerprint_with(
    opts: &zz_codegen_types::BuildOptions,
    target: Option<&str>,
) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    opts.optimize.hash(&mut h);
    opts.strip.hash(&mut h);
    opts.static_link.hash(&mut h);
    opts.gc_sections.hash(&mut h);
    opts.thin_lto.hash(&mut h);
    opts.pgo.hash(&mut h);
    opts.native_rt.hash(&mut h);
    opts.pg_link.hash(&mut h);
    opts.float_link.hash(&mut h);
    opts.curl_link.hash(&mut h);
    opts.sqlite_link.hash(&mut h);
    opts.allow_static_downgrade.hash(&mut h);
    opts.full_lto.hash(&mut h);
    // `-march=native` changes clang codegen output, so flipping it must
    // bust the per-unit object cache (a `-march=native` object is not
    // interchangeable with a portable one). PGO profile path likewise.
    opts.native_cpu.hash(&mut h);
    match &opts.profile_path {
        Some(p) => {
            1u8.hash(&mut h);
            p.to_string_lossy().hash(&mut h);
        }
        None => 0u8.hash(&mut h),
    }
    opts.relaxed_float.hash(&mut h);
    opts.optimize_max.hash(&mut h);
    // The build identity, not just the flags: AOT objects are this
    // compiler's output, so a rebuilt `zz` (dirty codegen, new C
    // template) must never reuse them. Same class as the sanitizer
    // list below, which was already patched for one such leak.
    zz_ir::build_stamp().hash(&mut h);
    // Hash plugin artifact paths so cache invalidates when plugins change.
    for p in &opts.plugin_artifacts {
        p.hash(&mut h);
    }
    // Hash plugin link flags too (dependency lib sets change output).
    for a in &opts.plugin_link_args {
        a.hash(&mut h);
    }
    // Hash embedded assets (name + bytes): changed assets must bust
    // the cache or binaries would serve stale files.
    for a in &opts.embed_assets {
        a.name.hash(&mut h);
        a.bytes.hash(&mut h);
    }
    target.unwrap_or("host").hash(&mut h);
    // Hash the sanitizer list: flipping ZZ_SANITIZE must not serve
    // a binary built under the other setting. A stale uninstrumented
    // binary on a warm cache made sanitizer runs pass vacuously
    // (the UAF in loop_mutate only reproduced on cold caches).
    for s in sanitize_list() {
        s.hash(&mut h);
    }
    // Allocation counters change which runtime code is compiled in
    // (`ZZ_ALLOC_STATS`), so a stats build must not reuse a plain
    // binary (identical stdout, silent zero counters).
    alloc_stats_enabled().hash(&mut h);
    h.finish()
}

/// A cached object is usable when it is a non-empty ELF/COFF object file
/// or an LLVM bitcode object (release builds compile with `-flto=thin`,
/// which emits bitcode `BC c0de` objects rather than native ELF).
///
/// Checking only `len() > 0` admits zero-length or half-written objects left
/// by a concurrent `store_object` (same cache slug written by parallel
/// `zz run --native` invocations). Verifying the magic bytes rejects those
/// so a bad build is recompiled instead of linked.
fn is_usable_object(path: &Path) -> bool {
    let Ok(data) = std::fs::read(path) else {
        return false;
    };
    if data.len() < 16 {
        return false;
    }
    // ELF magic: `\x7fELF`. COFF/PE objects (Windows/MSVC) start with the
    // machine type at offset 0 after the COFF signature at 0 is not fixed;
    // keep ELF as the universal host check and fall back to non-empty for
    // non-ELF platforms.
    if data.starts_with(b"\x7fELF") {
        return true;
    }
    // LLVM bitcode magic: `BC c0de`. ThinLTO release builds emit these
    // instead of ELF objects; they link fine at final link time (lld
    // understands bitcode members), so accept them as cache hits.
    if data.starts_with(b"BC\xc0\xde") {
        return true;
    }
    #[cfg(windows)]
    {
        data.len() > 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Store a fresh object into the cache (atomic tmp + rename; best effort —
/// a failed store only costs a recompile next time, never correctness).
fn store_object(cached: &Path, obj: &Path) {
    let Some(parent) = cached.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    // Unique tmp name even within one process (parallel clang jobs share a
    // pid); a counter disambiguates concurrent stores to the same slug.
    static STORE_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let uniq = STORE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = parent.join(format!(
        ".tmp-{}-{uniq}-{}",
        std::process::id(),
        cached
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    ));
    if std::fs::copy(obj, &tmp).is_err() {
        return;
    }
    let _ = std::fs::rename(&tmp, cached);
}

/// One translation unit handed to [`compile_units`].
///
/// The header is per-unit (not shared) so the object-cache key covers only
/// declarations the unit can actually reach: a user body edit leaves stdlib
/// units byte-identical and their cached objects reusable.
#[derive(Clone, Copy, Debug)]
pub struct UnitSource<'a> {
    /// Module namespace (`_prelude` for bare names).
    pub ns: &'a str,
    /// Declarations this unit compiles against.
    pub header: &'a str,
    /// Unit body (function bodies, closures, init driver).
    pub code: &'a str,
}

pub fn compile_units(
    units: &[UnitSource<'_>],
    output_path: &Path,
    opts: &BuildOptions,
    target: Option<&str>,
    clang: &Clang,
) -> Result<Clang, BuildError> {
    compile_units_with_sink(units, output_path, opts, target, clang, &NoopSink)
}

/// Estimate how many clang `-c` jobs can run concurrently without OOM.
///
/// Measured clang `-O3` peak RSS on generated ZZ TUs (including the
/// 165 KB runtime header and a 105 KB user body) is ~100-103 MB. Budget
/// 512 MiB per job for headroom on much larger generated functions. We
/// read `MemAvailable` from `/proc/meminfo` (Linux), falling back to
/// `MemTotal`, and divide by the per-job budget, clamped to a sane minimum
/// so small boxes still get one job and huge boxes stay bounded. Returns
/// 1 when memory can't be probed.
pub(crate) fn estimated_mem_for_clang_jobs() -> usize {
    match std::fs::read_to_string("/proc/meminfo") {
        Ok(text) => clang_jobs_for_meminfo(&text),
        Err(_) => 1,
    }
}

// `MemTotal` overcounts when other processes/caches hold RAM; prefer
// `MemAvailable` and fall back to total when the kernel lacks it.
fn clang_jobs_for_meminfo(text: &str) -> usize {
    const BYTES_PER_JOB: u64 = 512 * 1024 * 1024; // 512 MiB per clang -O3 TU
    let kb_for = |prefix: &str| -> Option<u64> {
        text.lines()
            .find_map(|line| line.strip_prefix(prefix))
            .and_then(|v| v.split_whitespace().next())
            .and_then(|v| v.parse::<u64>().ok())
    };
    let Some(mem_kb) = kb_for("MemAvailable:").or_else(|| kb_for("MemTotal:")) else {
        return 1;
    };
    let jobs = mem_kb.saturating_mul(1024) / BYTES_PER_JOB;
    jobs.clamp(1, 256) as usize
}

/// [`compile_units`] with progress notifications (#629): the caller learns
/// the unit total, how many objects came from the cache, each finished
/// unit, and the compile → link boundary.
pub fn compile_units_with_sink(
    units: &[UnitSource<'_>],
    output_path: &Path,
    opts: &BuildOptions,
    target: Option<&str>,
    clang: &Clang,
    sink: &dyn CodegenSink,
) -> Result<Clang, BuildError> {
    let provider = if clang.zig {
        ClangProvider::Zig
    } else {
        ClangProvider::Clang
    };
    validate(opts, target, provider)?;
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let uniq = COUNTER.fetch_add(1, Ordering::SeqCst);
    let tmpdir = TempDir(
        zz_paths::paths::zz_temp_dir().join(format!("zz-units-{}-{uniq}", std::process::id())),
    );
    std::fs::create_dir_all(&tmpdir.0)?;
    let dump_dir = std::env::var("ZZ_DUMP_C").ok().map(PathBuf::from);
    // `ZZ_BUILD_CACHE=0` disables both the binary cache probe (in zz_build)
    // and this per-unit object cache: it never reads stale objects and
    // never writes new ones, so cache pollution across compiler versions
    // is impossible.
    let cache_disabled = std::env::var("ZZ_BUILD_CACHE").ok().as_deref() == Some("0");
    // Per-unit object cache (`~/.zz/cache/objects/units/<slug>/`): a TU's
    // object depends only on the exact bytes we compile (this unit's header
    // + code) plus flags and toolchain, so unchanged modules skip clang
    // entirely — shared across projects when the bytes match. Stdlib units
    // never see program-only declarations, so user edits only miss the
    // units they actually touch. Cleared with the rest of the tree by
    // `zz cache clean`.
    let obj_base = zz_paths::paths::cache_objects_dir().join("units");
    let rt_base = crate::cache::cache_key(
        target,
        opts.optimize,
        clang,
        opts.curl_link,
        opts.sqlite_link,
        crate::cache::links_pg(opts),
        crate::cache::links_float_fmt(opts),
    );
    let flags_hash = build_options_fingerprint_with(opts, target);
    let mut staged: Vec<(PathBuf, PathBuf, Option<PathBuf>)> = Vec::new();
    let mut used: std::collections::HashSet<String> = std::collections::HashSet::new();
    for unit in units {
        let stem = unit_file_stem(unit.ns, &mut used);
        let tu = format!("{}\n{}", unit.header, unit.code);
        let slug = unit_obj_slug(&rt_base, flags_hash, &tu);
        let cached = obj_base.join(&slug).join(format!("{stem}.o"));
        if !cache_disabled && is_usable_object(&cached) {
            staged.push((PathBuf::new(), cached, None));
            continue;
        }
        let src_path = tmpdir.0.join(format!("{stem}.c"));
        std::fs::write(&src_path, &tu)?;
        if let Some(dir) = &dump_dir {
            let _ = std::fs::write(dir.join(format!("{stem}.c")), &tu);
        }
        staged.push((
            src_path,
            tmpdir.0.join(format!("{stem}.o")),
            if cache_disabled { None } else { Some(cached) },
        ));
    }
    // Parallel unit compilation. clang -O3 TUs are memory-heavy (~1-2 GB
    // each), so we cap jobs by both core count and an estimated per-job
    // memory budget, then never exceed the number of staged units. The
    // fixed cap of 8 left 16-64 core machines under-utilized; this lets
    // cold builds saturate the host while OOM risk stays bounded. Override
    // with ZZ_CODEGEN_JOBS (e.g. ZZ_CODEGEN_JOBS=4).
    let env_jobs = std::env::var("ZZ_CODEGEN_JOBS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&v| v > 0);
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let mem_jobs = estimated_mem_for_clang_jobs();
    let jobs = env_jobs
        .unwrap_or_else(|| std::cmp::min(staged.len(), std::cmp::min(cores, mem_jobs).max(1)));
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(jobs.max(1))
        .thread_name(|i| format!("zz-cc-{i}"))
        .build()
        .map_err(|e| BuildError::Io(std::io::Error::other(format!("{e}"))))?;
    let mut cflags = clang_flags_with(opts, target, !clang.zig);
    strip_unsupported_lto(&mut cflags, clang.zig, target);
    // Precompiled `RUNTIME_H` header: every TU embeds the same ~166 KB
    // header, so parsing it dominates frontend time. A cached PCH is used
    // transparently (the header guard skips the embedded copy); a miss
    // warms the cache in the background without delaying this build.
    let need_compile = staged
        .iter()
        .any(|(src_path, _, _)| !src_path.as_os_str().is_empty());
    let pch = need_compile.then(|| {
        crate::cache::prepare_runtime_pch(opts, clang, target, &cflags, &rt_base, cache_disabled)
    });
    let pch = pch.flatten();
    let pch_path = pch
        .as_ref()
        .and_then(|p| p.ready_path())
        .map(Path::to_path_buf);
    let pch_failed = std::sync::atomic::AtomicBool::new(false);
    let cache_hits = staged
        .iter()
        .filter(|(s, _, _)| s.as_os_str().is_empty())
        .count();
    if opts.verbose {
        eprintln!(
            "zz: timing units_cache={}/{} hits",
            cache_hits,
            staged.len()
        );
    }
    sink.compiling(staged.len(), cache_hits);
    // Completion counter for the progress sink: cache hits count too, so
    // `file_done` always runs 1..=total regardless of the hit ratio.
    let completed = std::sync::atomic::AtomicUsize::new(0);
    let t_cc_compile = std::time::Instant::now();
    let all_src_paths: Vec<PathBuf> = staged
        .iter()
        .filter(|(s, _, _)| !s.as_os_str().is_empty())
        .map(|(s, _, _)| s.clone())
        .collect();
    let pch_path_ref = pch_path.as_deref();
    let results: Vec<Result<PathBuf, BuildError>> = pool.install(|| {
        use rayon::prelude::*;
        staged
            .par_iter()
            .map(|(src_path, obj, cached)| {
                // Cache hit: no source staged, object already on disk.
                if src_path.as_os_str().is_empty() {
                    sink.file_done(completed.fetch_add(1, Ordering::Relaxed) + 1);
                    return Ok(obj.clone());
                }
                // Compile the TU, retrying once on a transient failure.
                // clang's atomic object publish (temp → rename) can race
                // under heavy parallel load (e.g. full `cargo test` with
                // many clang jobs at once) and abort with "unable to rename
                // temporary ... : No such file or directory". A retry with
                // a fresh temp file resolves it without failing the build.
                // A PCH failure also retries immediately without the PCH.
                let mut last_err: Option<String> = None;
                let mut last_cmd = String::new();
                let mut use_pch = pch_path_ref.is_some();
                let mut attempts_left = 2u8;
                while attempts_left > 0 {
                    attempts_left -= 1;
                    let mut cmd = Command::new(&clang.path);
                    if clang.zig {
                        cmd.arg("cc");
                        if let Some(t) = target {
                            cmd.arg("-target").arg(t);
                        }
                    }
                    for flag in &cflags {
                        if flag == "-s" || flag.starts_with("-Wl,") || flag == "-static" {
                            continue;
                        }
                        cmd.arg(flag);
                    }
                    if use_pch {
                        if let Some(p) = pch_path_ref {
                            cmd.arg("-include-pch").arg(p);
                        }
                    }
                    cmd.arg("-c")
                        .arg(src_path)
                        .arg("-o")
                        .arg(obj)
                        .arg(format!("-DZZ_HAS_CURL={}", u8::from(opts.curl_link)))
                        .arg(format!("-DZZ_HAS_SQLITE3={}", u8::from(opts.sqlite_link)));
                    last_cmd = command_line(&cmd);
                    let out = match cmd.output() {
                        Ok(o) => o,
                        Err(e) => {
                            last_err = Some(e.to_string());
                            if use_pch {
                                use_pch = false;
                                pch_failed.store(true, Ordering::Relaxed);
                                attempts_left = 2;
                            }
                            continue;
                        }
                    };
                    if out.status.success() {
                        last_err = None;
                        break;
                    }
                    last_err = Some(String::from_utf8_lossy(&out.stderr).into_owned());
                    if use_pch {
                        use_pch = false;
                        pch_failed.store(true, Ordering::Relaxed);
                        attempts_left = 2;
                    }
                }
                if let Some(stderr) = last_err {
                    let saved = preserve_failed_c(&all_src_paths, &last_cmd, &stderr);
                    return Err(compile_failed_error(stderr, saved));
                }
                // Publish the fresh object for future builds (same key =
                // same bytes). The tmpdir object stays for this link.
                if let Some(dst) = cached {
                    store_object(dst, obj);
                }
                sink.file_done(completed.fetch_add(1, Ordering::Relaxed) + 1);
                Ok(obj.clone())
            })
            .collect()
    });
    if pch_failed.load(Ordering::Relaxed) {
        if let Some(path) = &pch_path {
            crate::cache::invalidate_runtime_pch(path);
        }
    }
    let mut objs: Vec<PathBuf> = Vec::with_capacity(results.len());
    for r in results {
        objs.push(r?);
    }
    if opts.verbose {
        eprintln!(
            "zz: timing units_cc_compile={}ms",
            t_cc_compile.elapsed().as_millis()
        );
    }
    sink.linking();
    let t_link = std::time::Instant::now();
    let mut cmd = Command::new(&clang.path);
    if clang.zig {
        cmd.arg("cc");
        if let Some(t) = target {
            cmd.arg("-target").arg(t);
        }
    }
    for flag in &cflags {
        cmd.arg(flag);
    }
    cmd.arg("-o").arg(output_path);
    for obj in &objs {
        cmd.arg(obj);
    }
    // See build_with: no `m.lib` on Windows.
    if !target.map_or(cfg!(windows), is_windows_target) {
        cmd.arg("-lm");
    }
    push_link_inputs(&mut cmd, opts, target, clang, output_path)?;
    let out = cmd.output().map_err(BuildError::Io)?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        let saved = preserve_failed_c(&all_src_paths, &command_line(&cmd), &stderr);
        return Err(compile_failed_error(stderr, saved));
    }
    if opts.verbose {
        eprintln!("zz: timing units_link={}ms", t_link.elapsed().as_millis());
    }
    sink.linked();
    Ok(clang.clone())
}

/// Emit `bin/app.c` plus reproducible native build scripts for `dir`.
///
/// Used for dev C dumps and for the release-missing-Clang artifact (so a
/// user can build manually on a machine with Clang installed). Single
/// clang command line — no per-backend branching.
pub fn emit_c_plus_script(
    source: &str,
    dir: &Path,
    target: Option<&str>,
    opts: &BuildOptions,
) -> Result<(PathBuf, PathBuf, PathBuf), std::io::Error> {
    std::fs::create_dir_all(dir)?;
    let app_c = dir.join("app.c");
    // Manual builds must see the same bytes the real build compiles,
    // including `--embed` tables.
    let full_source = if opts.embed_assets.is_empty() {
        source.to_string()
    } else {
        format!("{source}\n{}", embed_c(&opts.embed_assets))
    };
    std::fs::write(&app_c, &full_source)?;

    let mut flags = clang_flags(opts, target);
    // Scripts always show the portable command: drop build-machine-specific
    // `-march=native` so the script is safe to run on other hosts.
    flags.retain(|f| f != "-march=native");
    let flag_str = flags.join(" ");
    // Reproduce plugin inputs (artifacts + link flags) in manual builds.
    let mut extra_inputs = String::new();
    for a in &opts.plugin_artifacts {
        extra_inputs.push(' ');
        extra_inputs.push_str(&zz_paths::pathsafe::strip_verbatim(a).display().to_string());
    }
    for a in &opts.plugin_link_args {
        extra_inputs.push(' ');
        extra_inputs.push_str(a);
    }
    let target_out = match target {
        Some(t) if is_windows_target(t) => "app.exe",
        Some(_) => "app",
        None => {
            if cfg!(windows) {
                "app.exe"
            } else {
                "app"
            }
        }
    };

    // Conditional system libs: mirror `build_with` so manual builds link
    // exactly what the real build links (no phantom sqlite/curl NEEDED).
    // `--as-needed` is GNU ld/lld only: ld64 (macOS) and link.exe reject it.
    let os = zz_codegen_ffi::target_os(target);
    let abi = zz_codegen_ffi::windows_abi_for(zz_codegen_ffi::ClangProvider::Clang, target);
    let elf_linker = matches!(
        os,
        zz_codegen_ffi::TargetOs::Linux | zz_codegen_ffi::TargetOs::Other
    );
    let mut syslibs = String::new();
    // System libraries the C runtime archive may need (pthread, dl, ...).
    // Independent of the Rust native staticlib: link them on every AOT
    // build so int-only programs that skip `libzz_native_rt.a` still
    // resolve the C runtime's symbols.
    for lib in zz_codegen_ffi::sys_link_libs(os, abi) {
        syslibs.push(' ');
        syslibs.push_str(lib);
    }
    if opts.curl_link || opts.sqlite_link {
        if elf_linker {
            syslibs.push_str(" -Wl,--as-needed");
        }
        if opts.curl_link {
            // vcpkg's curl import library is `libcurl.lib`.
            syslibs.push_str(if os == zz_codegen_ffi::TargetOs::Windows {
                " -llibcurl"
            } else {
                " -lcurl"
            });
        }
        if opts.sqlite_link {
            syslibs.push_str(" -lsqlite3");
        }
        if elf_linker {
            syslibs.push_str(" -Wl,--no-as-needed");
        }
    }

    // Native runtime: mirror `build_with` so FFI programs also build by
    // hand. `-u` symbols precede the archives that satisfy them (linker
    // order, same as the real build). Resolved paths are absolute to
    // this machine's toolchain — the script header says so.
    let mut rt_link = String::new();
    let mut rt_note = String::new();
    if zz_codegen_ffi::needs_native_runtime_link(opts) {
        if opts.pg_link {
            for sym in zz_codegen_ffi::PG_LINK_SYMBOLS {
                if let Some(flag) = force_undef_flag(sym, target, false) {
                    rt_link.push(' ');
                    rt_link.push_str(&flag);
                }
            }
        }
        if opts.float_link {
            if let Some(flag) = force_undef_flag(zz_codegen_ffi::FLOAT_FMT_SYMBOL, target, false) {
                rt_link.push(' ');
                rt_link.push_str(&flag);
            }
        }
        match zz_codegen_ffi::link_args_for_target(
            zz_codegen_ffi::ClangProvider::Clang,
            target,
            opts.optimize,
            &opts.native_rt_features,
        ) {
            Ok((args, _)) => {
                for a in &args {
                    rt_link.push(' ');
                    rt_link.push_str(a);
                }
                rt_note = "# NOTE: native-runtime paths below are absolute to the machine that ran `zz build`; adjust -L/path entries when building elsewhere. With `zig cc` add -lunwind (GNU targets).\n".to_string();
            }
            Err(e) => {
                rt_note = format!(
                    "# NOTE: native runtime link unavailable here ({e}); install the Rust toolchain or a release zz toolchain, then re-run `zz build`.\n"
                );
            }
        }
    }
    // `-lm` is a GNU/ELF convention; MSVC has `m.lib` and the CRT
    // already carries the math symbols, so clang-cl rejects `-lm`.
    let math_lib = if os == zz_codegen_ffi::TargetOs::Windows {
        ""
    } else {
        " -lm"
    };

    let c_deps = format!(
        "-DZZ_HAS_CURL={} -DZZ_HAS_SQLITE3={}",
        u8::from(opts.curl_link),
        u8::from(opts.sqlite_link)
    );

    let sh = dir.join("build.sh");
    std::fs::write(
        &sh,
        format!(
            "#!/bin/sh\n# Generated by `zz build`. Requires clang 18+ (or: replace `clang` with `zig cc -target <triple>`).\n{rt_note}set -e\ncd \"$(dirname \"$0\")\"\nclang {flag_str} -o {target_out} app.c{extra_inputs}{math_lib}{syslibs}{rt_link} {c_deps}\n"
        ),
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(&sh) {
            let mut perms = meta.permissions();
            perms.set_mode(perms.mode() | 0o111);
            let _ = std::fs::set_permissions(&sh, perms);
        }
    }

    let bat = dir.join("build.bat");
    // Batch comment marker differs (`REM`), so the note is reworded.
    let bat_note = rt_note.replace("# NOTE:", "REM NOTE:");
    std::fs::write(
        &bat,
        format!(
            "@echo off\r\nREM Generated by `zz build`. Requires clang (LLVM) on PATH.\r\n{bat_note}cd /d %~dp0\r\nclang {flag_str} -o {target_out} app.c{extra_inputs}{math_lib}{syslibs}{rt_link} {c_deps}\r\n"
        ),
    )?;
    Ok((app_c, sh, bat))
}

/// Execute a compiled binary, capturing stdout + exit code.
pub fn run_binary(path: &Path, args: &[&str]) -> Result<(i32, String), BuildError> {
    let out = Command::new(path)
        .args(args)
        .stdin(Stdio::inherit())
        .output()
        .map_err(BuildError::Io)?;
    Ok((
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    ))
}

/// Compile and run in one shot, returning (exit, stdout). Cleans up the
/// binary and temp source afterwards (transient `--native` mode).
/// Native host build (no cross target).
pub fn compile_and_run(
    source: &str,
    opts: BuildOptions,
    args: &[&str],
) -> Result<(i32, String), BuildError> {
    compile_and_run_for_target(source, opts, None, args)
}

/// [`compile_and_run`] with an explicit cross target.
pub fn compile_and_run_for_target(
    source: &str,
    opts: BuildOptions,
    target: Option<&str>,
    args: &[&str],
) -> Result<(i32, String), BuildError> {
    let tmpdir = transient_dir("zz-run");
    std::fs::create_dir_all(&tmpdir)?;
    // Explicit suffix: the linker writes exactly the requested name, and
    // an extensionless file is not executable by path on Windows.
    let bin = tmpdir.join(format!("zz_tmp_bin{}", std::env::consts::EXE_SUFFIX));
    build(source, &bin, opts, target)?;
    let r = run_binary(&bin, args);
    let _ = std::fs::remove_file(&bin);
    let _ = std::fs::remove_dir_all(&tmpdir);
    r
}

/// Unique temp dir for one transient build/run execution.
/// The counter (not just the pid) keeps parallel tests in the same
/// process from sharing a dir — they would otherwise overwrite and
/// delete each other's binaries mid-run.
fn transient_dir(prefix: &str) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let uniq = COUNTER.fetch_add(1, Ordering::SeqCst);
    zz_paths::paths::zz_temp_dir().join(format!("{prefix}-{}-{uniq}", std::process::id()))
}

/// Returns the temp binary path without deleting it (for `zz build`).
/// Native host build (no cross target).
pub fn build_to_temp(source: &str, opts: BuildOptions) -> Result<(PathBuf, Clang), BuildError> {
    let tmpdir = transient_dir("zz-build-out");
    std::fs::create_dir_all(&tmpdir)?;
    let bin = tmpdir.join(if cfg!(windows) {
        "zz_out.exe"
    } else {
        "zz_out"
    });
    let cc = build(source, &bin, opts, None)?;
    Ok((bin, cc))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release_opts() -> BuildOptions {
        BuildOptions::release()
    }

    #[test]
    fn zig_flags_follow_target_without_driver_target() {
        let opts = release_opts();
        // `zig cc` gets `-target` from the caller and drives its own
        // linker, so the driver flags must be omitted — while every
        // target-dependent link flag still follows the cross target.
        let mac = clang_flags_with(&opts, Some("aarch64-apple-darwin"), false);
        assert!(
            !mac.iter()
                .any(|f| f.starts_with("--target=") || f == "-fuse-ld=lld"),
            "zig must not see clang driver target flags: {mac:?}"
        );
        assert!(!mac.iter().any(|f| f == "-lws2_32"), "{mac:?}");
        let win = clang_flags_with(&opts, Some("x86_64-pc-windows-gnu"), false);
        assert!(
            win.iter().any(|f| f == "-lws2_32"),
            "Windows cross target needs ws2_32 for zig too: {win:?}"
        );
        // Plain clang keeps both.
        let clang_win = clang_flags(&opts, Some("x86_64-pc-windows-gnu"));
        assert!(clang_win
            .iter()
            .any(|f| f == "--target=x86_64-pc-windows-gnu"));
        assert!(clang_win.iter().any(|f| f == "-fuse-ld=lld"));
    }

    #[test]
    fn zig_drops_lto_only_for_macho_targets() {
        let opts = BuildOptions::static_lto();
        // zig cc's Mach-O linker rejects LTO (`error: LTO requires using
        // LLD`), so the flag must be stripped before it reaches the
        // driver — for cross targets and for a macOS host build alike.
        let mut mac_cross = clang_flags_with(&opts, Some("aarch64-macos"), false);
        strip_unsupported_lto(&mut mac_cross, true, Some("aarch64-macos"));
        assert!(
            !mac_cross.iter().any(|f| f.starts_with("-flto")),
            "zig + Mach-O must not carry LTO: {mac_cross:?}"
        );
        assert!(mac_cross.iter().any(|f| f == "-O3"), "{mac_cross:?}");

        let mut mac_host = clang_flags_with(&opts, None, false);
        strip_unsupported_lto(&mut mac_host, true, None);
        assert_eq!(
            mac_host.iter().any(|f| f.starts_with("-flto")),
            !cfg!(target_os = "macos"),
            "host build strips LTO exactly on macOS: {mac_host:?}"
        );

        // ELF/COFF keep ThinLTO through LLD.
        let mut linux = clang_flags_with(&opts, Some("x86_64-linux-gnu"), false);
        strip_unsupported_lto(&mut linux, true, Some("x86_64-linux-gnu"));
        assert!(linux.iter().any(|f| f == "-flto=thin"), "{linux:?}");
        let mut win = clang_flags_with(&opts, Some("x86_64-windows-gnu"), false);
        strip_unsupported_lto(&mut win, true, Some("x86_64-windows-gnu"));
        assert!(win.iter().any(|f| f == "-flto=thin"), "{win:?}");

        // Plain clang is never touched, even for Mach-O.
        let mut clang_mac = clang_flags(&opts, Some("aarch64-macos"));
        strip_unsupported_lto(&mut clang_mac, false, Some("aarch64-macos"));
        assert!(clang_mac.iter().any(|f| f == "-flto=thin"), "{clang_mac:?}");
    }

    #[test]
    fn failed_c_is_preserved_with_cmd_and_stderr() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!("zz-failed-c-{}-{nanos}", std::process::id()));
        let home = base.join("home");
        let work = base.join("work");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let src = work.join("prog.c");
        std::fs::write(&src, "int broken(void) { return ; }\n").unwrap();
        let mut cmd = Command::new("clang");
        cmd.arg("-O0")
            .arg("-c")
            .arg(&src)
            .arg("-o")
            .arg(work.join("prog.o"));
        let _scope = zz_paths::paths::env_scope(&[
            ("ZZ_HOME", Some(home.clone().into_os_string())),
            ("ZZ_KEEP_FAILED_C", None),
        ]);
        let dir = preserve_failed_c(
            std::slice::from_ref(&src),
            &command_line(&cmd),
            "prog.c:1:26: error: x",
        )
        .expect("failed-C directory should be created");
        assert!(dir.starts_with(home.join("errors")), "{}", dir.display());
        let saved = std::fs::read_to_string(dir.join("prog.c")).unwrap();
        assert_eq!(saved, "int broken(void) { return ; }\n");
        let cmd_txt = std::fs::read_to_string(dir.join("cmd.txt")).unwrap();
        assert!(cmd_txt.contains("clang"), "{cmd_txt}");
        assert!(cmd_txt.contains("-O0"), "{cmd_txt}");
        assert!(cmd_txt.contains("-c"), "{cmd_txt}");
        assert_eq!(
            std::fs::read_to_string(dir.join("stderr.txt")).unwrap(),
            "prog.c:1:26: error: x"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn failed_c_preservation_honors_zero_and_prunes_old_dirs() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base =
            std::env::temp_dir().join(format!("zz-failed-c-off-{}-{nanos}", std::process::id()));
        let home = base.join("home");
        let work = base.join("work");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let src = work.join("prog.c");
        std::fs::write(&src, "int broken(void) { return ; }\n").unwrap();
        let mut cmd = Command::new("clang");
        cmd.arg("-c").arg(&src);
        let _scope = zz_paths::paths::env_scope(&[
            ("ZZ_HOME", Some(home.clone().into_os_string())),
            ("ZZ_KEEP_FAILED_C", Some("0".into())),
        ]);
        assert!(
            preserve_failed_c(std::slice::from_ref(&src), &command_line(&cmd), "error").is_none()
        );
        assert!(!home.join("errors").exists());

        let errors = home.join("errors");
        std::fs::create_dir_all(&errors).unwrap();
        for i in 0..25u32 {
            std::fs::create_dir_all(errors.join(format!("{i:03}-old"))).unwrap();
        }
        let _scope2 = zz_paths::paths::env_scope(&[("ZZ_KEEP_FAILED_C", None)]);
        let _ = preserve_failed_c(&[src], &command_line(&cmd), "error");
        let count = std::fs::read_dir(&errors)
            .unwrap()
            .filter(|e| e.as_ref().is_ok_and(|e| e.path().is_dir()))
            .count();
        assert!(count <= 20, "expected bounded failed-C dirs, got {count}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn force_undef_flag_is_linker_passthrough() {
        // Bare `-u <sym>` breaks the bundled `zig cc` (it reads the symbol
        // as an input file: "unrecognized file extension"), so the flag
        // must go through `-Wl,` for every driver.
        assert_eq!(
            force_undef_flag(
                "zz_float_format_raw",
                Some("x86_64-unknown-linux-gnu"),
                false
            ),
            Some("-Wl,-u,zz_float_format_raw".to_string())
        );
        // macOS: `zz_float_format_raw` is weak_import but `libzz_native_rt.a`
        // is always linked for native builds, so `-Wl,-u` resolves it cleanly.
        assert_eq!(
            force_undef_flag("zz_float_format_raw", Some("aarch64-apple-darwin"), false),
            Some("-Wl,-u,_zz_float_format_raw".to_string())
        );
        // lld-link (clang's default Windows linker) understands `-u` like
        // GNU ld; a bare /INCLUDE:<sym> is read by clang as an input file.
        assert_eq!(
            force_undef_flag("zz_float_format_raw", Some("x86_64-pc-windows-msvc"), false),
            Some("-Wl,-u,zz_float_format_raw".to_string())
        );
        // Zig parses `-Wl,` itself and rejects the MSVC spelling even for
        // Windows targets ("unsupported linker arg: /INCLUDE:..."), so it
        // always gets the GNU form (lld-link understands `-u`).
        assert_eq!(
            force_undef_flag("zz_float_format_raw", Some("x86_64-pc-windows-msvc"), true),
            Some("-Wl,-u,zz_float_format_raw".to_string())
        );
        assert_eq!(
            force_undef_flag("zz_float_format_raw", Some("x86_64-pc-windows-gnu"), true),
            Some("-Wl,-u,zz_float_format_raw".to_string())
        );
        // Host builds (no explicit target) use the same passthrough form.
        if cfg!(windows) {
            // lld-link understands `-u`; /INCLUDE:<sym> is an input file to clang.
            assert_eq!(
                force_undef_flag("sym", None, false),
                Some("-Wl,-u,sym".to_string())
            );
            assert_eq!(
                force_undef_flag("sym", None, true),
                Some("-Wl,-u,sym".to_string())
            );
        } else if cfg!(target_os = "macos") {
            assert_eq!(
                force_undef_flag("sym", None, false),
                Some("-Wl,-u,_sym".to_string())
            );
        } else {
            assert_eq!(
                force_undef_flag("sym", None, false),
                Some("-Wl,-u,sym".to_string())
            );
        }
    }

    #[test]
    fn gc_sections_flag_matches_target_linker() {
        // ELF: GNU spelling. macOS: ld64's `-dead_strip` (ld64 aborts on
        // the GNU flag). Windows: no explicit flag — MSVC's `/OPT:REF` is
        // on by default and clang's MSVC driver rejects `-Wl,` args.
        assert_eq!(
            gc_sections_link_flag(Some("x86_64-unknown-linux-gnu")),
            Some("-Wl,--gc-sections")
        );
        assert_eq!(
            gc_sections_link_flag(Some("aarch64-apple-darwin")),
            Some("-Wl,-dead_strip")
        );
        assert_eq!(gc_sections_link_flag(Some("aarch64-pc-windows-msvc")), None);
        // Host build: the flag must match the linker that will run.
        let host = gc_sections_link_flag(None);
        if cfg!(windows) {
            assert_eq!(host, None);
        } else if cfg!(target_os = "macos") {
            assert_eq!(host, Some("-Wl,-dead_strip"));
        } else {
            assert_eq!(host, Some("-Wl,--gc-sections"));
        }
    }

    #[test]
    fn windows_links_winsock_never_libm() {
        // The C runtime's net layer uses Winsock on every Windows build
        // (host and cross); `m.lib` does not exist in the MSVC CRT.
        let win = clang_flags(&release_opts(), Some("x86_64-pc-windows-msvc"));
        assert!(win.iter().any(|f| f == "-lws2_32"), "{win:?}");
        let linux = clang_flags(&release_opts(), Some("x86_64-unknown-linux-gnu"));
        assert!(!linux.iter().any(|f| f == "-lws2_32"), "{linux:?}");
    }

    #[test]
    fn no_host_specific_or_unsafe_fp_flags() {
        // Parity contract: no -march=native anywhere (host-specific
        // codegen) and no -ffast-math anywhere (folds NaN guards,
        // reassociates floats). Both native and cross, dev and release.
        for t in [
            None,
            Some("aarch64-unknown-linux-gnu"),
            Some("x86_64-pc-windows-gnu"),
            Some("x86_64-apple-darwin"),
        ] {
            for opts in [release_opts(), BuildOptions::dev()] {
                let flags = clang_flags(&opts, t);
                assert!(
                    !flags.iter().any(|f| f == "-march=native"),
                    "forbidden -march=native: {flags:?}"
                );
                assert!(
                    !flags.iter().any(|f| f == "-ffast-math"),
                    "forbidden -ffast-math: {flags:?}"
                );
            }
        }
    }

    #[test]
    fn release_is_o3_with_thin_lto_and_wraps() {
        // Default release is `-O3 -flto=thin`: ThinLTO is on by default in
        // `--release` (matched by help text); `--full` uses whole-program LTO.
        let flags = clang_flags(&release_opts(), None);
        assert!(flags.contains(&"-O3".to_string()));
        assert!(
            flags.iter().any(|f| f == "-flto=thin"),
            "default release must enable ThinLTO: {flags:?}"
        );
        let full = clang_flags(&BuildOptions::full(), None);
        assert!(
            full.contains(&"-flto=full".to_string()),
            "--full must enable whole-program LTO: {full:?}"
        );
        // Wrapping + aliasing contract (both modes — checked below).
        for opts in [release_opts(), BuildOptions::dev()] {
            let flags = clang_flags(&opts, None);
            assert!(
                flags.contains(&"-fwrapv".to_string()),
                "missing -fwrapv: {flags:?}"
            );
            assert!(
                flags.contains(&"-fno-strict-aliasing".to_string()),
                "missing -fno-strict-aliasing: {flags:?}"
            );
        }
        let dev = clang_flags(&BuildOptions::dev(), None);
        assert!(dev.contains(&"-O0".to_string()));
    }

    #[test]
    fn pgo_cross_rejected() {
        let host = host_triple();
        // Foreign triple → exact CLI error.
        let foreign = if host.contains("aarch64") {
            "x86_64-unknown-linux-gnu"
        } else {
            "aarch64-unknown-linux-gnu"
        };
        let err = validate(
            &BuildOptions::pgo_generate(),
            Some(foreign),
            ClangProvider::Any,
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Error: --pgo requires a native build target"
        );
        // Same-triple-as-host explicit --target is native → allowed.
        assert!(validate(
            &BuildOptions::pgo_generate(),
            Some(&host),
            ClangProvider::Any
        )
        .is_ok());
        // No target at all → allowed.
        assert!(validate(&BuildOptions::pgo_generate(), None, ClangProvider::Any).is_ok());
        // Non-PGO builds never trip the guard.
        assert!(validate(&release_opts(), Some(foreign), ClangProvider::Any).is_ok());
    }

    #[test]
    fn static_macos_rejected() {
        for t in ["x86_64-apple-darwin", "aarch64-apple-darwin"] {
            let err =
                validate(&BuildOptions::static_lto(), Some(t), ClangProvider::Any).unwrap_err();
            assert_eq!(
                err.to_string(),
                "Error: Static binaries are not supported on macOS targets"
            );
        }
        // Linux static is fine.
        assert!(validate(
            &BuildOptions::static_lto(),
            Some("x86_64-unknown-linux-gnu"),
            ClangProvider::Any,
        )
        .is_ok());
    }

    #[test]
    fn lld_only_cross() {
        let native = clang_flags(&release_opts(), None);
        // Host Linux uses lld for faster linking; macOS/Windows use their
        // native linkers.
        if cfg!(target_os = "linux") {
            assert!(native.iter().any(|f| f == "-fuse-ld=lld"));
        } else {
            assert!(!native.iter().any(|f| f == "-fuse-ld=lld"));
        }
        let cross = clang_flags(&release_opts(), Some("aarch64-unknown-linux-gnu"));
        assert!(cross.iter().any(|f| f == "-fuse-ld=lld"));
    }

    #[test]
    fn ws2_32_only_windows() {
        let linux = clang_flags(&release_opts(), Some("x86_64-unknown-linux-gnu"));
        assert!(!linux.iter().any(|f| f == "-lws2_32"));
        let win = clang_flags(&release_opts(), Some("x86_64-pc-windows-gnu"));
        assert!(win.iter().any(|f| f == "-lws2_32"));
        // Host builds follow the host: a Linux/macOS host must not link
        // ws2_32, a Windows host must (this assertion was written Linux-
        // only and failed the first time the Windows leg ran).
        let native = clang_flags(&release_opts(), None);
        assert_eq!(
            native.iter().any(|f| f == "-lws2_32"),
            cfg!(windows),
            "host link flags must match the host OS"
        );
    }

    #[test]
    fn verbose_excluded_from_fingerprint() {
        // Display-only flag: timed and silent builds must share cache
        // entries, or --verbose would force full rebuilds.
        let mut a = BuildOptions::release();
        let mut b = BuildOptions::release();
        a.verbose = true;
        assert!(
            !clang_flags(&a, None).iter().any(|f| f.contains("verbose")),
            "verbose must not leak into clang flags"
        );
        assert_eq!(
            build_options_fingerprint(&a),
            build_options_fingerprint(&b),
            "verbose must not bust the cache"
        );
        b.verbose = true;
        assert_eq!(build_options_fingerprint(&a), build_options_fingerprint(&b));
    }

    #[test]
    fn unit_obj_slug_is_content_keyed() {
        let a = unit_obj_slug("rt", 7, "H\ncode-a");
        assert_eq!(a, unit_obj_slug("rt", 7, "H\ncode-a"));
        assert_ne!(a, unit_obj_slug("rt", 7, "H\ncode-b"));
        assert_ne!(a, unit_obj_slug("rt", 7, "H2\ncode-a"));
        assert_ne!(a, unit_obj_slug("rt", 8, "H\ncode-a"));
        // 128-bit: `u` + two hex words.
        assert_eq!(a.len(), 1 + 32);
    }

    #[test]
    fn unit_file_stems_are_unique_and_sanitized() {
        use std::collections::HashSet;
        let mut used = HashSet::new();
        assert_eq!(unit_file_stem("walker", &mut used), "walker");
        // `a-b` and `a_b` sanitize identically: suffix on collision.
        assert_eq!(unit_file_stem("a-b", &mut used), "a_b");
        assert_eq!(unit_file_stem("a_b", &mut used), "a_b_2");
        assert_eq!(unit_file_stem("", &mut used), "_unit");
    }

    #[test]
    fn detect_clang_probes_only_clang_zig() {
        // Cannot control the real PATH portably here; assert the contract:
        // when a provider is found its label is one of the two known ones,
        // and the hidden-clang hook forces None.
        let _hidden = zz_paths::paths::env_scope(&[("ZZ_TEST_HIDE_CLANG", Some("1".into()))]);
        assert!(detect_clang().is_none());
        assert!(detect_clang_with(ClangProvider::Zig).is_none());
        drop(_hidden);
        if let Some(c) = detect_clang() {
            assert!(c.label == "clang" || c.label == "zig cc");
        }
    }

    #[test]
    fn syntax_check_skips_without_clang() {
        let _hidden = zz_paths::paths::env_scope(&[("ZZ_TEST_HIDE_CLANG", Some("1".into()))]);
        let opts = BuildOptions::dev();
        let res = syntax_check("int main(void) { return 0; }\n", &opts, None).expect("io");
        assert!(res.is_none(), "hidden clang must skip, not fail");
    }

    #[test]
    fn syntax_check_reports_errors_and_accepts_valid_c() {
        let Some(clang) = detect_clang() else {
            return;
        };
        let opts = BuildOptions::dev();
        let ok =
            syntax_check_with("int main(void) { return 0; }\n", &opts, None, &clang).expect("io");
        assert!(ok.ok, "valid C rejected: {}", ok.stderr);
        let bad =
            syntax_check_with("int main(void) { return }\n", &opts, None, &clang).expect("io");
        assert!(!bad.ok, "invalid C accepted");
        assert!(
            bad.stderr.contains("error:"),
            "syntax check must surface clang stderr: {}",
            bad.stderr
        );
    }

    #[test]
    fn target_in_fingerprint() {
        let opts = release_opts();
        assert_ne!(
            build_options_fingerprint_with(&opts, None),
            build_options_fingerprint_with(&opts, Some("aarch64-unknown-linux-gnu")),
            "native and cross fingerprints must not collide"
        );
    }

    #[test]
    fn emit_script_drops_march_native() {
        let dir = transient_dir("zz-emit-test");
        let opts = release_opts();
        let (_c, sh, _bat) =
            emit_c_plus_script("int main(){return 0;}", &dir, None, &opts).expect("emit");
        let text = std::fs::read_to_string(&sh).expect("read sh");
        assert!(
            !text.contains("-march=native"),
            "build scripts must stay portable: {text}"
        );
        assert!(text.contains("clang"), "script must use clang: {text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn emit_script_links_native_runtime() {
        // FFI programs must be hand-buildable: the script carries the
        // same native-runtime tail as the real build (static rlib, `-u`
        // force-extracts). Plain programs stay free of it.
        let dir = transient_dir("zz-emit-rt-test");
        let mut opts = release_opts();
        opts.native_rt = true;
        opts.float_link = true;
        let (_c, sh, bat) =
            emit_c_plus_script("int main(){return 0;}", &dir, None, &opts).expect("emit");
        let text = std::fs::read_to_string(&sh).expect("read sh");
        // Unix links `-L<dir> -lzz_native_rt`; Windows passes the archive
        // path directly (`zz_native_rt.lib`), so accept both spellings.
        let links_rt =
            |t: &str| t.contains("-lzz_native_rt") || t.contains(zz_codegen_ffi::lib_file_name());
        assert!(
            links_rt(&text),
            "script must link the native runtime: {text}"
        );
        assert!(
            text.contains(".rlib"),
            "script must link the static libstd: {text}"
        );
        // macOS: weak_import symbols skip `-u` force-extract
        if zz_codegen_ffi::target_os(None) != zz_codegen_ffi::TargetOs::Macos {
            assert!(
                text.contains(zz_codegen_ffi::FLOAT_FMT_SYMBOL),
                "script must force-extract the float formatter: {text}"
            );
        }
        let bat_text = std::fs::read_to_string(&bat).expect("read bat");
        assert!(
            links_rt(&bat_text),
            "batch script must link the native runtime too: {bat_text}"
        );
        // Non-FFI programs: no runtime tail at all.
        let dir2 = transient_dir("zz-emit-plain-test");
        let plain = release_opts();
        let (_c, sh2, _) =
            emit_c_plus_script("int main(){return 0;}", &dir2, None, &plain).expect("emit");
        let text2 = std::fs::read_to_string(&sh2).expect("read sh");
        assert!(
            !text2.contains("-lzz_native_rt"),
            "plain script must not link the native runtime: {text2}"
        );
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn clang_jobs_prefer_mem_available_and_safe_fallbacks() {
        // 6 GiB available => 12 jobs (MemTotal 32 GiB would give 64).
        let with_avail = "MemTotal:       33554432 kB\nMemAvailable:    6291456 kB\n";
        assert_eq!(clang_jobs_for_meminfo(with_avail), 12);
        // No MemAvailable => fall back to MemTotal (3 GiB => 6 jobs).
        let total_only = "MemTotal:        3145728 kB\n";
        assert_eq!(clang_jobs_for_meminfo(total_only), 6);
        // 1.3 GB available => 2 jobs at the 512 MiB budget.
        let small_host = "MemTotal:        3800000 kB\nMemAvailable:    1331200 kB\n";
        assert_eq!(clang_jobs_for_meminfo(small_host), 2);
        // Below one job budget clamps to 1, never 0.
        assert_eq!(
            clang_jobs_for_meminfo("MemTotal: 1024 kB\nMemAvailable: 1024 kB\n"),
            1
        );
        assert_eq!(clang_jobs_for_meminfo(""), 1);
    }
}

#[cfg(test)]
mod toolchain_tests {
    use super::*;
    use std::sync::Mutex;

    /// Tests in this module probe the toolchain and shell out to `zig`; the
    /// lock keeps the probe order deterministic. It is *not* needed for
    /// environment isolation any more: overrides below are thread-scoped
    /// (`zz_paths::paths::env_scope`), so nothing leaks process-wide.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Hermetic toolchain root: unique temp dir + thread-scoped override,
    /// restored on drop. Also hides ambient toolchain pins
    /// (`ZZ_CLANG_VERSION`): CI sets it workflow-globally and
    /// `detect_clang_with` honors it ahead of the managed toolchain, so a
    /// leaked pin would make the managed-wins test env-dependent (passed
    /// locally, failed in CI).
    struct HermeticRoot {
        dir: PathBuf,
        _scope: zz_paths::paths::EnvScope,
    }

    impl HermeticRoot {
        fn new() -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let uniq = COUNTER.fetch_add(1, Ordering::SeqCst);
            let dir =
                std::env::temp_dir().join(format!("zz-tc-test-{}-{uniq}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let scope = zz_paths::paths::env_scope(&[
                ("ZZ_TOOLCHAIN_ROOT", Some(dir.clone().into_os_string())),
                ("ZZ_CLANG_VERSION", None),
            ]);
            HermeticRoot { dir, _scope: scope }
        }

        fn pin(&self, version: &str) {
            std::fs::write(self.dir.join("pin"), format!("{version}\n")).unwrap();
        }

        fn fake_zig(&self, version: &str) -> PathBuf {
            let exe = if cfg!(windows) { "zig.exe" } else { "zig" };
            let dir = self.dir.join("versions").join(version);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join(exe);
            #[cfg(unix)]
            {
                std::fs::write(&path, "#!/bin/sh\necho fake-zig\n").unwrap();
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            #[cfg(windows)]
            {
                std::fs::write(&path, "fake").unwrap();
            }
            path
        }
    }

    impl Drop for HermeticRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// Lock the process-global env for hermetic tests. Poison-tolerant: a
    /// panicking test must fail alone, never cascade `PoisonError` into
    /// every sibling (which masks the real assertion).
    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    /// Sets `ZZ_TEST_HIDE_CLANG` for a scope on this thread, restoring it on
    /// drop — panic-safe, so a failing assert cannot leak the hook into
    /// later tests (or into a parallel test's clang detection).
    struct HideClang {
        _scope: zz_paths::paths::EnvScope,
    }
    impl HideClang {
        fn new() -> Self {
            HideClang {
                _scope: zz_paths::paths::env_scope(&[("ZZ_TEST_HIDE_CLANG", Some("1".into()))]),
            }
        }
    }

    #[test]
    fn unpinned_has_no_managed_zig() {
        let _lock = env_lock();
        let _root = HermeticRoot::new();
        assert!(toolchain_pin().is_none());
        assert!(managed_zig_path().is_none());
    }

    #[test]
    fn garbage_pin_is_unpinned_not_fatal() {
        let _lock = env_lock();
        let root = HermeticRoot::new();
        for bad in ["", ".", "..", "../evil", "0.17.0\nrm -rf", "v0.17.0-rc1!"] {
            std::fs::write(root.dir.join("pin"), bad).unwrap();
            assert!(toolchain_pin().is_none(), "bad pin must not parse: {bad:?}");
            assert!(managed_zig_path().is_none());
        }
    }

    #[test]
    fn pin_without_install_is_not_managed() {
        let _lock = env_lock();
        let root = HermeticRoot::new();
        root.pin("0.17.0");
        assert_eq!(toolchain_pin().as_deref(), Some("0.17.0"));
        assert!(managed_zig_path().is_none());
    }

    #[test]
    fn managed_zig_wins_probe_and_hide_covers_it() {
        let _lock = env_lock();
        let root = HermeticRoot::new();
        let fake = root.fake_zig("0.17.0");
        root.pin("0.17.0");
        assert_eq!(managed_zig_path(), Some(fake.clone()));
        // Explicit opt-in outranks PATH.
        let found = detect_clang_with(ClangProvider::Any).expect("managed zig must probe");
        assert!(found.zig);
        assert_eq!(found.path, fake);
        // `--cc=clang` still forces the system provider.
        if which("clang")
            .or_else(|| which("clang-23"))
            .or_else(|| which("clang-22"))
            .is_some()
        {
            let c = detect_clang_with(ClangProvider::Clang).expect("system clang present");
            assert!(!c.zig);
        }
        // The test hook hides the managed toolchain too.
        let _hide = HideClang::new();
        assert!(detect_clang().is_none());
        assert!(managed_zig_path().is_none());
    }

    #[test]
    fn cache_key_follows_the_pin() {
        let _lock = env_lock();
        let root = HermeticRoot::new();
        let clang = Clang {
            path: PathBuf::from("/usr/bin/clang"),
            zig: false,
            label: "clang",
        };
        let unpinned = crate::cache::cache_key(None, true, &clang, false, false, false, false);
        assert!(unpinned.contains("-nopin-"), "unpinned key: {unpinned}");
        root.pin("0.17.0");
        let pinned = crate::cache::cache_key(None, true, &clang, false, false, false, false);
        assert!(pinned.contains("-0.17.0-"), "pinned key: {pinned}");
        assert_ne!(unpinned, pinned);
    }

    #[test]
    fn bundled_zig_path_found_next_to_exe() {
        // Create a fake zz-like exe dir with a zig binary next to it.
        let tmp = std::env::temp_dir().join(format!(
            "zz-bundled-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let cleanup = || {
            let _ = std::fs::remove_dir_all(&tmp);
        };
        let fake_zz = tmp.join("zz");
        std::fs::write(&fake_zz, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&fake_zz, std::fs::Permissions::from_mode(0o755));
        }
        let fake_zig = if cfg!(windows) {
            tmp.join("zig.exe")
        } else {
            tmp.join("zig")
        };
        std::fs::write(&fake_zig, "#!/bin/sh\necho zig-0.17.0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&fake_zig, std::fs::Permissions::from_mode(0o755));
        }

        // A bare binary is not a toolchain: Zig loads std/libc from
        // `<exe_dir>/lib`, so the old "ship only the executable" zip must
        // not be selected (it fails with `unable to load "std.zig"`).
        assert!(
            zig_bundle_in(&tmp).is_none(),
            "a zig binary without lib/std/std.zig must be rejected"
        );

        // With the Zig tree's `lib/` merged in (release layout) it is usable.
        std::fs::create_dir_all(tmp.join("lib").join("std")).unwrap();
        std::fs::write(tmp.join("lib").join("std").join("std.zig"), "").unwrap();
        assert_eq!(zig_bundle_in(&tmp), Some(fake_zig.clone()));

        // bundled_zig_path() uses current_exe(), which points at the test
        // harness, not our fake dir — it must still never invent a path.
        assert!(
            bundled_zig_path().is_none(),
            "bundled_zig_path should be None when real exe has no sibling zig"
        );
        cleanup();
    }
}
