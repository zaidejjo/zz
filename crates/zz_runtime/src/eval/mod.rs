mod interp_helpers;
mod move_fuse;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use zz_frontend::ast::Program;
use zz_frontend::span::Span;

use crate::runtime::Flow;
use crate::value::{FuncValue, Value};

pub use crate::runtime::{EvalError, NativeEntry, NativeFn, RuntimeState};

pub struct Interp {
    pub env: crate::env::EnvLink,
    /// Named functions, shared not copied: a lookup hands out a refcount
    /// bump, never a deep `FuncValue` clone (`params` + the whole `Expr`
    /// body). Method dispatch resolves through this table on every call, so
    /// cloning here used to cost ~1 µs per `.method()`.
    pub funcs: HashMap<String, std::rc::Rc<FuncValue>>,
    /// `--embed` asset tree, scoped to this interpreter. Replaces the
    /// process-wide `EMBED_MAP` global so concurrent `--embed` directories
    /// don't clobber each other. Populated by `seed_interp` via
    /// `SeedInputs::embed`; consumed by `fs.embedfs()` at chunk execution
    /// time.
    pub embed: Option<HashMap<String, Vec<u8>>>,
    /// Native registry, reference-counted: registrations happen at load
    /// time, after which the map is effectively frozen and freely shared
    /// with worker threads (`task.spawn` clones the `Arc`, not the 400+
    /// entry map). Late mutation (REPL imports) uses copy-on-write via
    /// [`Arc::make_mut`].
    pub natives: Arc<HashMap<String, NativeEntry>>,
    /// Struct layouts, reference-counted for copy-on-write sharing with
    /// worker threads (`task.spawn` clones the `Rc`, not the map) and
    /// server snapshots. Struct definitions are rare after load, so
    /// writes use `Rc::make_mut` (clones only on actual sharing) while
    /// every spawn/read pays a single atomic inc — or nothing at all.
    pub structs: Arc<HashMap<String, Vec<String>>>,
    /// User enum variants (`enum Token { ... }` → `Token` → variant
    /// names with payload presence), same copy-on-write discipline as
    /// [`Interp::structs`]. Construction (`Token.IntLit(1)`) and pattern
    /// matching resolve against this table; values themselves are plain
    /// `Object`s.
    pub enums: Arc<HashMap<String, Vec<(String, bool)>>>,
    pub args: Vec<String>,
    pub defer_stacks: Vec<Vec<Value>>,
    /// Mutation counter for [`Interp::funcs`], bumped on every insert.
    /// `task.spawn` caches a detached snapshot of the function table and
    /// reuses it while this version is unchanged, so spawn cost in a loop
    /// drops from a full re-snapshot to a detach-clone. Runtime-defined
    /// functions (`MakeFunc`) bump the version and transparently
    /// invalidate the cache.
    pub funcs_version: u64,
    /// Detached snapshot of [`Interp::funcs`] at [`Interp::funcs_version`],
    /// populated on first spawn. Never mutated after insert; workers each
    /// receive a fresh detach-clone, so no state is shared across threads.
    pub spawn_funcs_cache: Option<(u64, HashMap<String, FuncValue>)>,
    /// Frozen-parent cache for worker env snapshots (see
    /// [`SpawnKeepCache`](crate::value::SpawnKeepCache)): the parent chain
    /// rarely changes between spawns from one site, so steady state shares
    /// the frozen ancestors by pointer while every leaf value is cloned
    /// fresh per spawn.
    pub spawn_keep_cache: crate::value::SpawnKeepCache,
    /// Reachability cache per spawn-site chunk (see
    /// [`ReachCacheEntry`](crate::value::ReachCacheEntry)): loop spawns
    /// reuse one chunk `Arc`, so steady state skips the op walk +
    /// per-candidate table scan (~1µs/spawn). Cleared on table version
    /// change or past 64 sites.
    pub reach_cache: HashMap<usize, crate::value::ReachCacheEntry>,
    /// Green-thread task mode: this interpreter belongs to an executor task.
    /// Blocking natives yield instead of parking, and interpreted
    /// (tree-walker) calls are rejected — interpreter frames live on the
    /// Rust call stack and cannot be suspended. Compiled code is unaffected
    /// (every function has a chunk in the unified pipeline).
    pub task_mode: bool,
    /// Selective-import aliases: bare name → qualified `ns.sym`, recorded
    /// from `import m(x)` statements at eval time. Consulted ONLY on total
    /// miss (env, funcs, natives); this is how bare calls to *generic*
    /// functions resolve, since generics have no value binding to find.
    pub import_aliases: HashMap<String, String>,
    /// Line-coverage state (`zz cover`). `None` = disabled (zero overhead
    /// beyond one predictable branch per op). See `crate::coverage`.
    pub coverage: Option<crate::coverage::CoverageState>,
    /// File label for the next `run_typed` call, set by the CLI driver.
    /// Consumed (taken) at the start of `run_typed`, so a label can never
    /// leak into a later unattributed run. All chunks a module compiles
    /// (top-level and nested function bodies, which are prebuilt at
    /// compile time) are stamped in one post-hoc walk there.
    pub pending_source: Option<(Arc<str>, Arc<str>)>,
    /// Shared state registry for `state` bindings (D1/D9). All
    /// interpreters running the same program share one `Arc`; worker
    /// interpreters receive a clone from the spawner so all tasks see one
    /// shared storage. `None` for hand-built interpreters without state
    /// support — state ops then fail loudly.
    pub state_registry: Option<Arc<crate::state::StateRegistry>>,
}

/// Fused-spawn constructor (Phase 6): builds a green-thread task directly
/// from a compiled chunk + params, skipping the intermediate `FuncValue`
/// box, the call-args `Vec`, and native-dispatch lookup (~0.5µs/spawn).
/// Implemented by the stdlib (which owns the executor); the runtime only
/// declares the slot — same split as the yield protocol (`request_yield`
/// / `take_yield` live in the runtime, both sides use them).
pub type SpawnHook = fn(
    interp: &mut Interp,
    chunk: &Arc<crate::vm::Chunk>,
    params: &[zz_frontend::ast::Param],
    // Pre-compiled default-argument bodies, parallel to `params`
    // (`.zzc` loads; empty on the normal path — see `MakeFunc`).
    chunk_defaults: &[Option<Arc<crate::vm::Chunk>>],
    span: Span,
) -> Result<Value, crate::runtime::EvalError>;

/// Global fused-spawn constructor slot (see [`SpawnHook`]). Registered
/// idempotently as a side effect of `stdlib_natives()` — every
/// interpreter-building path calls it — so user code never observes
/// `None`. A hand-built interpreter without stdlib support hits the loud
/// error in the `SpawnClosure` op instead of misbehaving.
pub static SPAWN_HOOK: OnceLock<SpawnHook> = OnceLock::new();

impl Default for Interp {
    fn default() -> Self {
        Self::new()
    }
}

impl Interp {
    pub fn new() -> Self {
        Interp {
            env: crate::env::EnvLink::new(),
            funcs: HashMap::new(),
            natives: Arc::new(HashMap::new()),
            structs: Arc::new(HashMap::new()),
            enums: Arc::new(HashMap::new()),
            args: Vec::new(),
            defer_stacks: Vec::new(),
            funcs_version: 0,
            spawn_funcs_cache: None,
            spawn_keep_cache: None,
            reach_cache: HashMap::new(),
            task_mode: false,
            import_aliases: HashMap::new(),
            coverage: None,
            pending_source: None,
            state_registry: Some(Arc::new(crate::state::StateRegistry::default())),
            embed: None,
        }
    }

    pub fn with_natives(natives: HashMap<String, NativeEntry>) -> Self {
        Interp {
            env: crate::env::EnvLink::new(),
            funcs: HashMap::new(),
            natives: Arc::new(natives),
            structs: Arc::new(HashMap::new()),
            enums: Arc::new(HashMap::new()),
            args: Vec::new(),
            defer_stacks: Vec::new(),
            funcs_version: 0,
            spawn_funcs_cache: None,
            spawn_keep_cache: None,
            reach_cache: HashMap::new(),
            task_mode: false,
            import_aliases: HashMap::new(),
            coverage: None,
            pending_source: None,
            state_registry: Some(Arc::new(crate::state::StateRegistry::default())),
            embed: None,
        }
    }

    /// [`with_natives`](Self::with_natives) without copying the registry:
    /// the worker shares the parent's map. Sound because registrations
    /// only happen at load time (see field docs).
    pub fn with_natives_shared(natives: Arc<HashMap<String, NativeEntry>>) -> Self {
        Interp {
            env: crate::env::EnvLink::new(),
            funcs: HashMap::new(),
            natives,
            structs: Arc::new(HashMap::new()),
            enums: Arc::new(HashMap::new()),
            args: Vec::new(),
            defer_stacks: Vec::new(),
            funcs_version: 0,
            spawn_funcs_cache: None,
            spawn_keep_cache: None,
            reach_cache: HashMap::new(),
            task_mode: false,
            import_aliases: HashMap::new(),
            coverage: None,
            pending_source: None,
            state_registry: Some(Arc::new(crate::state::StateRegistry::default())),
            embed: None,
        }
    }

    /// [`with_natives_shared`](Self::with_natives_shared) with a caller-
    /// provided environment (pooled worker shells — saves the per-spawn
    /// `Rc`/`RefCell`/map-table allocations; see the executor shell
    /// pool). The env must be reset (no bindings, no parent); debug
    /// builds assert this.
    pub fn with_natives_shared_env(
        natives: Arc<HashMap<String, NativeEntry>>,
        env: crate::env::EnvLink,
    ) -> Self {
        debug_assert!(env.is_empty());
        debug_assert!(env.parent_link().is_none());
        let mut this = Self::with_natives_shared(natives);
        this.env = env;
        this
    }

    /// Enable line-coverage recording on this interpreter (idempotent).
    /// Sources and file labels are registered per `run_typed` module via
    /// [`set_coverage_source`](Self::set_coverage_source).
    pub fn enable_coverage(&mut self) {
        if self.coverage.is_none() {
            self.coverage = Some(crate::coverage::CoverageState::default());
        }
    }

    /// Set the (label, source text) pair consumed by the next `run_typed`
    /// call for coverage attribution. Enables coverage as a side effect.
    /// Labels are display names (usually module paths); they are never
    /// joined to filesystem paths inside the runtime.
    pub fn set_coverage_source(&mut self, label: &str, source: &str) {
        self.enable_coverage();
        let label: Arc<str> = label.into();
        let source: Arc<str> = source.into();
        self.pending_source = Some((label, source));
    }

    /// Stamp a freshly compiled module chunk tree with its file label and
    /// register every emitted span as coverable. No-op unless coverage is
    /// enabled (stdlib and `.zzc` chunks stay unattributed).
    pub(crate) fn register_coverage_chunk(
        &mut self,
        label: &str,
        source: &str,
        chunk: &mut crate::vm::Chunk,
    ) {
        if self.coverage.is_none() {
            return;
        }
        let label: Arc<str> = label.into();
        crate::coverage::stamp_chunk_tree(chunk, &label);
        if let Some(cov) = self.coverage.as_mut() {
            crate::coverage::fill_cov_ids(cov, &label, source, chunk);
        }
    }

    /// Compile and execute a raw AST program (no type information).
    pub fn run(&mut self, program: &Program) -> Result<Value, EvalError> {
        // Hand the compiler the registered native names so statement calls
        // colliding with builtins (`fs.append`, `fs.remove`, …) lower as
        // real native calls instead of array-method write-backs (the typed
        // `run_typed` pipeline gets the same via HIR reachability).
        let native_names: Arc<std::collections::HashSet<String>> =
            Arc::new(self.natives.keys().cloned().collect());
        let chunk = Arc::new(crate::vm::Compiler::compile_program_with_natives(
            program,
            native_names,
        ));
        let mut vm = crate::vm::Vm::new();
        match vm.run_chunk(&chunk, self)? {
            Flow::Value(v) => Ok(v),
            Flow::Return(_) => Err(EvalError::new(
                "`return` outside of a function",
                Span::new(0, 0),
            )),
            Flow::Break(span) => Err(EvalError::new("`break` outside of a loop", span)),
            Flow::Continue(span) => Err(EvalError::new("`continue` outside of a loop", span)),
            // Main-thread entry points never yield (no executor TLS); a
            // Yield here means a task escaped its executor — loud bug.
            Flow::Yield(_) => Err(EvalError::new(
                "internal error: green-thread yield escaped its executor",
                Span::new(0, 0),
            )),
        }
    }

    /// Compile and execute a typed program (HIR).
    ///
    /// Uses the same bytecode compiler as [`run`] but threads the resolved
    /// type map and struct definitions from the HIR into the compiler. This
    /// is the unified pipeline entry point consumed by `zz run`.
    pub fn run_typed(
        &mut self,
        program: &Program,
        types: Arc<HashMap<zz_checker::SpanKey, zz_checker::Type>>,
        symbol_map: HashMap<String, u32>,
        structs: HashMap<String, zz_checker::StructSig>,
        enums: HashMap<String, zz_checker::EnumSig>,
    ) -> Result<Value, EvalError> {
        self.run_typed_with_resolutions(
            program,
            types,
            symbol_map,
            structs,
            enums,
            Arc::new(zz_checker::Resolutions::new()),
        )
    }

    /// Like [`run_typed`](Self::run_typed), forwarding the checker's
    /// per-node resolution table to the bytecode compiler.
    pub fn run_typed_with_resolutions(
        &mut self,
        program: &Program,
        types: Arc<HashMap<zz_checker::SpanKey, zz_checker::Type>>,
        symbol_map: HashMap<String, u32>,
        structs: HashMap<String, zz_checker::StructSig>,
        enums: HashMap<String, zz_checker::EnumSig>,
        resolutions: Arc<zz_checker::Resolutions>,
    ) -> Result<Value, EvalError> {
        // Coverage file label for this module (if any): consumed here so it
        // can never leak into a later unattributed run.
        let pending = self.pending_source.take();
        let native_names: Arc<std::collections::HashSet<String>> =
            Arc::new(self.natives.keys().cloned().collect());
        let mut chunk = crate::vm::Compiler::compile_program_typed_with_resolutions(
            program,
            types,
            symbol_map,
            structs,
            enums,
            native_names,
            resolutions,
        );
        if let Some((label, source)) = pending {
            self.register_coverage_chunk(&label, &source, &mut chunk);
        }
        let chunk = Arc::new(chunk);
        let mut vm = crate::vm::Vm::new();
        match vm.run_chunk(&chunk, self)? {
            Flow::Value(v) => Ok(v),
            Flow::Return(_) => Err(EvalError::new(
                "`return` outside of a function",
                Span::new(0, 0),
            )),
            Flow::Break(span) => Err(EvalError::new("`break` outside of a loop", span)),
            Flow::Continue(span) => Err(EvalError::new("`continue` outside of a loop", span)),
            Flow::Yield(_) => Err(EvalError::new(
                "internal error: green-thread yield escaped its executor",
                Span::new(0, 0),
            )),
        }
    }

    /// Execute a pre-compiled chunk with no AST involved (`.zzc` loads).
    /// The chunk must come from raising verified `.zzc` bytes; spans
    /// index the original sources for error rendering.
    pub fn run_loaded_chunk(&mut self, chunk: &Arc<crate::vm::Chunk>) -> Result<Value, EvalError> {
        let mut vm = crate::vm::Vm::new();
        match vm.run_chunk(chunk, self)? {
            Flow::Value(v) => Ok(v),
            Flow::Return(_) => Err(EvalError::new(
                "`return` outside of a function",
                Span::new(0, 0),
            )),
            Flow::Break(span) => Err(EvalError::new("`break` outside of a loop", span)),
            Flow::Continue(span) => Err(EvalError::new("`continue` outside of a loop", span)),
            Flow::Yield(_) => Err(EvalError::new(
                "internal error: green-thread yield escaped its executor",
                Span::new(0, 0),
            )),
        }
    }
}
