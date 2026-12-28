//! Shared types for the ZZ native codegen pipeline.
//!
//! This is a leaf crate with no `zz_` dependencies, so every codegen
//! sub-crate can depend on it without creating cycles.

use std::path::PathBuf;

/// Optimization level: false = `-O0 -g` (dev inspection), true = release.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BuildOptions {
    pub optimize: bool,
    pub strip: bool,
    pub static_link: bool,
    pub gc_sections: bool,
    pub thin_lto: bool,
    pub pgo: PgoMode,
    pub native_rt: bool,
    pub pg_link: bool,
    pub float_link: bool,
    pub curl_link: bool,
    pub sqlite_link: bool,
    pub allow_static_downgrade: bool,
    pub full_lto: bool,
    /// Host-native codegen: `-march=native` (AVX2/AVX-512/BMI2, etc.) for
    /// builds that run on the same machine they compile on. Only honored
    /// when there is no `--target` (cross builds keep portable codegen).
    pub native_cpu: bool,
    /// Path to an LLVM profdata file for PGO use (`-fprofile-use=<path>`).
    /// When set with `pgo == PgoMode::Use`, the build links against this
    /// profile instead of the default `./default.profdata`. Opt-in via
    /// `ZZ_PGO_PROFILE`; default behavior unchanged.
    pub profile_path: Option<PathBuf>,
    /// Relaxed-float codegen: `-ffast-math` (+`-fno-trapping-math`) for host
    /// builds. Folds NaN guards and reassociates floats, so it breaks
    /// specified float semantics — opt-in via `ZZ_RELAXED_FLOAT=1` only,
    /// never on cross builds (`--target`) where it could change results on
    /// other CPUs / with other toolchains.
    pub relaxed_float: bool,
    /// Max-optimization mode: full LTO + PGO use + native CPU + relaxed
    /// float. Opt-in via `--optimize-max`; trades build time and float
    /// semantics for peak runtime speed.
    pub optimize_max: bool,
    /// Features to enable when building the `zz_native_rt` staticlib, derived
    /// from reachable natives (e.g. `std.regexp.*` → `regex`). Empty means the
    /// archive is built with `--no-default-features` and no features (only the
    /// ungated modules). Populated by `zz_build` from `reach.natives`.
    pub native_rt_features: Vec<String>,
    pub plugin_artifacts: Vec<PathBuf>,
    pub plugin_link_args: Vec<String>,
    pub embed_assets: Vec<EmbedAsset>,
    pub verbose: bool,
}

impl BuildOptions {
    pub fn dev() -> Self {
        BuildOptions {
            optimize: false,
            strip: false,
            static_link: false,
            gc_sections: true,
            thin_lto: false,
            pgo: PgoMode::None,
            native_rt: false,
            pg_link: false,
            float_link: false,
            curl_link: false,
            sqlite_link: false,
            allow_static_downgrade: false,
            full_lto: false,
            plugin_artifacts: Vec::new(),
            plugin_link_args: Vec::new(),
            embed_assets: Vec::new(),
            verbose: false,
            native_cpu: false,
            profile_path: None,
            native_rt_features: Vec::new(),
            relaxed_float: false,
            optimize_max: false,
        }
    }

    pub fn release() -> Self {
        BuildOptions {
            optimize: true,
            strip: true,
            static_link: false,
            gc_sections: true,
            thin_lto: true,
            pgo: PgoMode::None,
            native_rt: false,
            pg_link: false,
            float_link: false,
            curl_link: false,
            sqlite_link: false,
            allow_static_downgrade: false,
            full_lto: false,
            plugin_artifacts: Vec::new(),
            plugin_link_args: Vec::new(),
            embed_assets: Vec::new(),
            verbose: false,
            native_cpu: false,
            profile_path: None,
            native_rt_features: Vec::new(),
            relaxed_float: false,
            optimize_max: false,
        }
    }

    pub fn static_lto() -> Self {
        BuildOptions {
            optimize: true,
            strip: true,
            static_link: true,
            gc_sections: true,
            thin_lto: true,
            pgo: PgoMode::None,
            native_rt: false,
            pg_link: false,
            float_link: false,
            curl_link: false,
            sqlite_link: false,
            allow_static_downgrade: false,
            full_lto: false,
            plugin_artifacts: Vec::new(),
            plugin_link_args: Vec::new(),
            embed_assets: Vec::new(),
            verbose: false,
            native_cpu: false,
            profile_path: None,
            native_rt_features: Vec::new(),
            relaxed_float: false,
            optimize_max: false,
        }
    }

    pub fn pgo_generate() -> Self {
        BuildOptions {
            optimize: true,
            strip: false,
            static_link: false,
            gc_sections: true,
            thin_lto: true,
            pgo: PgoMode::Generate,
            native_rt: false,
            pg_link: false,
            float_link: false,
            curl_link: false,
            sqlite_link: false,
            allow_static_downgrade: false,
            full_lto: false,
            plugin_artifacts: Vec::new(),
            plugin_link_args: Vec::new(),
            embed_assets: Vec::new(),
            verbose: false,
            native_cpu: false,
            profile_path: None,
            native_rt_features: Vec::new(),
            relaxed_float: false,
            optimize_max: false,
        }
    }

    pub fn optimize_max() -> Self {
        BuildOptions {
            optimize: true,
            strip: true,
            static_link: false,
            gc_sections: true,
            thin_lto: false,
            full_lto: true,
            pgo: PgoMode::Use,
            native_rt: false,
            pg_link: false,
            float_link: false,
            curl_link: false,
            sqlite_link: false,
            allow_static_downgrade: false,
            plugin_artifacts: Vec::new(),
            plugin_link_args: Vec::new(),
            embed_assets: Vec::new(),
            verbose: false,
            native_cpu: true,
            profile_path: None,
            native_rt_features: Vec::new(),
            relaxed_float: true,
            optimize_max: true,
        }
    }

    pub fn full() -> Self {
        BuildOptions {
            optimize: true,
            strip: true,
            static_link: false,
            gc_sections: true,
            thin_lto: true,
            pgo: PgoMode::None,
            native_rt: false,
            pg_link: false,
            float_link: false,
            curl_link: false,
            sqlite_link: false,
            allow_static_downgrade: false,
            full_lto: true,
            plugin_artifacts: Vec::new(),
            plugin_link_args: Vec::new(),
            embed_assets: Vec::new(),
            verbose: false,
            native_cpu: true,
            profile_path: None,
            native_rt_features: Vec::new(),
            relaxed_float: false,
            optimize_max: false,
        }
    }

    pub fn full_pgo_use() -> Self {
        BuildOptions {
            optimize: true,
            strip: true,
            static_link: false,
            gc_sections: true,
            thin_lto: true,
            pgo: PgoMode::Use,
            native_rt: false,
            pg_link: false,
            float_link: false,
            curl_link: false,
            sqlite_link: false,
            allow_static_downgrade: false,
            full_lto: true,
            plugin_artifacts: Vec::new(),
            plugin_link_args: Vec::new(),
            embed_assets: Vec::new(),
            verbose: false,
            native_cpu: true,
            profile_path: None,
            native_rt_features: Vec::new(),
            relaxed_float: false,
            optimize_max: false,
        }
    }

    pub fn pgo_use() -> Self {
        BuildOptions {
            optimize: true,
            strip: true,
            static_link: false,
            gc_sections: true,
            thin_lto: true,
            pgo: PgoMode::Use,
            native_rt: false,
            pg_link: false,
            float_link: false,
            curl_link: false,
            sqlite_link: false,
            allow_static_downgrade: false,
            full_lto: false,
            plugin_artifacts: Vec::new(),
            plugin_link_args: Vec::new(),
            embed_assets: Vec::new(),
            verbose: false,
            native_cpu: false,
            profile_path: None,
            native_rt_features: Vec::new(),
            relaxed_float: false,
            optimize_max: false,
        }
    }
}

/// One embedded asset: virtual path (slash-separated, relative) + bytes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmbedAsset {
    pub name: String,
    pub bytes: Vec<u8>,
}

/// PGO mode for profile-guided optimization (native only).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum PgoMode {
    /// No PGO - normal compilation.
    #[default]
    None,
    /// Generate profile data (`-fprofile-generate`).
    Generate,
    /// Use collected profile data (`-fprofile-use`).
    Use,
}

/// Provider preference for Clang detection (`--cc` flag).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ClangProvider {
    /// Probe `clang`, then `clang-23`, `clang-22`, then `zig`.
    #[default]
    Any,
    /// Only accept a `clang*` binary.
    Clang,
    /// Only accept `zig` (invoked as `zig cc`).
    Zig,
}

impl ClangProvider {
    /// Parse the `--cc=<name>` flag value.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "clang" => Some(ClangProvider::Clang),
            "zig" => Some(ClangProvider::Zig),
            "any" | "auto" => Some(ClangProvider::Any),
            _ => None,
        }
    }

    /// User-facing provider name for diagnostics (`--cc clang` / `--cc zig`).
    pub fn name(self) -> &'static str {
        match self {
            ClangProvider::Any => "any",
            ClangProvider::Clang => "clang",
            ClangProvider::Zig => "zig",
        }
    }
}

/// Platform family for a `--target` triple (or the host when `None`).
///
/// Every linker-facing decision goes through this instead of `cfg!(...)`
/// so cross builds (`zz build --target ...`) emit the *target's* flags,
/// never the host's. `cfg!` remains the fallback only when no triple is
/// given.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TargetOs {
    Linux,
    Macos,
    Windows,
    Other,
}

/// Classify a target triple (or the host when `None`) into a platform family.
pub fn target_os(target: Option<&str>) -> TargetOs {
    match target {
        Some(t) => {
            let t = t.to_ascii_lowercase();
            if t.contains("windows") {
                TargetOs::Windows
            } else if t.contains("darwin") || t.contains("macos") || t.contains("apple") {
                TargetOs::Macos
            } else if t.contains("linux") {
                TargetOs::Linux
            } else {
                TargetOs::Other
            }
        }
        None => {
            if cfg!(windows) {
                TargetOs::Windows
            } else if cfg!(target_os = "macos") {
                TargetOs::Macos
            } else if cfg!(target_os = "linux") {
                TargetOs::Linux
            } else {
                TargetOs::Other
            }
        }
    }
}

/// Windows C ABI / toolchain flavor.
///
/// The provider determines the ABI: system Clang targets MSVC (matching the
/// MSVC SDK it links), while Zig targets GNU/MinGW (Zig bundles the MinGW
/// libc and headers; it cannot supply MSVC libc without an installed SDK).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WindowsAbi {
    Msvc,
    Gnu,
}

impl WindowsAbi {
    /// ABI encoded in a Windows target triple (`*-windows-msvc`,
    /// `*-windows-gnu`, `*-windows-gnullvm`). `None` for non-Windows triples
    /// or a Windows triple without an explicit ABI suffix.
    pub fn parse_triple(triple: &str) -> Option<Self> {
        let t = triple.to_ascii_lowercase();
        if !t.contains("windows") && !t.contains("win32") {
            return None;
        }
        if t.contains("msvc") {
            Some(WindowsAbi::Msvc)
        } else if t.contains("gnu") {
            Some(WindowsAbi::Gnu)
        } else {
            None
        }
    }

    /// Shipped runtime archive filename in `lib/`.
    ///
    /// Both Windows archives coexist in one release zip, hence distinct
    /// names: MSVC keeps cargo's `zz_native_rt.lib`, GNU gets
    /// `libzz_native_rt_gnu.a` (cargo would otherwise name it
    /// `libzz_native_rt.a`).
    pub fn runtime_archive(self) -> &'static str {
        match self {
            WindowsAbi::Msvc => "zz_native_rt.lib",
            WindowsAbi::Gnu => "libzz_native_rt_gnu.a",
        }
    }

    /// Cargo/rustc staticlib output filename for this ABI.
    pub fn cargo_archive(self) -> &'static str {
        match self {
            WindowsAbi::Msvc => "zz_native_rt.lib",
            WindowsAbi::Gnu => "libzz_native_rt.a",
        }
    }

    /// Subdirectory under shipped `lib/` holding the Rust std rlibs for
    /// this ABI (the two ABIs' rlib sets cannot be mixed at link time).
    pub fn rust_rlib_dir(self) -> &'static str {
        match self {
            WindowsAbi::Msvc => "rust-msvc",
            WindowsAbi::Gnu => "rust-gnu",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            WindowsAbi::Msvc => "MSVC",
            WindowsAbi::Gnu => "GNU",
        }
    }
}

/// Provider + target resolved into one concrete triple/ABI/archive mapping.
///
/// This is the single place provider detection, `--target`, Windows ABI,
/// shipped runtime archive naming, and driver target flags are reconciled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetSpec {
    /// Concrete provider (`Clang` or `Zig`; never `Any`).
    pub provider: ClangProvider,
    /// Effective triple used for cache keys and platform decisions.
    pub triple: String,
    pub os: TargetOs,
    pub windows_abi: Option<WindowsAbi>,
    /// Target argument passed to the compiler driver. `None` keeps the
    /// driver's native host target.
    pub compiler_target: Option<String>,
}

impl TargetSpec {
    /// Runtime archive filename this target links.
    pub fn runtime_archive(&self) -> &'static str {
        match (self.os, self.windows_abi) {
            (TargetOs::Windows, Some(abi)) => abi.runtime_archive(),
            (TargetOs::Windows, None) => WindowsAbi::Msvc.runtime_archive(),
            _ => "libzz_native_rt.a",
        }
    }

    /// Rust std rlib subdirectory when shipped per-ABI (Windows only).
    pub fn shipped_rlib_subdir(&self) -> Option<&'static str> {
        self.windows_abi.map(WindowsAbi::rust_rlib_dir)
    }

    /// Rust-style target triple accepted by `rustc --target` and rustup.
    /// Zig's normalized spelling (`x86_64-windows-gnu`, `aarch64-macos`)
    /// is not a rustc target name, so cross/zig builds map back here when
    /// probing rustc's target libdir.
    pub fn rust_triple(&self) -> String {
        let arch = arch_of_triple(&self.triple);
        match (self.os, self.windows_abi) {
            (TargetOs::Windows, Some(abi)) => {
                format!("{arch}-pc-windows-{}", abi.label().to_ascii_lowercase())
            }
            (TargetOs::Windows, None) => format!("{arch}-pc-windows-msvc"),
            (TargetOs::Macos, _) => format!("{arch}-apple-darwin"),
            (TargetOs::Linux, _) => {
                let env = if self.triple.to_ascii_lowercase().contains("musl") {
                    "musl"
                } else {
                    "gnu"
                };
                format!("{arch}-unknown-linux-{env}")
            }
            (TargetOs::Other, _) => self.triple.clone(),
        }
    }
}

fn strip_verbatim_prefix(triple: &str) -> &str {
    triple.trim()
}

fn arch_of_triple(triple: &str) -> String {
    let arch = strip_verbatim_prefix(triple)
        .split('-')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    match arch.as_str() {
        "amd64" => "x86_64".to_string(),
        "arm64" => "aarch64".to_string(),
        "x86" | "i386" | "i586" | "i686" => "i686".to_string(),
        other => other.to_string(),
    }
}

fn canonical_windows_triple(arch: &str, abi: WindowsAbi, provider: ClangProvider) -> String {
    match abi {
        WindowsAbi::Msvc => format!("{arch}-pc-windows-msvc"),
        WindowsAbi::Gnu if provider == ClangProvider::Zig => format!("{arch}-windows-gnu"),
        WindowsAbi::Gnu => format!("{arch}-pc-windows-gnu"),
    }
}

/// Normalize a Rust-style target triple into the spelling `zig cc -target`
/// accepts (Zig rejects vendor components like `pc`/`unknown` and
/// `apple-darwin`).
fn normalize_zig_triple(triple: &str) -> String {
    let t = triple.trim().to_ascii_lowercase();
    let arch = arch_of_triple(&t);
    match target_os(Some(&t)) {
        TargetOs::Windows => {
            let abi = WindowsAbi::parse_triple(&t).unwrap_or(WindowsAbi::Gnu);
            canonical_windows_triple(&arch, abi, ClangProvider::Zig)
        }
        TargetOs::Linux if !t.contains("android") => {
            let env = if t.contains("musl") { "musl" } else { "gnu" };
            format!("{arch}-linux-{env}")
        }
        TargetOs::Macos => format!("{arch}-macos"),
        _ => t,
    }
}

impl WindowsAbi {
    /// ABI a provider must use on Windows.
    pub fn for_provider(provider: ClangProvider) -> Option<Self> {
        match provider {
            ClangProvider::Clang => Some(WindowsAbi::Msvc),
            ClangProvider::Zig => Some(WindowsAbi::Gnu),
            ClangProvider::Any => None,
        }
    }
}

/// Resolve provider + requested target into the single concrete target spec.
///
/// `provider` must be resolved (`Clang` or `Zig`). On Windows the provider
/// fixes the ABI: Clang must target MSVC, Zig must target GNU. A conflicting
/// explicit `--target` is rejected with [`BuildError::AbiMismatch`] instead
/// of silently linking the wrong archive.
pub fn resolve_target(
    provider: ClangProvider,
    requested: Option<&str>,
    host_triple: &str,
) -> Result<TargetSpec, BuildError> {
    let provider = match provider {
        ClangProvider::Any => ClangProvider::Clang,
        p => p,
    };
    if let Some(t) = requested {
        let t = t.trim();
        let os = target_os(Some(t));
        if os == TargetOs::Windows {
            let expected = WindowsAbi::for_provider(provider).unwrap_or(WindowsAbi::Msvc);
            let found = WindowsAbi::parse_triple(t).unwrap_or(expected);
            if found != expected {
                return Err(BuildError::AbiMismatch {
                    provider,
                    target: t.to_string(),
                    expected,
                    found,
                });
            }
            let triple = canonical_windows_triple(&arch_of_triple(t), found, provider);
            return Ok(TargetSpec {
                provider,
                triple: triple.clone(),
                os,
                windows_abi: Some(found),
                compiler_target: Some(triple),
            });
        }
        let triple = if provider == ClangProvider::Zig {
            normalize_zig_triple(t)
        } else {
            t.to_string()
        };
        return Ok(TargetSpec {
            provider,
            triple: triple.clone(),
            os,
            windows_abi: None,
            compiler_target: Some(triple),
        });
    }
    let host_os = target_os(Some(host_triple));
    if host_os == TargetOs::Windows {
        let abi = WindowsAbi::for_provider(provider).unwrap_or(WindowsAbi::Msvc);
        let triple = canonical_windows_triple(&arch_of_triple(host_triple), abi, provider);
        // Clang on Windows targets MSVC natively; Zig must be told the GNU
        // target explicitly so it never guesses MSVC.
        let compiler_target = if provider == ClangProvider::Zig {
            Some(triple.clone())
        } else {
            None
        };
        return Ok(TargetSpec {
            provider,
            triple,
            os: TargetOs::Windows,
            windows_abi: Some(abi),
            compiler_target,
        });
    }
    Ok(TargetSpec {
        provider,
        triple: host_triple.to_string(),
        os: host_os,
        windows_abi: None,
        compiler_target: None,
    })
}

/// A detected Clang provider.
#[derive(Debug, Clone)]
pub struct Clang {
    /// Full path to the binary (`clang` or `zig`).
    pub path: PathBuf,
    /// True when the provider is `zig` (invoked as `zig cc ...`).
    pub zig: bool,
    /// Human-readable label for build output (`clang` / `zig cc`).
    pub label: &'static str,
}

impl Clang {
    /// One-line compiler version for build logs (`clang version 19.1.2
    /// ...` / `0.14.0` for zig; `unknown` when the probe fails). Used by
    /// the sanitizer CI leg to pin + log the exact toolchain.
    pub fn version(&self) -> String {
        let mut cmd = std::process::Command::new(&self.path);
        if self.zig {
            cmd.arg("version");
        } else {
            cmd.arg("--version");
        }
        cmd.output()
            .ok()
            .and_then(|o| {
                String::from_utf8(o.stdout)
                    .ok()
                    .and_then(|s| s.lines().next().map(|l| l.trim().to_string()))
                    .filter(|l| !l.is_empty())
            })
            .unwrap_or_else(|| "unknown".to_string())
    }
}

/// Errors produced by the codegen build pipeline.
#[derive(Debug)]
pub enum BuildError {
    /// No Clang provider found on PATH.
    NoClang,
    /// A forced provider (`--cc clang` / `--cc zig`) is unavailable.
    ProviderUnavailable { provider: ClangProvider },
    /// The provider cannot emit the requested Windows ABI (Zig is GNU-only,
    /// system Clang is MSVC-only).
    AbiMismatch {
        provider: ClangProvider,
        target: String,
        expected: WindowsAbi,
        found: WindowsAbi,
    },
    /// `--pgo` was combined with a foreign `--target`.
    PgoCross,
    /// `--pgo` was requested with `zig cc` as the C provider, which does not
    /// emit LLVM profile counters.
    PgoRequiresClang,
    /// `--static` was requested for a macOS target.
    StaticMacos,
    /// The C compiler failed with `stderr`.
    CompileFailed { stderr: String },
    /// The precompiled C runtime archive could not be produced.
    RuntimeArchive { reason: String },
    /// The Rust native runtime could not be built or linked.
    NativeRt { reason: String },
    /// Rust-side IO error.
    Io(std::io::Error),
    /// A reachable stdlib native has no C runtime implementation and is not
    /// an intentional VM-only gap. The build fails before clang with the
    /// offending names listed (#715).
    UnimplementedNative { names: Vec<String> },
    /// An extern plugin call cannot cross the C ABI boundary and was
    /// silently lowered to `zz_unit()` during lowering. The build fails
    /// before clang with the offending names listed (#716).
    ExternDegraded { names: Vec<String> },
    /// AddressSanitizer/UBSan are incompatible with this build mode:
    /// static linking, full LTO, or `zig cc` each produce unresolved ASan
    /// runtime symbols at link time. Use `--dynamic` (thin LTO is fine) or
    /// `--cc clang`.
    SanitizerUnsupported { reason: String },
}

impl std::fmt::Display for BuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BuildError::NoClang => write!(
                f,
                "no clang found (tried clang, clang-23, clang-22, zig); \
                 install clang 18+ or zig for -p builds"
            ),
            BuildError::ProviderUnavailable { provider } => match provider {
                ClangProvider::Zig => write!(
                    f,
                    "`--cc zig` requested but no usable zig was found \
                     (tried managed toolchain, bundled dist/zig, PATH zig)\n\
                     hint: run `zz toolchain install`, extract a release zip with \
                     bundled zig, or drop `--cc zig` to use system clang"
                ),
                _ => write!(
                    f,
                    "`--cc clang` requested but no system clang was found \
                     (tried clang, clang-23, clang-22 on PATH)\n\
                     hint: install clang 18+ (on Windows: LLVM/Clang with the MSVC \
                     build tools), or use `--cc zig` for the bundled Zig path"
                ),
            },
            BuildError::AbiMismatch {
                provider,
                target,
                expected,
                found,
            } => write!(
                f,
                "provider `{}` cannot emit Windows target `{target}`: `{}` uses the \
                 {} ABI, but that target selects the {} ABI\n\
                 hint: drop `--target` to use the provider's Windows default, or switch \
                 provider (`--cc clang` = MSVC ABI, `--cc zig` = GNU ABI)",
                provider.name(),
                provider.name(),
                expected.label(),
                found.label()
            ),
            BuildError::PgoCross => write!(f, "Error: --pgo requires a native build target"),
            BuildError::PgoRequiresClang => write!(
                f,
                "PGO instrumentation requires system clang; zig cc does not emit \
                 profile counters\n\
                 hint: drop `--cc zig` (or use `--cc clang`) so `zz build --pgo` / \
                 `--full --` / `--optimize-max` can instrument the binary"
            ),
            BuildError::StaticMacos => write!(
                f,
                "Error: Static binaries are not supported on macOS targets"
            ),
            BuildError::CompileFailed { stderr } => {
                write!(f, "C compile failed:\n{stderr}")?;
                Ok(())
            }
            BuildError::RuntimeArchive { reason } => write!(
                f,
                "cannot build the C runtime archive: {reason}\n\
                 hint: `zz cache clean` rebuilds it"
            ),
            BuildError::NativeRt { reason } => write!(f, "native runtime link failed: {reason}"),
            BuildError::Io(e) => write!(f, "io error: {e}"),
            BuildError::UnimplementedNative { names } => {
                write!(
                    f,
                    "AOT build blocked: {} reachable stdlib native(s) have no C \
                     runtime implementation and are not intentional VM-only gaps: {}",
                    names.len(),
                    names.join(", ")
                )?;
                write!(
                    f,
                    "\n\nUse the VM (`zz run` / `zz test`) for these, or port them to the C \
                     runtime (native_impl + ffi_impl) before `-p` / `zz build`.\n\
                     Tracked VM-only gaps: std.http.listen_tls, std.http.fetch_insecure, \
                     std.http.hijack, std.sqlz.mysql.*, and pure-ZZ stdlib functions."
                )
            }
            BuildError::ExternDegraded { names } => {
                write!(
                    f,
                    "AOT build blocked: {} extern plugin call(s) cannot cross the C ABI \
                     boundary and were lowered to `zz_unit()`: {}",
                    names.len(),
                    names.join(", ")
                )?;
                write!(
                    f,
                    "\n\nFix the extern signature (only Int, Float, Bool, Str, Bytes, \
                     and void pointers cross the boundary) or port the plugin to the C \
                     runtime before `-p` / `zz build`."
                )
            }
            BuildError::SanitizerUnsupported { reason } => {
                write!(
                    f,
                    "sanitizers (ZZ_SANITIZE) are incompatible with this build: {reason}\n\
                     hint: use `--dynamic` (thin LTO + sanitizers is supported) or \
                     `--cc clang`; see `zz build --help`"
                )
            }
        }
    }
}

impl From<std::io::Error> for BuildError {
    fn from(e: std::io::Error) -> Self {
        BuildError::Io(e)
    }
}

/// Progress notifications from the codegen pipeline (#629).
///
/// The native backend reports *what it is doing* instead of leaving the
/// caller to guess: the CLI renders these as build steps, everything else
/// passes [`NoopSink`]. Every method has a no-op default so an
/// implementation only overrides the boundaries it cares about.
///
/// Contract: methods are called from the thread driving the build, except
/// [`CodegenSink::file_done`], which is called from the compiler worker
/// pool — implementations must be `Sync` and must not block for long.
pub trait CodegenSink: Sync {
    /// Generated code is being produced from the typed program.
    fn generating(&self) {}
    /// Code generation finished, yielding `files` translation units.
    fn generated(&self, _files: usize) {}
    /// Compilation starts: `total` units, of which `cached` already have a
    /// reusable object on disk.
    fn compiling(&self, _total: usize, _cached: usize) {}
    /// One translation unit finished (compiled now or served from cache).
    /// `done` is 1-based and monotonically increasing up to `total`.
    fn file_done(&self, _done: usize) {}
    /// Objects are being linked into the output binary.
    fn linking(&self) {}
    /// The binary exists and is executable.
    fn linked(&self) {}
}

/// Sink that ignores every notification; used by every caller that does not
/// render build progress (`zz run --native`, tests, benchmarks, plugins).
pub struct NoopSink;

impl CodegenSink for NoopSink {}

/// C reserved keywords that must not be emitted as bare symbol name
/// suffixes (they would collide with the language itself).
const C_KEYWORDS: &[&str] = &[
    "auto",
    "break",
    "case",
    "char",
    "const",
    "continue",
    "default",
    "do",
    "double",
    "else",
    "enum",
    "extern",
    "float",
    "for",
    "goto",
    "if",
    "inline",
    "int",
    "long",
    "register",
    "restrict",
    "return",
    "short",
    "signed",
    "sizeof",
    "static",
    "struct",
    "switch",
    "typedef",
    "union",
    "unsigned",
    "void",
    "volatile",
    "while",
    "_Alignas",
    "_Alignof",
    "_Atomic",
    "_Bool",
    "_Complex",
    "_Generic",
    "_Imaginary",
    "_Noreturn",
    "_Static_assert",
    "_Thread_local",
    "main",
];

/// Runtime symbol prefixes reserved for the embedded C runtime. User
/// symbols already carry `zz_g_`, `zz_chunk_`, or `zz_e_` prefixes, so this
/// guards the mangled suffix against colliding with runtime helpers like
/// `zz_int`, `zz_float`, `zz_arena`, etc.
const RUNTIME_SYMBOLS: &[&str] = &[
    "zz_int",
    "zz_float",
    "zz_bool",
    "zz_str",
    "zz_array",
    "zz_dict",
    "zz_arena",
    "zz_value",
    "zz_str_new",
    "zz_str_static",
    "zz_str_get",
    "zz_str_set",
    "zz_str_len",
    "zz_str_char_len",
    "zz_str_ptr",
    "zz_array_new",
    "zz_array_push",
    "zz_array_get",
    "zz_array_set",
    "zz_dict_new",
    "zz_dict_get",
    "zz_dict_set",
    "zz_index_get",
    "zz_index_trap",
    "zz_to_str",
    "zz_to_str_fmt",
    "zz_binop_cat",
    "zz_clone",
    "zz_release",
    "zz_unimplemented_native",
    "zz_float_format_raw",
    "zz_str_lower",
    "zz_str_upper",
    "zz_str_replace",
];

/// Check whether `symbol` collides with a C keyword or reserved runtime
/// symbol. Returns `true` if a suffix `_` should be appended to avoid the
/// collision.
fn is_reserved_symbol(symbol: &str) -> bool {
    if C_KEYWORDS.contains(&symbol) {
        return true;
    }
    if RUNTIME_SYMBOLS.contains(&symbol) {
        return true;
    }
    // C reserves identifiers beginning with `_` followed by an uppercase
    // letter or another underscore, and identifiers beginning with `__`.
    let bytes = symbol.as_bytes();
    bytes.len() >= 2 && bytes[0] == b'_' && (bytes[1] == b'_' || bytes[1].is_ascii_uppercase())
}

/// Append `_` to `symbol` until it no longer collides with a reserved
/// symbol. This guarantees user-defined names never shadow C keywords or
/// runtime helpers.
fn reserve_symbol(mut symbol: String) -> String {
    while is_reserved_symbol(&symbol) {
        if symbol.starts_with('_') {
            // Insert a character at the front to break the reserved `__` or
            // `_<uppercase>` prefix that C reserves in all scopes.
            symbol.insert(0, 'z');
        } else {
            symbol.push('_');
        }
    }
    symbol
}

/// Mangle a dotted ZZ name into a C identifier.
///
/// The mapping is invertible:
/// - `_` → `__` (escape underscore)
/// - `.` → `_` (dot becomes single underscore)
/// - ASCII alphanumeric → itself
/// - any other char → `_u{HEX}_` (reversible hex escape)
///
/// This guarantees `mangle("a.b") != mangle("a__b")`, preventing C symbol
/// collisions between dotted paths and bare names containing underscores.
/// The result is also checked against C keywords and runtime symbols so
/// that user-defined names never shadow reserved identifiers.
pub fn mangle(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        match c {
            '_' => out.push_str("__"),
            '.' => out.push('_'),
            c if c.is_ascii_alphanumeric() => out.push(c),
            c => {
                out.push('_');
                out.push('u');
                out.push_str(&format!("{:04x}", c as u32));
                out.push('_');
            }
        }
    }
    reserve_symbol(out)
}

/// Recover the dotted ZZ name from a C identifier produced by [`mangle`].
///
/// This is the inverse of [`mangle`] for module-qualified identifiers (the
/// shape used for struct names, e.g. `mod.Type` → `mod_Type`). It undoes the
/// reserved-symbol suffix appended by `reserve_symbol` on a best-effort
/// basis; names that `reserve_symbol` had to prefix with `z` (only possible
/// for identifiers beginning with `_`, which ZZ reserves for the wildcard)
/// are not recovered.
///
/// Round-trips every `mangle` output for names made of alphanumeric
/// characters, `.` and `_`.
pub fn demangle(mangled: &str) -> String {
    let bytes = mangled.as_bytes();
    // A single trailing `_` is the reserved-symbol suffix appended by
    // `reserve_symbol` (`int` → `int_`); an original trailing `_` mangles to
    // `__`, so a lone `_` is unambiguous.
    let end =
        if bytes.len() >= 2 && bytes[bytes.len() - 1] == b'_' && bytes[bytes.len() - 2] != b'_' {
            bytes.len() - 1
        } else {
            bytes.len()
        };

    let mut out = String::with_capacity(end);
    let mut i = 0;
    while i < end {
        if bytes[i] != b'_' {
            out.push(bytes[i] as char);
            i += 1;
            continue;
        }
        // `_uXXXX_` reversible hex escape (7 chars).
        if i + 6 < end
            && bytes[i + 1] == b'u'
            && bytes[i + 6] == b'_'
            && bytes[i + 2..i + 6].iter().all(u8::is_ascii_hexdigit)
        {
            let hex = std::str::from_utf8(&bytes[i + 2..i + 6]).unwrap_or("0");
            if let Some(c) = u32::from_str_radix(hex, 16).ok().and_then(char::from_u32) {
                out.push(c);
                i += 7;
                continue;
            }
        }
        // `__` is an escaped underscore; a lone `_` is a path separator.
        if i + 1 < end && bytes[i + 1] == b'_' {
            out.push('_');
            i += 2;
        } else {
            out.push('.');
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mangle_is_invertible_for_dotted_vs_underscore_names() {
        // The core bug: `a.b` and `a__b` must not collide.
        assert_ne!(mangle("a.b"), mangle("a__b"));
        assert_ne!(mangle("a.b.c"), mangle("a__b__c"));
        assert_ne!(mangle("foo.bar.baz"), mangle("foo__bar__baz"));
    }

    #[test]
    fn mangle_preserves_alphanumeric_names() {
        assert_eq!(mangle("hello"), "hello");
        assert_eq!(mangle("hello123"), "hello123");
        // A lone `_` mangles to `__` which C reserves, so it gets prefixed.
        assert_eq!(mangle("_"), "z__");
        assert_eq!(mangle("__"), "z____");
    }

    #[test]
    fn mangle_dots_become_single_underscore() {
        assert_eq!(mangle("a.b"), "a_b");
        assert_eq!(mangle("a.b.c"), "a_b_c");
        assert_eq!(mangle("mod.Type.method"), "mod_Type_method");
    }

    #[test]
    fn demangle_inverts_mangle_for_qualified_identifiers() {
        for name in [
            "Pt",
            "mod.Pt",
            "bench_struct_access.Pt",
            "a_b",
            "a__b",
            "a.b",
            "a.b.c",
            "mod.Type.method",
            "a.b_c",
            "a_b.c",
            "hello123",
        ] {
            assert_eq!(
                demangle(&mangle(name)),
                name,
                "round-trip failed for {name}"
            );
        }
    }

    #[test]
    fn demangle_undoes_reserved_suffix() {
        // `reserve_symbol` appends `_` to C keywords; demangle strips it.
        assert_eq!(demangle(&mangle("int")), "int");
        assert_eq!(demangle(&mangle("main")), "main");
        // A genuine trailing underscore mangles to `__` and survives.
        assert_eq!(demangle(&mangle("mod.int_")), "mod.int_");
    }

    #[test]
    fn mangle_underscores_become_double() {
        assert_eq!(mangle("a_b"), "a__b");
        assert_eq!(mangle("a__b"), "a____b");
        assert_eq!(mangle("a_b_c"), "a__b__c");
    }

    #[test]
    fn mangle_reserved_symbols_get_suffix() {
        // C keywords get a trailing `_` after mangling.
        assert_eq!(mangle("main"), "main_");
        assert_eq!(mangle("int"), "int_");
        assert_eq!(mangle("struct"), "struct_");
        // Runtime symbols with underscores get the underscore escaped to `__`,
        // which already avoids collision (e.g. `zz__int` != `zz_int`).
        assert_eq!(mangle("zz_int"), "zz__int");
        assert_eq!(mangle("zz_float"), "zz__float");
    }

    #[test]
    fn mangle_non_ascii_gets_hex_escape() {
        // Non-ASCII characters get a reversible `_u{HEX}_` escape.
        let mangled = mangle("café");
        assert!(mangled.contains("_u00e9_"));
        assert_ne!(mangled, "café");
    }

    #[test]
    fn mangle_no_double_underscore_prefix() {
        // C reserves identifiers starting with `__` or `_` + uppercase.
        // Mangling `__foo` → `____foo`, which starts with `__`; reserve_symbol
        // prefixes with `z` to break the reserved pattern.
        let mangled = mangle("__foo");
        assert!(!mangled.starts_with("__"));
        let mangled = mangle("_Foo");
        assert!(!mangled.starts_with("_F"));
    }

    #[test]
    fn windows_abi_archive_and_libdir_conventions() {
        assert_eq!(WindowsAbi::Msvc.runtime_archive(), "zz_native_rt.lib");
        assert_eq!(WindowsAbi::Gnu.runtime_archive(), "libzz_native_rt_gnu.a");
        assert_eq!(WindowsAbi::Msvc.cargo_archive(), "zz_native_rt.lib");
        assert_eq!(WindowsAbi::Gnu.cargo_archive(), "libzz_native_rt.a");
        assert_eq!(WindowsAbi::Msvc.rust_rlib_dir(), "rust-msvc");
        assert_eq!(WindowsAbi::Gnu.rust_rlib_dir(), "rust-gnu");
        assert_eq!(
            WindowsAbi::parse_triple("x86_64-pc-windows-msvc"),
            Some(WindowsAbi::Msvc)
        );
        assert_eq!(
            WindowsAbi::parse_triple("aarch64-pc-windows-msvc"),
            Some(WindowsAbi::Msvc)
        );
        assert_eq!(
            WindowsAbi::parse_triple("x86_64-pc-windows-gnu"),
            Some(WindowsAbi::Gnu)
        );
        assert_eq!(
            WindowsAbi::parse_triple("x86_64-windows-gnu"),
            Some(WindowsAbi::Gnu)
        );
        assert_eq!(WindowsAbi::parse_triple("x86_64-unknown-linux-gnu"), None);
    }

    #[test]
    fn resolve_target_windows_provider_defaults() {
        let host = "x86_64-pc-windows-msvc";
        let clang = resolve_target(ClangProvider::Clang, None, host).unwrap();
        assert_eq!(clang.triple, "x86_64-pc-windows-msvc");
        assert_eq!(clang.windows_abi, Some(WindowsAbi::Msvc));
        assert_eq!(clang.runtime_archive(), "zz_native_rt.lib");
        assert_eq!(clang.compiler_target, None);
        assert_eq!(clang.rust_triple(), "x86_64-pc-windows-msvc");

        let zig = resolve_target(ClangProvider::Zig, None, host).unwrap();
        assert_eq!(zig.triple, "x86_64-windows-gnu");
        assert_eq!(zig.windows_abi, Some(WindowsAbi::Gnu));
        assert_eq!(zig.runtime_archive(), "libzz_native_rt_gnu.a");
        assert_eq!(zig.compiler_target.as_deref(), Some("x86_64-windows-gnu"));
        assert_eq!(zig.rust_triple(), "x86_64-pc-windows-gnu");
    }

    #[test]
    fn resolve_target_rejects_provider_abi_mismatch() {
        let host = "x86_64-pc-windows-msvc";
        let err =
            resolve_target(ClangProvider::Zig, Some("x86_64-pc-windows-msvc"), host).unwrap_err();
        assert!(matches!(err, BuildError::AbiMismatch { .. }));
        let msg = err.to_string();
        assert!(msg.contains("GNU"), "{msg}");
        assert!(msg.contains("MSVC"), "{msg}");
        assert!(msg.contains("--cc clang"), "{msg}");

        let err =
            resolve_target(ClangProvider::Clang, Some("x86_64-windows-gnu"), host).unwrap_err();
        assert!(matches!(err, BuildError::AbiMismatch { .. }));

        // Matching explicit targets are canonicalized per provider.
        let zig = resolve_target(
            ClangProvider::Zig,
            Some("x86_64-pc-windows-gnu"),
            "x86_64-unknown-linux-gnu",
        )
        .unwrap();
        assert_eq!(zig.triple, "x86_64-windows-gnu");
        assert_eq!(zig.compiler_target.as_deref(), Some("x86_64-windows-gnu"));
        let clang = resolve_target(
            ClangProvider::Clang,
            Some("aarch64-windows-msvc"),
            "x86_64-unknown-linux-gnu",
        )
        .unwrap();
        assert_eq!(clang.triple, "aarch64-pc-windows-msvc");
    }

    #[test]
    fn zig_target_normalization_strips_vendor_and_darwin() {
        let z = |t: &str| {
            resolve_target(ClangProvider::Zig, Some(t), "x86_64-unknown-linux-gnu").unwrap()
        };
        assert_eq!(z("aarch64-unknown-linux-gnu").triple, "aarch64-linux-gnu");
        assert_eq!(z("x86_64-unknown-linux-musl").triple, "x86_64-linux-musl");
        assert_eq!(z("aarch64-apple-darwin").triple, "aarch64-macos");
        assert_eq!(z("x86_64-apple-darwin").triple, "x86_64-macos");
        assert_eq!(
            z("aarch64-apple-darwin").rust_triple(),
            "aarch64-apple-darwin"
        );
        // Clang keeps the raw triple.
        let c = resolve_target(
            ClangProvider::Clang,
            Some("aarch64-apple-darwin"),
            "x86_64-unknown-linux-gnu",
        )
        .unwrap();
        assert_eq!(c.triple, "aarch64-apple-darwin");
        assert_eq!(c.compiler_target.as_deref(), Some("aarch64-apple-darwin"));
    }

    #[test]
    fn provider_unavailable_message_is_actionable() {
        let zig = BuildError::ProviderUnavailable {
            provider: ClangProvider::Zig,
        }
        .to_string();
        assert!(zig.contains("--cc zig"), "{zig}");
        assert!(zig.contains("zz toolchain install"), "{zig}");
        let clang = BuildError::ProviderUnavailable {
            provider: ClangProvider::Clang,
        }
        .to_string();
        assert!(clang.contains("--cc clang"), "{clang}");
        assert!(clang.contains("--cc zig"), "{clang}");
    }
}
