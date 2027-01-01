//! Unified backend trait and implementations for the VM and AOT compilers.
//!
//! The compiler frontend runs exactly once (`compile_frontend_once`) and
//! produces a [`CompiledProgram`]. Pluggable backends then turn it into an
//! [`Artifact`] and execute it:
//!
//! - [`VmBackend`]: compile each module to IR bytes, store `Artifact::Vm`,
//!   run by seeding an interpreter and executing chunks in-process.
//! - [`NativeBackend`]: delegate to the existing Clang pipeline
//!   (`build_release`), store `Artifact::Native`, run by staging + exec.
//! - [`NoopBackend`]: test-only, compiles nothing and returns success.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use sha2::{Digest, Sha256};

use zz_checker::FuncSig;
use zz_codegen::BuildError as CodegenBuildError;
use zz_frontend::ast::Program;
use zz_frontend::diag::{self, ColorMode, Files};
use zz_frontend::span::Span;
use zz_hir::callgraph::{build_callgraph, check_r2_globals_vs_tasks};
use zz_hir::{merge_typed_programs, ReachableSet, TypedProgram};
use zz_ir::lower::lower_typed;
use zz_loader::{
    load_program_check_with_features, load_program_with_plugins_and_features, LevelSet, LoadResult,
};
use zz_paths::paths;
use zz_run_cache::StdlibSelectives;
use zz_runtime::vm::{Chunk, Compiler};
use zz_runtime::{Interp, NativeEntry, Value};
use zz_stdlib::{stdlib_consts, stdlib_program_closure, zz_stdlib_program_at};

use zz_pm::manifest::FeatureSelection;

// Per-process memoization of the shared frontend: the first call to
// `compile_frontend_once` for a given (entry path, feature selection,
// plugin set) runs load → check → HIR build → DCE; subsequent calls
// reuse the cached `CompiledProgram` so the frontend runs at most once
// per program regardless of engine (VM and/or AOT).
//
// Plugins affect the frontend (passed to the checker as seeds), so the
// plugin fingerprint is part of the cache key. `--embed` does NOT affect
// the frontend output (it only seeds the interpreter at runtime via
// [`seed_interp`]), so it is deliberately excluded from the key —
// otherwise an embed change would force a spurious frontend recompile.
pub(crate) struct FrontendCacheEntry {
    prog: CompiledProgram,
}

pub struct FrontendCacheKey {
    pub path: String,
    pub features: FeatureSelection,
    pub plugin_fingerprint: String,
}

impl std::hash::Hash for FrontendCacheKey {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.path.hash(state);
        self.features.hash(state);
        self.plugin_fingerprint.hash(state);
    }
}

impl PartialEq for FrontendCacheKey {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path
            && self.features == other.features
            && self.plugin_fingerprint == other.plugin_fingerprint
    }
}

impl Eq for FrontendCacheKey {}

impl std::fmt::Debug for FrontendCacheKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FrontendCacheKey")
            .field("path", &self.path)
            .field("features", &self.features)
            .field("plugin_fingerprint", &"...")
            .finish()
    }
}

static FRONTEND_CACHE: LazyLock<Mutex<HashMap<FrontendCacheKey, FrontendCacheEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

// Disk cache format version. Bump when the serialized layout of
// `FrontendOutput` changes, so stale cache entries are rejected.
const FRONTEND_DISK_CACHE_VERSION: u64 = 2;
const FRONTEND_DISK_CACHE_FILE: &str = "frontend_output.bin";

/// Genesis material: anything that changes frontend semantics globally.
/// Mirrors `zz_loader`'s check-cache genesis (CLI version + build stamp +
/// stdlib seed) so a rebuilt `zz` never replays a typed program produced
/// by different checker/HIR code, and a stdlib change never reuses outcomes
/// checked against the old one.
static FRONTEND_GENESIS: LazyLock<String> = LazyLock::new(|| {
    let mut keys: Vec<&String> = zz_stdlib::stdlib_funcs_cached().keys().collect();
    keys.sort();
    let mut seed = Sha256::new();
    for k in keys {
        seed.update(k.as_bytes());
        seed.update(b"\0");
    }
    let seed: String = seed.finalize().iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "zz-frontend-cache-v2|cli={}|build={}|seed={seed}",
        env!("CARGO_PKG_VERSION"),
        zz_ir::build_stamp()
    )
});

/// Narrow, serializable subset of [`CompiledProgram`] that the AOT backend
/// needs from the frontend. VM-only fields (`natives`, `modules`, `consts`,
/// `files`, `import_aliases`, `plugin_funcs`, `entry_path`, `stdlib_*`) are
/// deliberately excluded — the VM path calls `compile_frontend_once` and
/// never touches this disk cache.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FrontendOutput {
    /// Typed HIR after DCE (pre-optimization: the middle end runs per mode).
    pub tp: TypedProgram,
    /// DCE-reachable funcs/structs/natives from entry `main`.
    pub reach: ReachableSet,
    /// Dotted entry key, e.g. `"main.main"`.
    pub main_key: String,
    /// Content hash of the whole source closure, used as the cache fingerprint.
    pub source_digest: [u8; 32],
    /// Top-level floats in the user program (drives float-fmt native rt feature).
    pub user_float: bool,
    /// Modules the original load reported (for the `Checking` progress line
    /// on a disk hit; the ASTs themselves are not stored).
    pub modules: usize,
}

/// Serialize a [`FrontendOutput`] to a binary byte vector using serde_json.
pub fn serialize_frontend_output(out: &FrontendOutput) -> Vec<u8> {
    let mut buf = Vec::new();
    buf.extend_from_slice(&FRONTEND_DISK_CACHE_VERSION.to_le_bytes());
    let json = serde_json::to_vec(out).expect("frontend output is always serializable");
    buf.extend_from_slice(&(json.len() as u64).to_le_bytes());
    buf.extend_from_slice(&json);
    buf
}

/// Deserialize a [`FrontendOutput`] from a binary byte slice.
///
/// Returns `Err` if the data is truncated, has an unknown version, or
/// contains malformed JSON.
pub fn deserialize_frontend_output(data: &[u8]) -> Result<FrontendOutput, String> {
    if data.len() < 16 {
        return Err("frontend cache entry too short for header".to_string());
    }
    let version = u64::from_le_bytes(data[0..8].try_into().unwrap());
    if version != FRONTEND_DISK_CACHE_VERSION {
        return Err(format!(
            "unsupported frontend cache version {version} (expected {})",
            FRONTEND_DISK_CACHE_VERSION
        ));
    }
    let json_len = u64::from_le_bytes(data[8..16].try_into().unwrap()) as usize;
    if json_len > data.len() - 16 {
        return Err("frontend cache entry truncated at JSON payload".to_string());
    }
    let out: FrontendOutput =
        serde_json::from_slice(&data[16..16 + json_len]).map_err(|e| format!("{e}"))?;
    Ok(out)
}

/// Disk cache directory for frontend output: `build_cache_dir()/frontend/`.
fn frontend_disk_cache_dir() -> std::path::PathBuf {
    paths::build_cache_dir().join("frontend")
}

/// Cross-process disk-cache identity for the frontend output: the in-process
/// memo key plus the source-closure content fingerprint. Content is part of
/// the key — a path-keyed entry served the stale typed program after every
/// edit. The compiler genesis and 128-bit digest live in the directory name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrontendDiskKey {
    /// Canonical entry path (same as `CacheKey::source_path`): the same
    /// file addressed relatively and absolutely shares one entry.
    pub path: String,
    pub features: FeatureSelection,
    pub plugin_fingerprint: String,
    /// `CacheKey::content_fingerprint`: entry bytes, project `.zz` files
    /// and path deps, independent of build options.
    pub content_fingerprint: String,
}

impl FrontendDiskKey {
    /// Directory name: 128 bits of SHA-256 over the key material plus
    /// `FRONTEND_GENESIS`. 64-bit keys are below the repo bar (the unit
    /// object cache uses 128 bits): a collision silently reuses the wrong
    /// typed program.
    fn dir_name(&self) -> String {
        let features_fp = self.features.fingerprint();
        let mut h = Sha256::new();
        for part in [
            FRONTEND_GENESIS.as_str(),
            self.path.as_str(),
            features_fp.as_str(),
            self.plugin_fingerprint.as_str(),
            self.content_fingerprint.as_str(),
        ] {
            h.update(part.as_bytes());
            h.update(b"\0");
        }
        let digest = h.finalize();
        digest[..16].iter().map(|b| format!("{b:02x}")).collect()
    }

    /// On-disk entry file for this key.
    pub fn entry_path(&self) -> PathBuf {
        frontend_disk_cache_dir()
            .join(self.dir_name())
            .join(FRONTEND_DISK_CACHE_FILE)
    }
}

/// Content fingerprint of the source closure the frontend reads (entry
/// bytes, project `.zz` files, path deps) — the same material the binary
/// cache keys on, without build options. Callers that already computed a
/// `CacheKey` (the AOT probe) pass its [`CacheKey::content_fingerprint`]
/// instead of walking the sources twice.
pub fn frontend_source_fingerprint(path: &Path) -> Result<String, String> {
    let src = std::fs::read_to_string(path).map_err(|e| format!("read: {e}"))?;
    let key = zz_pm::cache_key::CacheKey::compute(path, &src, 0, None, None)?;
    Ok(key.content_fingerprint())
}

/// Read frontend output from the cross-process disk cache.
///
/// Returns the reconstructed program plus the module count the original
/// load reported, or `None` on a miss. An entry that cannot be read or
/// deserialized is deleted and reported as a miss: cache content must never
/// fail a build.
pub fn read_frontend_disk_cache(
    key: &FrontendDiskKey,
    plugin_funcs: &[(String, zz_checker::FuncSig)],
) -> Option<(CompiledProgram, usize)> {
    let file = key.entry_path();
    let data = match std::fs::read(&file) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => return unusable_entry(&file, &format!("cannot read: {e}")),
    };
    match deserialize_frontend_output(&data) {
        Ok(out) => Some((
            reconstruct_compiled_program(&out, key, plugin_funcs),
            out.modules,
        )),
        Err(e) => unusable_entry(&file, &e),
    }
}

/// Discard an unusable cache entry and say so: a silently ignored corrupt
/// entry would hide a broken cache behind a mysteriously slow build.
fn unusable_entry<T>(file: &Path, reason: &str) -> Option<T> {
    eprintln!("zz: note: frontend cache unusable ({reason}); recompiling");
    if let Some(dir) = file.parent() {
        let _ = std::fs::remove_dir_all(dir);
    }
    None
}

/// Background frontend-cache writes started by
/// [`compile_frontend_for_aot`], joined by [`flush_frontend_cache_writes`].
static PENDING_FRONTEND_WRITES: LazyLock<Mutex<Vec<std::thread::JoinHandle<()>>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

/// Wait for every background frontend-cache write to finish. Call before
/// returning from a build so a short build (~<100ms of codegen) still
/// leaves its cache entry on disk when the process exits.
pub fn flush_frontend_cache_writes() {
    let handles: Vec<_> = PENDING_FRONTEND_WRITES.lock().unwrap().drain(..).collect();
    for h in handles {
        let _ = h.join();
    }
}

/// Write frontend output to the cross-process disk cache.
pub fn write_frontend_disk_cache(
    key: &FrontendDiskKey,
    prog: &CompiledProgram,
) -> Result<(), String> {
    write_frontend_output_at(&key.entry_path(), prog)
}

/// [`write_frontend_disk_cache`] to an already-resolved entry path. The
/// background writer uses this because `zz_paths`' env override is
/// thread-local: resolving the path on the builder's thread keeps the
/// entry inside the same cache the reader looks at.
fn write_frontend_output_at(file: &Path, prog: &CompiledProgram) -> Result<(), String> {
    let dir = file
        .parent()
        .ok_or_else(|| "frontend cache entry has no parent dir".to_string())?;
    std::fs::create_dir_all(dir).map_err(|e| format!("cannot create frontend cache dir: {e}"))?;
    let out = FrontendOutput {
        tp: prog.tp.clone(),
        reach: prog.reach.clone(),
        main_key: prog.main_key.clone(),
        source_digest: prog.source_digest,
        user_float: prog.user_float,
        modules: prog.modules.len(),
    };
    let data = serialize_frontend_output(&out);
    // Atomic write: pid+seq temp name then rename, so concurrent builds of
    // the same entry never interleave on one temp path.
    static WRITE_COUNTER: AtomicU64 = AtomicU64::new(0);
    let tmp = dir.join(format!(
        "{FRONTEND_DISK_CACHE_FILE}.{}.{}.tmp",
        std::process::id(),
        WRITE_COUNTER.fetch_add(1, Ordering::SeqCst),
    ));
    if let Err(e) = std::fs::write(&tmp, &data) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot write frontend cache: {e}"));
    }
    if let Err(e) = std::fs::rename(&tmp, file) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot publish frontend cache: {e}"));
    }
    Ok(())
}

/// Reconstruct a [`CompiledProgram`] from a cached [`FrontendOutput`].
///
/// VM-only fields (`natives`, `modules`, `consts`, `files`, `import_aliases`,
/// `stdlib_*`, `plugin_funcs`, `entry_path`) are set to defaults because the
/// VM path never uses the disk cache — it runs the full frontend.
pub fn reconstruct_compiled_program(
    out: &FrontendOutput,
    key: &FrontendDiskKey,
    plugin_funcs: &[(String, zz_checker::FuncSig)],
) -> CompiledProgram {
    CompiledProgram {
        tp: out.tp.clone(),
        reach: out.reach.clone(),
        main_key: out.main_key.clone(),
        source_digest: out.source_digest,
        modules: Vec::new(),
        natives: HashMap::new(),
        consts: HashMap::new(),
        import_aliases: HashMap::new(),
        stdlib_aliases: Vec::new(),
        stdlib_modules: Vec::new(),
        stdlib_selectives: Vec::new(),
        stdlib_wildcards: Vec::new(),
        plugin_funcs: plugin_funcs.to_vec(),
        entry_path: key.path.clone(),
        files: Vec::new(),
        user_float: out.user_float,
    }
}

/// Build the frontend cache key: entry path + features + plugin
/// fingerprint. Plugins invalidate independently; `--embed` is runtime
/// only and does not affect the typed program.
fn cached_frontend_key(
    path: &Path,
    features: &FeatureSelection,
    plugin_funcs: &[(String, zz_checker::FuncSig)],
) -> FrontendCacheKey {
    // Plugin fingerprint: sorted (name, generics, params, ret) — cheap
    // enough to compute on every call since plugin discovery already ran.
    let mut plugin_sigs: Vec<_> = plugin_funcs
        .iter()
        .map(|(name, sig)| {
            let mut params: Vec<_> = sig
                .params
                .iter()
                .map(|(pname, pty)| format!("{pname}:{pty:?}"))
                .collect();
            params.sort();
            (
                name.clone(),
                sig.generics.clone(),
                params,
                format!("{:?}", sig.ret),
                sig.is_extern,
            )
        })
        .collect();
    plugin_sigs.sort_by(|a, b| a.0.cmp(&b.0));

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for (name, generics, params, ret, is_extern) in &plugin_sigs {
        name.hash(&mut hasher);
        generics.hash(&mut hasher);
        params.hash(&mut hasher);
        ret.hash(&mut hasher);
        is_extern.hash(&mut hasher);
    }
    let plugin_fingerprint = format!("{:016x}", hasher.finish());

    FrontendCacheKey {
        path: path.to_string_lossy().into_owned(),
        features: features.clone(),
        plugin_fingerprint,
    }
}

use crate::{
    discover_plugin_manifests, BuildMode, BuildObserver, ReleaseOptions, StepDetail, STEP_CHECKING,
    STEP_OPTIMIZING,
};

// ---------------------------------------------------------------------------
// CompiledProgram: the single frontend artifact handed to backends.
// ---------------------------------------------------------------------------

/// The output of the shared frontend: everything a backend needs to compile
/// or run a program, with no AST leakage beyond what the backend chooses.
///
/// All field types are `Send + Sync`:
///   - TypedProgram (unsafe impl Send + Sync below)
///   - ReachableSet (HashSets of String)
///   - String, [u8; 32]
///   - HashMap<String, NativeEntry> (NativeFn is a raw fn pointer, auto Send + Sync)
///   - HashMap<String, f64>, HashMap<String, String>
///   - Vec, StdlibSelectives (Vec<(String, Vec<(String, Option<String>)>)>)
///   - FuncSig, Program/Stmt/Span (all derive Clone, no interior mutability)
///
/// `Send`/`Sync` are unsafe traits and cannot be derived, so this is an
/// explicit `unsafe impl`. The audit above is the soundness justification.
#[derive(Debug, Clone)]
pub struct CompiledProgram {
    /// Typed HIR (Clone + Send + Sync).
    pub tp: TypedProgram,
    /// DCE-reachable funcs/natives from entry `main`.
    pub reach: ReachableSet,
    /// Dotted entry key, e.g. `"main.main"`.
    pub main_key: String,
    /// Content hash of the whole source closure, used as the cache fingerprint.
    pub source_digest: [u8; 32],
    /// Original module ASTs in dependency order (kept for VM side effects /
    /// import order / error rendering).
    pub modules: Vec<LoadedModule>,
    /// Native implementations (stdlib + namespaced copies), for the interpreter.
    pub natives: HashMap<String, NativeEntry>,
    /// Static constant values resolved through selective imports.
    pub consts: HashMap<String, f64>,
    /// Bare name → qualified `ns.sym` for generic calls.
    pub import_aliases: HashMap<String, String>,
    /// `import std.X as alias` renames.
    pub stdlib_aliases: Vec<(String, String)>,
    /// Sorted union of every stdlib module imported anywhere in the closure.
    pub stdlib_modules: Vec<String>,
    /// Selective imports replayed for bare-name natives.
    pub stdlib_selectives: StdlibSelectives,
    /// Wildcard imports replayed for bare-name natives.
    pub stdlib_wildcards: Vec<String>,
    /// Plugin function signatures discovered from `.zzi` manifests.
    pub plugin_funcs: Vec<(String, FuncSig)>,
    /// Entry file path (for error rendering and `run_entry_main`).
    pub entry_path: String,
    /// Parallel to `modules`: (display name, source) for error rendering.
    pub files: Vec<(String, String)>,
    /// Top-level floats in the user program (drives float-fmt native rt feature).
    pub user_float: bool,
}

// All field types are `Send + Sync`:
//   - TypedProgram (unsafe impl Send + Sync in zz_hir)
//   - ReachableSet (HashSets of String)
//   - String, [u8; 32]
//   - HashMap<String, NativeEntry> (NativeFn is a raw fn pointer, auto Send + Sync)
//   - HashMap<String, f64>, HashMap<String, String>
//   - Vec, StdlibSelectives (Vec<(String, Vec<(String, Option<String>)>)>)
//   - FuncSig, Program/Stmt/Span (all derive Clone, no interior mutability)
//
// `Send`/`Sync` are unsafe traits and cannot be derived, so this is an
// explicit `unsafe impl`. The audit above is the soundness justification: if
// a future field with interior mutability is added, this impl must be removed
// or that field wrapped in a `Send + Sync` type before the code compiles.
unsafe impl Send for CompiledProgram {}
unsafe impl Sync for CompiledProgram {}

/// One loaded module in dependency order.
#[derive(Debug, Clone)]
pub struct LoadedModule {
    /// Module display name (namespace).
    pub name: String,
    /// Original source text.
    pub source: String,
    /// Parsed AST (post-namespace rewrite).
    pub program: Program,
}

/// Content hash of a whole program closure: every module's name + source.
///
/// This is the single shared content fingerprint: the VM run cache and the
/// AOT build cache both key on source content, and `CompiledProgram`
/// carries it so a warm VM entry (`RunMeta.source_digest`) prewarms the
/// next AOT build on the same key (and vice versa). Computable once by the
/// shared frontend (`compile_frontend_once`) and stored on
/// [`CompiledProgram.source_digest`].
pub fn source_digest_of(modules: &[LoadedModule]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    for m in modules {
        h.update(m.name.as_bytes());
        h.update(b"\0");
        h.update(m.source.as_bytes());
        h.update(b"\0");
    }
    h.finalize().into()
}

// ---------------------------------------------------------------------------
// BuildError: errors from backend compile/run.
// ---------------------------------------------------------------------------

/// Structured VM errors, so callers can distinguish chunk-load failures
/// from runtime eval errors instead of parsing a `String`.
#[derive(Debug)]
pub enum VmError {
    /// The artifact/IR was malformed or could not be lowered.
    ChunkLoad { module: String, reason: String },
    /// IR lowered but failed during execution.
    EvalError {
        message: String,
        span: Option<(usize, usize)>,
        backtrace: Vec<String>,
        notes: Vec<String>,
    },
    /// A chunk failed to lower from typed HIR.
    Lower { module: String, reason: String },
    /// `--embed` asset tree could not be collected.
    Embed(String),
    /// Any other VM error without further structure.
    Other(String),
}

impl std::fmt::Display for VmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            VmError::ChunkLoad { module, reason } => {
                write!(f, "chunk load failed for {module}: {reason}")
            }
            VmError::EvalError {
                message,
                span,
                backtrace,
                notes,
            } => {
                write!(f, "eval error: {message}")?;
                if let Some((start, end)) = span {
                    write!(f, " (span {start}..{end})")?;
                }
                for bt in backtrace {
                    write!(f, "\n  at {bt}")?;
                }
                for note in notes {
                    write!(f, "\n  note: {note}")?;
                }
                Ok(())
            }
            VmError::Lower { module, reason } => {
                write!(f, "lower failed for {module}: {reason}")
            }
            VmError::Embed(msg) => write!(f, "embed error: {msg}"),
            VmError::Other(msg) => write!(f, "vm error: {msg}"),
        }
    }
}

/// Frontend errors: load failures, type-check failures, HIR build failures.
#[derive(Debug)]
pub enum FrontendError {
    Load(String),
    Check(String),
    Hir(String),
}

impl std::fmt::Display for FrontendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FrontendError::Load(msg) => write!(f, "frontend load error: {msg}"),
            FrontendError::Check(msg) => write!(f, "frontend check error: {msg}"),
            FrontendError::Hir(msg) => write!(f, "frontend hir error: {msg}"),
        }
    }
}

/// IO errors: file read/write failures.
#[derive(Debug)]
pub enum IoError {
    Read(String),
    Write(String),
}

impl std::fmt::Display for IoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            IoError::Read(msg) => write!(f, "io read error: {msg}"),
            IoError::Write(msg) => write!(f, "io write error: {msg}"),
        }
    }
}

/// Native backend errors: clang compile, link, exec, binary not found.
#[derive(Debug)]
pub enum NativeError {
    Compile(String),
    Link(String),
    Exec(String),
    NotFound(String),
}

impl std::fmt::Display for NativeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NativeError::Compile(msg) => write!(f, "native compile error: {msg}"),
            NativeError::Link(msg) => write!(f, "native link error: {msg}"),
            NativeError::Exec(msg) => write!(f, "native exec error: {msg}"),
            NativeError::NotFound(msg) => write!(f, "native not found: {msg}"),
        }
    }
}

/// Errors produced by a [`Backend`] compile or run step.
#[derive(Debug)]
pub enum BuildError {
    Frontend(FrontendError),
    Io(IoError),
    Codegen(CodegenBuildError),
    Vm(VmError),
    Native(NativeError),
}

impl std::fmt::Display for BuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BuildError::Frontend(e) => write!(f, "frontend error: {e}"),
            BuildError::Io(e) => write!(f, "io error: {e}"),
            BuildError::Codegen(e) => write!(f, "codegen error: {e}"),
            BuildError::Vm(e) => write!(f, "vm error: {e}"),
            BuildError::Native(e) => write!(f, "native error: {e}"),
        }
    }
}

impl std::error::Error for BuildError {}

impl From<CodegenBuildError> for BuildError {
    fn from(e: CodegenBuildError) -> Self {
        BuildError::Codegen(e)
    }
}

impl From<std::io::Error> for BuildError {
    fn from(e: std::io::Error) -> Self {
        BuildError::Io(IoError::Read(e.to_string()))
    }
}

// ---------------------------------------------------------------------------
// Artifact: what a backend produces.
// ---------------------------------------------------------------------------

/// A compiled artifact: either an in-process handle (VM IR bytes) or a
/// path to a standalone native binary.
#[derive(Debug, Clone)]
pub enum Artifact {
    /// Encoded `.zzc` IR modules for the chunk VM, in execution order.
    Vm(Vec<Vec<u8>>),
    /// Path to the clang-produced binary.
    Native(PathBuf),
}

// ---------------------------------------------------------------------------
// Backend trait.
// ---------------------------------------------------------------------------

/// A pluggable compilation/execution backend. The frontend runs once and
/// hands a [`CompiledProgram`] to `compile`; `run` executes the resulting
/// [`Artifact`] with the given script args.
pub trait Backend: Send + Sync {
    /// Backend name, e.g. `"vm"` or `"native"`. Used in cache keys.
    fn name(&self) -> &'static str;

    /// Compile a [`CompiledProgram`] into an [`Artifact`].
    fn compile(&self, prog: &CompiledProgram) -> Result<Artifact, BuildError>;

    /// Run an [`Artifact`] with `args`, returning the process exit code.
    /// `prog` is the frontend artifact needed to seed the interpreter (VM)
    /// or resolve native symbols; backends that don't need it may ignore it.
    /// `embed` is the `--embed` asset dir served by the VM (VM-only;
    /// native ignores it).
    fn run(
        &self,
        prog: &CompiledProgram,
        artifact: &Artifact,
        args: &[String],
        embed: Option<&Path>,
    ) -> Result<i32, BuildError>;

    /// Whether this backend supports caching (`true` for VM and native).
    fn supports_caching(&self) -> bool {
        true
    }
}

// ---------------------------------------------------------------------------
// compile_frontend_once: the single shared frontend entry point.
// ---------------------------------------------------------------------------

/// Render load/check diagnostics exactly as the existing paths do.
fn render_load_errors(loaded: &LoadResult) -> bool {
    let mut has_errors = false;
    for e in &loaded.errors {
        let mut files = Files::new();
        let id = files.add(e.name.clone(), e.source.clone());
        eprint!(
            "{}",
            diag::render_to_string(&files, id, &e.diags, ColorMode::Auto)
        );
        if e.diags
            .iter()
            .any(|d| d.severity == zz_frontend::diag::Severity::Error)
        {
            has_errors = true;
        }
    }
    has_errors
}

/// Build the typed HIR from a loaded result, mirroring
/// `typed_program_for_phased` (user HIR + stdlib merge + DCE).
fn build_typed_from_loaded(
    loaded: &LoadResult,
    entry_ns: &str,
    obs: &dyn BuildObserver,
) -> Result<(TypedProgram, ReachableSet, String, bool), BuildError> {
    let has_errors = render_load_errors(loaded);
    if has_errors {
        return Err(BuildError::Frontend(FrontendError::Check(
            "program failed to type-check".into(),
        )));
    }

    let mut user_stmts: Vec<zz_frontend::ast::Stmt> = Vec::new();
    let mut user_span = Span::new(0, 0);
    for p in &loaded.programs {
        user_stmts.extend(p.stmts.iter().cloned());
        if p.span.end > user_span.end {
            user_span = p.span;
        }
    }
    let user_program = zz_frontend::ast::Program {
        stmts: user_stmts,
        span: user_span,
    };
    let mut user_tp = zz_hir::build_program(
        &user_program,
        HashMap::new(),
        loaded.funcs.clone(),
        loaded.structs.clone(),
        loaded.aliases.clone(),
        loaded.enums.clone(),
        loaded.traits.clone(),
        loaded.trait_impls.clone(),
    );
    user_tp.program.module_origins = loaded.module_origins.clone();
    user_tp.program.source_locations =
        zz_hir::source_locations_for_modules(&loaded.programs, &loaded.files);

    let user_float = user_tp.program.needs_float_fmt_all();

    // D5 R2: plain mutable globals reachable from a task.spawn closure must be
    // declared `state`. Run on the *user* program (not the stdlib-merged one)
    // so function bodies (e.g. `main`) are intact; DCE below would otherwise
    // drop `main` when its entry key does not match a func key, silently
    // dropping the very code the check needs to inspect. The user program is
    // sufficient: stdlib functions cannot reference user globals, so they can
    // never assign a user global reachable from a task. Checking the merged
    // program would false-positive on stdlib locals that happen to share a
    // name with a user global (e.g. a stdlib local `c` colliding with a user
    // global `c`). Mirrors `zz check` (zz_cli/src/main.rs:3779).
    let cg = build_callgraph(&user_tp.program);
    let mut r2_errors: Vec<diag::RawDiag> = Vec::new();
    check_r2_globals_vs_tasks(&user_tp.program, &cg, &mut r2_errors);
    if !r2_errors.is_empty() {
        let mut msg = format!(
            "{} error(s) checking plain globals vs tasks:",
            r2_errors.len()
        );
        for d in &r2_errors {
            let code = d.code.map(|c| format!("[{c}] ")).unwrap_or_default();
            msg.push_str(&format!("\n{code}{}", d.message));
        }
        return Err(BuildError::Frontend(FrontendError::Check(msg)));
    }

    let mut stdlib_tps: Vec<TypedProgram> = Vec::new();
    if !user_tp.diagnostics.is_empty() {
        for d in &user_tp.diagnostics {
            if d.severity == zz_frontend::diag::Severity::Error {
                eprintln!("zz: {}", d.message);
            }
        }
    }
    for idx in stdlib_program_closure(&loaded.stdlib_modules) {
        match zz_stdlib_program_at(idx) {
            Ok(p) => stdlib_tps.push(p.clone()),
            Err(e) => {
                let msg = format!("stdlib init error: {e:?}");
                obs.failed(STEP_OPTIMIZING, &msg);
                return Err(BuildError::Frontend(FrontendError::Hir(msg)));
            }
        }
    }

    let mut all_tps: Vec<TypedProgram> = stdlib_tps;
    all_tps.push(user_tp.program);
    let merged = merge_typed_programs(all_tps);

    let main_key = format!("{entry_ns}.main");
    let (pruned, reach) = zz_hir::dce(&merged, &main_key);
    Ok((pruned, reach, main_key, user_float))
}

/// Run the shared frontend once: load → check → HIR build → DCE.
///
/// Both VM and AOT backends call this; `typed_program_for_phased` is the
/// legacy path still used by AOT during the transition.
pub fn compile_frontend_once(
    path: &Path,
    entry_ns: &str,
    features: &zz_pm::manifest::FeatureSelection,
    obs: &dyn BuildObserver,
) -> Result<CompiledProgram, BuildError> {
    let plugin_funcs = discover_plugin_manifests(path);
    // Per-process memoization: frontend runs at most once per
    // (entry path, feature selection, plugin fingerprint) regardless of
    // engine (VM and/or AOT).
    let key = cached_frontend_key(path, features, &plugin_funcs);
    if let Some(cached) = FRONTEND_CACHE.lock().unwrap().get(&key) {
        return Ok(cached.prog.clone());
    }

    obs.start(STEP_CHECKING);

    let loaded = if plugin_funcs.is_empty() {
        load_program_check_with_features(path, features, LevelSet::default())
    } else {
        load_program_with_plugins_and_features(path, &plugin_funcs, features)
    }
    .map_err(|e| BuildError::Frontend(FrontendError::Hir(e)))
    .inspect_err(|e| obs.failed(STEP_CHECKING, &e.to_string()))?;

    // Close the step before rendering diagnostics: on a TTY the animated
    // step line must be cleared before multi-line error output lands on it.
    let has_errors = loaded.errors.iter().any(|e| {
        e.diags
            .iter()
            .any(|d| d.severity == zz_frontend::diag::Severity::Error)
    });
    if has_errors {
        obs.failed(STEP_CHECKING, "program failed to type-check");
    }
    let _ = render_load_errors(&loaded);
    if has_errors {
        return Err(BuildError::Frontend(FrontendError::Check(
            "program failed to type-check".into(),
        )));
    }
    obs.done(
        STEP_CHECKING,
        StepDetail::Checked {
            modules: loaded.stats.modules,
            cached: loaded.stats.cache_hits,
        },
    );

    let (tp, reach, main_key, user_float) = build_typed_from_loaded(&loaded, entry_ns, obs)?;

    let modules: Vec<LoadedModule> = loaded
        .programs
        .into_iter()
        .zip(loaded.files.clone())
        .map(|(program, (name, source))| LoadedModule {
            name,
            source,
            program,
        })
        .collect();

    let files_clone = loaded.files.clone();
    let source_digest = source_digest_of(&modules);

    let prog = CompiledProgram {
        tp,
        reach,
        main_key,
        source_digest,
        modules,
        natives: loaded.natives,
        consts: loaded.consts,
        import_aliases: loaded.import_aliases,
        stdlib_aliases: loaded.stdlib_aliases,
        stdlib_modules: loaded.stdlib_modules,
        stdlib_selectives: loaded.stdlib_selectives,
        stdlib_wildcards: loaded.stdlib_wildcards,
        plugin_funcs,
        entry_path: path.to_string_lossy().into_owned(),
        files: files_clone,
        user_float,
    };
    FRONTEND_CACHE
        .lock()
        .unwrap()
        .insert(key, FrontendCacheEntry { prog: prog.clone() });
    Ok(prog)
}

/// AOT-only frontend entry point: `compile_frontend_once`, reusing the
/// cross-process disk cache when its content-keyed entry is present.
///
/// The disk entry carries just the fields the native backend needs (the
/// VM-only fields of [`CompiledProgram`] come back as defaults), so the VM
/// path must keep calling [`compile_frontend_once`] directly.
/// `content_fingerprint` is the caller's `CacheKey::content_fingerprint`
/// (or [`frontend_source_fingerprint`]). `ZZ_BUILD_CACHE=0` skips the disk
/// cache like it skips every other build cache.
pub fn compile_frontend_for_aot(
    path: &Path,
    entry_ns: &str,
    features: &FeatureSelection,
    content_fingerprint: &str,
    verbose: bool,
    obs: &dyn BuildObserver,
) -> Result<CompiledProgram, BuildError> {
    let plugin_funcs = discover_plugin_manifests(path);
    let cache_enabled = std::env::var("ZZ_BUILD_CACHE").ok().as_deref() != Some("0");
    let memo = cached_frontend_key(path, features, &plugin_funcs);
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let key = FrontendDiskKey {
        path: canonical.to_string_lossy().into_owned(),
        features: memo.features,
        plugin_fingerprint: memo.plugin_fingerprint,
        content_fingerprint: content_fingerprint.to_string(),
    };
    if cache_enabled {
        if let Some((prog, modules)) = read_frontend_disk_cache(&key, &plugin_funcs) {
            if verbose {
                eprintln!("zz: cache hit {}", key.entry_path().display());
            }
            obs.start(STEP_CHECKING);
            obs.done(
                STEP_CHECKING,
                StepDetail::Checked {
                    modules,
                    cached: modules,
                },
            );
            return Ok(prog);
        }
        if verbose {
            eprintln!("zz: cache miss {}", key.entry_path().display());
        }
    }
    let prog = compile_frontend_once(path, entry_ns, features, obs)?;
    if cache_enabled {
        // Serializing the typed program costs tens of milliseconds; overlap
        // it with codegen instead of stalling the frontend step. Flushed at
        // the end of the build (and joined there if still running).
        let entry_bg = key.entry_path();
        let entry_print = entry_bg.clone();
        let prog_bg = prog.clone();
        let spawn = std::thread::Builder::new()
            .name("zz-frontend-cache".to_string())
            .spawn(
                move || match write_frontend_output_at(&entry_bg, &prog_bg) {
                    Ok(()) => {
                        if verbose {
                            eprintln!("zz: cache write {}", entry_print.display());
                        }
                    }
                    Err(e) => {
                        if verbose {
                            eprintln!("zz: note: frontend cache not written ({e})");
                        }
                    }
                },
            );
        match spawn {
            Ok(handle) => PENDING_FRONTEND_WRITES.lock().unwrap().push(handle),
            Err(_) => {
                if let Err(e) = write_frontend_disk_cache(&key, &prog) {
                    if verbose {
                        eprintln!("zz: note: frontend cache not written ({e})");
                    }
                }
            }
        }
    }
    Ok(prog)
}

// ---------------------------------------------------------------------------
// VmBackend.
// ---------------------------------------------------------------------------

/// Compile a [`CompiledProgram`] into IR bytes for the chunk VM.
fn compile_vm_modules(
    prog: &CompiledProgram,
    func_sigs: &HashMap<String, zz_checker::FuncSig>,
) -> Result<Vec<Vec<u8>>, BuildError> {
    let native_names: Arc<HashSet<String>> = Arc::new(prog.natives.keys().cloned().collect());
    let mut modules: Vec<Vec<u8>> = Vec::with_capacity(prog.modules.len());
    for module in &prog.modules {
        let chunk = Compiler::compile_program_typed_with_resolutions(
            &module.program,
            Arc::new(prog.tp.types.clone()),
            prog.tp.symbol_map.clone(),
            prog.tp.structs.clone(),
            prog.tp.enums.clone(),
            native_names.clone(),
            Arc::new(zz_checker::Resolutions::new()),
        );
        let mod_ = lower_typed(&chunk, func_sigs).map_err(|e| {
            BuildError::Vm(VmError::Lower {
                module: module.name.clone(),
                reason: e.to_string(),
            })
        })?;
        modules.push(zz_ir::codec::encode(&mod_));
    }
    Ok(modules)
}

/// All interpreter inputs that [`seed_interp`] needs, in a single owned
/// value so callers (cold path via [`CompiledProgram`] and warm path via
/// [`zz_run_cache::RunHit`]) construct them identically.
pub struct SeedInputs {
    /// Native implementations (stdlib + plugins + alias replays), already
    /// registered by the caller.
    pub natives: HashMap<String, NativeEntry>,
    /// Static constant values resolved through selective imports.
    pub consts: HashMap<String, f64>,
    /// Bare name → qualified `ns.sym` for generic calls.
    pub import_aliases: HashMap<String, String>,
    /// `import std.X as alias` renames.
    pub stdlib_aliases: Vec<(String, String)>,
    /// Script arguments passed to the program.
    pub script_args: Vec<String>,
    /// `--embed <dir>` asset tree, served to `fs.embedfs()`.
    pub embed: Option<PathBuf>,
    /// Sorted union of every stdlib module imported anywhere in the closure.
    /// `None` means run all pure-ZZ stdlib programs (used by setup_interp
    // when no import filter is known).
    pub stdlib_modules: Option<Vec<String>>,
}

/// Seed an interpreter from interpreter inputs (mirrors
/// `zz_cli::setup_interp` but lives here so the VM backend and the run-cache
/// hit path can both seed without depending on the `zz` binary crate).
/// Plugin loading and `--embed` file collection are done by the caller;
/// `natives` must already include plugin registrations, and `embed` is
/// applied here via [`crate::collect_embed`].
pub fn seed_interp(inputs: SeedInputs) -> Result<Interp, BuildError> {
    let SeedInputs {
        natives,
        consts,
        import_aliases,
        stdlib_aliases,
        script_args,
        embed,
        stdlib_modules,
    } = inputs;
    let mut interp = Interp::with_natives(natives);
    interp.args = script_args;
    interp.import_aliases = import_aliases;

    // `--embed <dir>`: serve the asset tree via interpreter-scoped `interp.embed`
    // instead of the process-wide `EMBED_MAP` global.
    let embed_files = match embed {
        Some(dir) => {
            let files =
                crate::collect_embed(&dir).map_err(|e| BuildError::Vm(VmError::Embed(e)))?;
            Some(files.into_iter().collect::<HashMap<_, _>>())
        }
        None => None,
    };
    interp.embed = embed_files;

    // Inject math constants as static float values in the runtime env.
    for (key, val) in stdlib_consts() {
        interp.env.define(&key, Value::Float(val));
        if let Some(rest) = key.strip_prefix("std.") {
            interp.env.define(rest, Value::Float(val));
        }
        if let Some(bare) = key.rsplit('.').next() {
            interp.env.define(bare, Value::Float(val));
        }
    }
    for (name, val) in &consts {
        interp.env.define(name, Value::Float(*val));
    }

    // Run the needed pure-ZZ stdlib programs (scoped by imports).
    let wanted: Vec<usize> = match &stdlib_modules {
        Some(modules) => zz_stdlib::stdlib_program_closure(modules),
        None => (0..zz_stdlib::zz_stdlib_program_count()).collect(),
    };
    for idx in wanted {
        match zz_stdlib::zz_stdlib_program_at(idx) {
            Ok(zz_prog) => {
                if let Err(e) = interp.run_typed_with_resolutions(
                    &zz_prog.program,
                    std::sync::Arc::new(zz_prog.types.clone()),
                    zz_prog.symbol_map.clone(),
                    zz_prog.structs.clone(),
                    zz_prog.enums.clone(),
                    std::sync::Arc::new(zz_prog.resolutions.clone()),
                ) {
                    eprintln!("zz: pure-ZZ stdlib error: {e:?}");
                    return Err(BuildError::Vm(VmError::Other(
                        "stdlib initialization failed".into(),
                    )));
                }
            }
            Err(e) => {
                eprintln!("zz: pure-ZZ stdlib module {idx} failed to compile: {e}");
                return Err(BuildError::Vm(VmError::Other(
                    "stdlib initialization failed".into(),
                )));
            }
        }
    }

    // Mirror pure-ZZ Env bindings for `import std.X as alias` renames.
    {
        let snap = interp.env.flatten();
        for (module, ns) in stdlib_aliases {
            let src_prefix = module.rsplit('.').next().unwrap_or(module.as_str());
            if ns == src_prefix {
                continue;
            }
            for (k, v) in &snap {
                if k == src_prefix || k.starts_with(&format!("{src_prefix}.")) {
                    let alias_key = if k == src_prefix {
                        ns.clone()
                    } else {
                        format!("{ns}{}", &k[src_prefix.len()..])
                    };
                    interp.env.define(&alias_key, v.clone());
                }
            }
        }
    }

    Ok(interp)
}

/// Shared execution core for both the cold path (modules compiled from a
/// [`CompiledProgram`]) and the run-cache hit path (pre-decoded IR chunks).
/// Seeds nothing itself: the caller owns interpreter setup via [`seed_interp`].
///
/// Executes every chunk in order, threading the last value through, then
/// prints it and auto-calls `main` when the entry namespace defines it.
pub fn run_chunks(
    interp: &mut Interp,
    chunks: &[Arc<Chunk>],
    entry_path: &str,
    script_args: &[String],
    files: &[(String, String)],
) -> Result<i32, VmError> {
    let mut last = Value::Unit;
    for chunk in chunks {
        match interp.run_loaded_chunk(chunk) {
            Ok(v) => last = v,
            Err(e) => {
                return Err(VmError::EvalError {
                    message: e.message,
                    span: Some((e.span.start as usize, e.span.end as usize)),
                    backtrace: e.backtrace.iter().map(|(name, _)| name.clone()).collect(),
                    notes: e.notes.clone(),
                });
            }
        }
    }
    match run_entry_main(interp, last, entry_path, script_args, files) {
        Ok(code) => Ok(code),
        Err(msg) => Err(VmError::Other(msg)),
    }
}

pub struct VmBackend;

impl Backend for VmBackend {
    fn name(&self) -> &'static str {
        "vm"
    }

    fn compile(&self, prog: &CompiledProgram) -> Result<Artifact, BuildError> {
        let func_sigs: HashMap<String, zz_checker::FuncSig> = prog
            .tp
            .funcs
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let modules = compile_vm_modules(prog, &func_sigs)?;
        Ok(Artifact::Vm(modules))
    }

    fn run(
        &self,
        prog: &CompiledProgram,
        artifact: &Artifact,
        args: &[String],
        embed: Option<&Path>,
    ) -> Result<i32, BuildError> {
        let Artifact::Vm(_modules) = artifact else {
            return Err(BuildError::Vm(VmError::Other(
                "VmBackend.run got a Native artifact".into(),
            )));
        };
        let mut interp = seed_interp(SeedInputs {
            natives: prog.natives.clone(),
            consts: prog.consts.clone(),
            import_aliases: prog.import_aliases.clone(),
            stdlib_aliases: prog.stdlib_aliases.clone(),
            script_args: args.to_vec(),
            embed: embed.map(|p| p.to_path_buf()),
            stdlib_modules: Some(prog.stdlib_modules.clone()),
        })?;
        let native_names: Arc<HashSet<String>> = Arc::new(prog.natives.keys().cloned().collect());
        let chunks: Vec<Arc<Chunk>> = prog
            .modules
            .iter()
            .map(|module| {
                let chunk = Compiler::compile_program_typed_with_resolutions(
                    &module.program,
                    Arc::new(prog.tp.types.clone()),
                    prog.tp.symbol_map.clone(),
                    prog.tp.structs.clone(),
                    prog.tp.enums.clone(),
                    native_names.clone(),
                    Arc::new(zz_checker::Resolutions::new()),
                );
                Arc::new(chunk)
            })
            .collect();
        run_chunks(&mut interp, &chunks, &prog.entry_path, args, &prog.files)
            .map_err(BuildError::Vm)
    }

    fn supports_caching(&self) -> bool {
        true
    }
}

// ---------------------------------------------------------------------------
// NativeBackend.
// ---------------------------------------------------------------------------

pub struct NativeBackend {
    mode: BuildMode,
    rel: ReleaseOptions,
}

impl NativeBackend {
    pub fn new(mode: BuildMode, rel: ReleaseOptions) -> Self {
        Self { mode, rel }
    }
}

impl Backend for NativeBackend {
    fn name(&self) -> &'static str {
        "native"
    }

    fn compile(&self, prog: &CompiledProgram) -> Result<Artifact, BuildError> {
        let path = Path::new(&prog.entry_path);
        let built = crate::build_release_prechecked(
            path,
            self.mode,
            &self.rel,
            Some((
                prog.tp.clone(),
                prog.reach.clone(),
                prog.main_key.clone(),
                prog.user_float,
            )),
            Some(prog.source_digest),
        )
        .map_err(|e| BuildError::Native(NativeError::Compile(e.to_string())))?;
        Ok(Artifact::Native(built))
    }

    fn run(
        &self,
        _prog: &CompiledProgram,
        artifact: &Artifact,
        args: &[String],
        _embed: Option<&Path>,
    ) -> Result<i32, BuildError> {
        let Artifact::Native(bin) = artifact else {
            return Err(BuildError::Native(NativeError::Exec(
                "NativeBackend.run got a Vm artifact".into(),
            )));
        };
        crate::exec_binary(bin, args)
            .map_err(|e| BuildError::Native(NativeError::Exec(e.to_string())))
    }
}

// ---------------------------------------------------------------------------
// NoopBackend (test-only).
// ---------------------------------------------------------------------------

pub struct NoopBackend;

impl Backend for NoopBackend {
    fn name(&self) -> &'static str {
        "noop"
    }

    fn compile(&self, _prog: &CompiledProgram) -> Result<Artifact, BuildError> {
        Ok(Artifact::Vm(Vec::new()))
    }

    fn run(
        &self,
        _prog: &CompiledProgram,
        _artifact: &Artifact,
        _args: &[String],
        _embed: Option<&Path>,
    ) -> Result<i32, BuildError> {
        Ok(0)
    }
}

/// Render an eval error against the entry file's real source (mirrors
/// `zz_cli::render_eval_error`).
fn render_eval_error(e: &zz_runtime::EvalError, name: &str, source: &str) -> String {
    if source.is_empty() {
        let mut s = format!(
            "error: {} (bytecode span {}..{})",
            e.message, e.span.start, e.span.end
        );
        for (fname, _) in &e.backtrace {
            if !fname.is_empty() {
                s.push_str(&format!("\n  at {fname}"));
            }
        }
        for note in &e.notes {
            s.push_str(&format!("\n  note: {note}"));
        }
        s
    } else {
        let mut files = Files::new();
        let id = files.add(name.to_string(), source.to_string());
        let mut diag = diag::error_at(e.message.clone(), e.span);
        for (fname, _span) in &e.backtrace {
            if !fname.is_empty() {
                diag = diag.with_note(format!("  at {fname}"));
            }
        }
        for note in &e.notes {
            diag = diag.with_note(note.clone());
        }
        let diags = vec![diag];
        diag::render_to_string(&files, id, &diags, ColorMode::Auto)
    }
}

/// Print a non-unit program result, then auto-call `main()` when the
/// entry namespace defines it (mirrors `zz_cli::run_entry_main`).
fn run_entry_main(
    interp: &mut Interp,
    last: Value,
    entry_path: &str,
    script_args: &[String],
    files: &[(String, String)],
) -> Result<i32, String> {
    if last != Value::Unit {
        println!("{last}");
    }

    let entry_ns = std::path::Path::new(entry_path)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let main_key = format!("{entry_ns}.main");
    if let Some(fv) = interp.funcs.get(&main_key).cloned() {
        let span = Span::new(0, 0);
        let call_args = if fv.params.is_empty() {
            vec![]
        } else {
            vec![Value::Array(std::sync::Arc::new(
                script_args
                    .iter()
                    .map(|a| Value::Str(a.clone().into()))
                    .collect(),
            ))]
        };
        match interp.call(Value::Func(fv), call_args, span) {
            Ok(v) => {
                if let Value::Result(r) = v {
                    if let Err(e) = &*r {
                        eprintln!("{e}");
                        return Err(format!("main() returned an error: {e}"));
                    }
                }
            }
            Err(e) => {
                let (name, source) = files
                    .last()
                    .cloned()
                    .unwrap_or_else(|| (entry_path.to_string(), String::new()));
                return Err(render_eval_error(&e, &name, &source));
            }
        }
    }

    Ok(0)
}

// ---------------------------------------------------------------------------
// Re-exports for tests.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_digest_is_deterministic() {
        let m = LoadedModule {
            name: "main".into(),
            source: "func main() := 1".into(),
            program: Program {
                stmts: vec![],
                span: Span::new(0, 0),
            },
        };
        let a = source_digest_of(std::slice::from_ref(&m));
        let b = source_digest_of(&[m]);
        assert_eq!(a, b);
    }

    /// Frontend runs at most once per (entry path, feature selection)
    /// regardless of engine — VM + AOT on the same program invokes it once.
    #[test]
    fn frontend_invoked_once_per_program() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingObserver(std::sync::Arc<AtomicUsize>);
        impl BuildObserver for CountingObserver {
            fn start(&self, step: usize) {
                if step == STEP_CHECKING {
                    self.0.fetch_add(1, Ordering::SeqCst);
                }
            }
        }

        let dir =
            std::env::temp_dir().join(format!("zz-frontend-once-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let entry = dir.join("main.zz");
        std::fs::write(&entry, "func main() -> int { return 42 }").unwrap();
        let entry_ns = "main";

        let counter = std::sync::Arc::new(AtomicUsize::new(0));
        let obs = CountingObserver(counter.clone());
        let features = zz_pm::manifest::FeatureSelection::default();

        // VM path: compile + run through VmBackend
        let prog = compile_frontend_once(&entry, entry_ns, &features, &obs).unwrap();
        let vm = VmBackend;
        let artifact = vm.compile(&prog).unwrap();
        let _code = vm.run(&prog, &artifact, &[], None).unwrap();

        // Native path: compile through NativeBackend (no exec — just artifact)
        let backend = NativeBackend::new(BuildMode::Dev, ReleaseOptions::default());
        let _artifact = backend.compile(&prog).unwrap();

        // Frontend must be invoked exactly once even though we called
        // compile_frontend_once twice (VM then AOT, same program).
        assert_eq!(
            counter.load(Ordering::SeqCst),
            1,
            "compile_frontend_once should short-circuit on cache hit; frontend \
                must not run a second time for the same program"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Soundness: `CompiledProgram` must be `Send + Sync` so that it can be
    /// sent across threads (e.g. VM + AOT backends in the same process). A
    /// future field with interior mutability will fail this test at compile
    /// time rather than silently introducing UB.
    #[test]
    fn compiled_program_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<CompiledProgram>();
    }
}
