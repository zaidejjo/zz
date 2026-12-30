//! Runtime values for the ZZ runtime.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::net::{TcpListener, TcpStream};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize},
    Arc, Condvar, Mutex,
};
use std::time::Instant;
use zz_frontend::ast::{Expr, Param};

use crate::env::EnvLink;
use crate::lf_chan::LfRing;
use crate::runtime::NativeEntry;
use crate::vm::{Chunk, Op};

/// Cached frozen parent per spawner chain: `(parent shape, reachable
/// set, frozen parent, pinned parent)`. Hits share the frozen ancestors
/// by pointer; misses freeze once. `loads` is a pure function of the
/// spawn-site chunk, so the `reachable` key covers it.
///
/// The pinned parent link is load-bearing for soundness: shape keys are
/// allocation addresses, and a freed scope's address can be reused by a
/// later scope (new call frame of the same function!). The pin keeps the
/// cached scopes alive, so an address match implies the SAME object —
/// without it, a stale frozen parent (holding the previous call's
/// channel!) would be served to the next call and workers would send
/// into a dead channel while the spawner drains an empty one.
pub type SpawnKeepCache = Option<(
    Vec<(usize, usize, u64)>,
    HashSet<String>,
    Option<EnvLink>,
    Option<EnvLink>,
)>;

/// A worker environment snapshot under copy-on-write: frozen ancestors
/// shared by pointer plus live leaf bindings. See
/// [`snapshot_env_cow`] for the exactness argument.
pub struct CowSnapshot {
    /// Frozen ancestors (shared — O(1)); `None` when the spawner leaf is
    /// its own root.
    pub parent: Option<EnvLink>,
    /// Current-leaf bindings, deep-cloned (the leaf churns per iteration
    /// and can never be shared).
    pub leaf: Vec<(String, Value)>,
}

/// Cached reachability for one spawn-site chunk: the chunk `Arc` is held
/// so its address can never be reused while cached (kills the
/// use-after-free key-collision class outright), and hits require the
/// current [`Interp::funcs_version`](crate::Interp::funcs_version) — a new
/// runtime-defined function transparently invalidates.
#[derive(Debug, Clone)]
pub struct ReachCacheEntry {
    pub chunk: std::sync::Arc<Chunk>,
    pub version: u64,
    pub reachable: std::sync::Arc<HashSet<String>>,
    pub loads: std::sync::Arc<HashSet<String>>,
}

/// Inner state for a thread-safe channel: lock-free ring fast path +
/// mutex spillover for bursts past ring capacity (+ condvar).
///
/// Two tiers, one FIFO: `ring` (Vyukov MPMC, `RING_CAP` deep) serves all
/// traffic while it fits; overflow spills to `queue` under the mutex.
/// Receivers drain the spill first whenever `spill` (atomic count) is
/// non-zero, so cross-tier order is preserved. Fast paths are allowed
/// only when no waiter can exist (`green_parked` clear and `cvar_waiters`
/// zero) — otherwise a fast pop could steal a value already promised to
/// a parked waiter (lost-wakeup hang class).
///
/// The Condvar lives outside the Mutex so `wait_while` can be called cleanly.
#[derive(Debug)]
pub struct ChanInner {
    /// Overflow queue: values that missed the full ring. Drained before
    /// the ring whenever non-empty (see `ChanState::spill`).
    pub queue: VecDeque<Value>,
    /// Green-thread waiters parked in `chan.recv`, woken (moved to the
    /// executor ready queue) by `chan.send`. Main-thread blockers use the
    /// condvar as before; both sets are served under the same mutex, so no
    /// wakeup can slip between the empty-check and the park.
    pub green_waiters: Vec<u64>,
    /// Green-thread waiters parked in `chan.send` on a full channel, woken
    /// (requeued to retry the send) by `chan.recv` when the spill drains
    /// below the cap. Main-thread blockers use the condvar as before; both
    /// sets are served under the same mutex, so no wakeup can slip between
    /// registration and service.
    pub send_waiters: Vec<u64>,
}

/// Channel pair: lock-free ring + spill counter + waiter flags (all
/// lock-free) plus the mutex-protected spill queue and signaling condvar.
///
/// The spill queue is bounded by `spill_cap`: once it fills, `chan.send`
/// returns an error instead of growing RSS without bound. This prevents a
/// fast producer + slow/no consumer from causing unbounded memory growth
/// (OOM).
#[derive(Debug)]
pub struct ChanState {
    /// Fast path: zero-lock enqueue/dequeue while depth fits.
    pub ring: LfRing,
    /// Number of values sitting in the spill queue. Written only while
    /// holding `inner`; read lock-free by fast paths (Release/Acquire).
    pub spill: AtomicUsize,
    /// Hard cap on spill queue depth. When `spill >= spill_cap`, sends
    /// return an error instead of enqueuing to the unbounded spill queue.
    /// Set at channel creation; 0 means no cap (unbounded — legacy
    /// behavior, not recommended for long-running producers).
    pub spill_cap: AtomicUsize,
    /// Set while `green_waiters` may be non-empty (under `inner` both
    /// ways); fast pops require it clear so no waiter is robbed.
    pub green_parked: AtomicBool,
    /// Main-thread condvar sleepers in flight. Sends notify the condvar
    /// only when this is non-zero (otherwise the futex wake is pure
    /// overhead on the fast path).
    pub cvar_waiters: AtomicUsize,
    /// Set while `send_waiters` may be non-empty; the send fast path skips
    /// waiter servicing when clear, mirroring `green_parked`.
    pub send_parked: AtomicBool,
    /// Logical sender count: starts at 1 (the creator), decremented on
    /// `chan.close()`. Teardown trigger: when it hits 0 and the queue is
    /// drained, the channel is freeable.
    pub senders: AtomicUsize,
    /// Set by `chan.close()`. Receivers distinguish "closed & drained"
    /// (→ `.none`) from "empty but open" (→ park).
    pub closed: AtomicBool,

    pub inner: Mutex<ChanInner>,
    pub cvar: Condvar,
}

/// Inner state for a task join handle: outcome slot + signaling condvar.
/// One `Mutex` (not `Arc<Mutex>` — the handle itself is already an `Arc`)
/// plus a counted sleeper protocol so completions with no waiters store
/// by move and skip the condvar notify entirely (the fire-and-forget
/// fast path: no clone, no syscall).
#[derive(Debug)]
pub struct TaskJoinState {
    pub result: Mutex<TaskJoinInner>,
    /// Main-thread condvar sleepers in flight. Completions notify only
    /// when non-zero; same soundness shape as channel sleepers (announce
    /// before the predicate check under the lock).
    pub cvar_waiters: AtomicUsize,
    pub cvar: Condvar,
}

/// Mutex-guarded join payload: the task outcome plus green-thread waiters
/// parked in `task.join` / `task.try_join`-style waits.
///
/// `result` is consumed by the first main-thread `task.join` take;
/// `task.try_join` only clones (never consumes), so any number of polls
/// plus one taking join resolve from a single completion. `completed`
/// stays set so late joiners get a loud "already consumed" error instead
/// of hanging forever on a result that will never arrive.
/// Green-thread waiters always receive clones at completion time and never
/// consume.
#[derive(Debug, Default)]
pub struct TaskJoinInner {
    pub result: Option<Result<Value, String>>,
    pub completed: bool,
    pub green_waiters: Vec<u64>,
    /// Set once the result has been consumed by a taking `task.join`.
    /// `task.try_join` after this errors loudly instead of returning `.none`.
    pub released: bool,
}

/// A green-thread task identifier. Allocated from a process-wide counter by
/// the executor; `0` is reserved as "no task" (main thread).
pub type TaskId = u64;

/// Why a green-thread task yielded its executor thread. The task made no
/// progress since (parked immediately), so resumption continues right after
/// the blocking call — with the call's dummy result replaced by the real
/// value under the channel/handle lock before requeue.
#[derive(Debug, Clone)]
pub enum YieldReason {
    /// Parked in `chan.recv` on an empty channel.
    ChanWait { chan: Arc<ChanState> },
    /// Parked in `chan.send` on a full channel; re-executes the send op
    /// on resume to retry the ring/spill enqueue.
    ChanSendWait { chan: Arc<ChanState> },
    /// Parked in `task.join` on an incomplete task.
    JoinWait { handle: Arc<TaskJoinState> },
    /// Cooperative quantum expiry at a loop safepoint (`Op::Safepoint`):
    /// the task ran longer than its timeslice without blocking. No object
    /// is involved — the executor just requeues it so siblings run.
    Timeslice,
    /// Debugger breakpoint hit (line, 1-based). Only ever produced on
    /// the main thread under an attached debug session — never on the
    /// executor, which treats it as an internal error.
    DebugBreak { line: u32 },
}

// ── Executor thread-locals ────────────────────────────────────────────────
//
// Cooperatively scheduled ("green") tasks run on executor threads and must
// never block them: `chan.recv`/`task.join` yield instead of waiting when
// the conditions below hold. Main-thread execution never yields.

thread_local! {
    /// Task currently running on this executor thread (`None` on main and
    /// pool-fallback threads). Set by the executor around each task slice.
    static EXECUTOR_TASK: std::cell::Cell<Option<TaskId>> = const { std::cell::Cell::new(None) };
    /// Pending yield request, set by `chan.recv`/`task.join` instead of
    /// blocking. The VM loop takes it after the call op and suspends.
    static PENDING_YIELD: RefCell<Option<YieldReason>> = const { RefCell::new(None) };
    /// Tree-walker (interpreted) evaluation depth on this thread. Yields are
    /// only sound directly under the VM loop: interpreter frames cannot be
    /// resumed (Rust call stack), so blocking natives fall back to parking
    /// the thread whenever this is nonzero.
    static INTERP_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The green-thread task running on this thread, if any.
pub fn executor_task() -> Option<TaskId> {
    EXECUTOR_TASK.with(|c| c.get())
}

/// True when this thread runs green-thread tasks (yield protocol active).
pub fn on_executor() -> bool {
    executor_task().is_some()
}

/// Request suspension of the current task. No-op semantics for the caller:
/// the VM loop converts this into `Flow::Yield` right after the call op.
pub fn request_yield(reason: YieldReason) {
    PENDING_YIELD.with(|c| *c.borrow_mut() = Some(reason));
}

/// Take a pending yield request, if the last call op left one.
pub fn take_yield() -> Option<YieldReason> {
    PENDING_YIELD.with(|c| c.borrow_mut().take())
}

/// Current interpreter-nesting depth (see `INTERP_DEPTH`).
pub fn interp_depth() -> usize {
    INTERP_DEPTH.with(|c| c.get())
}

/// Run `f` with the interpreter depth bumped (tree-walker frames above any
/// blocking native make yielding unsound — the thread parks instead).
pub fn with_interp_depth<R>(f: impl FnOnce() -> R) -> R {
    INTERP_DEPTH.with(|c| c.set(c.get() + 1));
    let r = f();
    INTERP_DEPTH.with(|c| c.set(c.get() - 1));
    r
}

/// Run `f` as green-thread `task` on this executor thread.
pub fn with_executor_task<R>(task: TaskId, f: impl FnOnce() -> R) -> R {
    EXECUTOR_TASK.with(|c| c.set(Some(task)));
    let r = f();
    EXECUTOR_TASK.with(|c| c.set(None));
    r
}

/// A struct instance payload (boxed so `Value` stays small).
///
/// Field names are interned `Arc<str>`: a struct type's declared names are
/// created once (by the compiler for literals, by the runtime for enums), so
/// construction copies refcounts instead of allocating one `String` per
/// field. `Value::Object` compares and prints by content, so sharing is
/// invisible.
#[derive(Debug, Clone, PartialEq)]
pub struct ObjectValue {
    pub name: String,
    pub fields: Vec<(std::sync::Arc<str>, Value)>,
}

impl ObjectValue {
    /// Display name: bare struct name without the module namespace
    /// (`user.User` → `User`). Only printing shortens — identity
    /// (method dispatch, conversions, type equality) keeps the
    /// qualified `name`.
    pub fn display_name(&self) -> &str {
        self.name.rsplit('.').next().unwrap_or(&self.name)
    }
}

/// An opaque SQLite database handle. The concrete connection type lives
/// in `zz_stdlib` (rusqlite) so this crate stays dependency-free; the
/// handle is type-erased here as `Arc<dyn Any + Send + Sync>`.
#[derive(Debug, Clone)]
pub struct DbHandle(pub Arc<DbHandleInner>);

/// Inner payload for [`DbHandle`]: a mutex-guarded type-erased connection.
#[derive(Debug)]
pub struct DbHandleInner {
    pub mutex: Mutex<DbHandleInnerState>,
}

/// Inner state of a [`DbHandleInner`]: the type-erased connection and the
/// closed flag, guarded by a single mutex to avoid lock ordering issues.
#[derive(Debug)]
pub struct DbHandleInnerState {
    pub conn: Box<dyn std::any::Any + Send + Sync>,
    /// Set to true when `sqlz.close()` has been called. Further operations
    /// on the handle return an error. The underlying connection is closed
    /// when the last `Arc<DbHandleInner>` reference is dropped.
    pub closed: bool,
}

impl PartialEq for DbHandle {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// An integer range `a..b` / `a..b..step` (boxed so `Value` stays small).
#[derive(Debug, Clone, PartialEq)]
pub struct RangeValue {
    pub start: i64,
    pub end: i64,
    pub step: i64,
}

/// Kind of a flat (unboxed) array: one scalar type stored contiguously.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FlatKind {
    Int,
    Float,
    Bool,
}

/// Contiguous buffer of a single scalar type (flat array storage).
#[derive(Debug, Clone, PartialEq)]
pub enum FlatData {
    Int(Vec<i64>),
    Float(Vec<f64>),
    Bool(Vec<bool>),
}

/// Flat (unboxed) array: a single scalar type in a contiguous buffer,
/// shared by `Arc`. Cloning bumps the refcount (O(1)); mutation goes
/// through `Arc::make_mut` so uniquely-owned buffers are written in
/// place and shared buffers copy once — the same copy-on-write value
/// semantics as [`Value::Array`], without boxing each element.
#[derive(Debug, Clone, PartialEq)]
pub struct FlatArray {
    pub kind: FlatKind,
    pub data: FlatData,
}

impl FlatArray {
    pub fn len(&self) -> usize {
        match &self.data {
            FlatData::Int(d) => d.len(),
            FlatData::Float(d) => d.len(),
            FlatData::Bool(d) => d.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A runtime value.
///
/// Heap-allocates (boxes) every payload larger than a word so the enum fits
/// in 16 bytes (including its discriminant byte and padding). This keeps
/// `LoadSlot`/`StoreSlot`/stack-push copies to a single 16-byte memcpy
/// instead of copying large strings, vectors, or environments inline.
///
/// # Thread safety
///
/// `Value` is `Send` because all cross-thread usage (via `spawn`) operates
/// on deep-cloned, self-contained snapshots where every `FuncValue` carries
/// its own copy of the captured env (no `Rc` back-references). The compiler
/// cannot verify this structurally, so we assert it manually.
#[derive(Debug, Clone)]
pub enum Value {
    Int(i64),
    Float(f64),
    /// A heap-allocated string (thin pointer).
    ///
    /// `Arc<String>` shares the backing store on clone (O(1) bump);
    /// ZZ strings are immutable through every engine path, so no
    /// copy-on-write gate is needed — concat/slice produce fresh
    /// values. Thin pointer keeps `Value` at 16 bytes.
    Str(std::sync::Arc<String>),
    Bool(bool),
    Unit,
    /// `.some(v)` / `.none`.
    Option(Option<Box<Value>>),
    /// `.ok(v)` / `.err(e)`.
    Result(Box<Result<Value, Value>>),
    /// A closure or named function, with its captured environment.
    ///
    /// Closures can capture variables from their enclosing scope. If a
    /// closure captures itself (directly or through a cycle of closures or
    /// objects), the reference count never reaches zero and the values are
    /// leaked. Use `weak()` to break such cycles:
    /// `f := |x| weak(f)(x)` or `a.b = weak(a)`.
    Func(std::rc::Rc<FuncValue>),
    /// `[v1, v2, ...]`.
    ///
    /// `Arc`-backed: cloning an array bumps the store (O(1)) and every
    /// mutation goes through `Arc::make_mut` / `try_unwrap`, which reuses
    /// the buffer when uniquely owned and copies once otherwise — the
    /// same copy value semantics always required.
    Array(std::sync::Arc<Vec<Value>>),
    /// `[v1, v2, ...]` with flat (unboxed) storage: one scalar type in a
    /// contiguous buffer, shared by `Arc`. Elements are raw scalars, so
    /// reads box the scalar on the `Value` boundary but never bump a
    /// per-element refcount, and writes mutate the buffer in place when
    /// uniquely owned. Numeric arrays (`[int]`/`[float]`/`[bool]`).
    FlatArray(std::sync::Arc<FlatArray>),
    /// Contiguous byte buffer (produced by `fs.read_bytes`,
    /// `fs.read_chunk_bytes`). Shares its backing store on clone/slice
    /// (`Arc` + window), so slicing is O(1) and whole-file reads cost
    /// ~1 byte of RSS per byte of file instead of ~31.
    Bytes(Box<BytesData>),
    /// `{k1: v1, k2: v2, ...}` — insertion-ordered key/value pairs.
    ///
    /// `Arc`-backed like arrays: clones bump, mutations copy once.
    /// Large dicts additionally carry a lazy key→first-position index
    /// (see [`DictData`}); small dicts stay a plain linear Vec exactly
    /// as before.
    Dict(std::sync::Arc<DictData>),
    /// A native (Rust-backed) function from the standard library.
    Native(Box<NativeFunc>),
    /// A parsed JSON value (opaque to the type system).
    ///
    /// `Arc`-backed: clones bump the reference count instead of deep-cloning
    /// the whole document; read-only natives borrow, mutations copy once.
    Json(std::sync::Arc<JsonValue>),
    /// An HTTP server handle with its registered routes.
    HttpServer(Box<HttpServer>),
    /// A TCP stream (opaque, wrapped in Arc<Mutex> for clone safety).
    TcpStream(Arc<Mutex<TcpStream>>),
    /// A TCP listener (opaque, wrapped in Arc<Mutex> for clone safety).
    TcpListener(Arc<Mutex<TcpListener>>),
    /// An opaque SQLite database handle (`std.sqlz.open`).
    Db(DbHandle),
    /// A generic opaque handle into the `zz_native_rt` pool (regex patterns,
    /// arg parsers, log spans, …). The tag selects the method namespace.
    Opaque(Box<zz_native_rt::Handle>),
    /// An HTTP response (status + body + headers).
    Response(Box<Response>),
    /// An HTTP request (method/path/body/headers/query/params).
    HttpRequest(Box<HttpRequest>),
    /// A struct instance: its type name and insertion-ordered fields.
    ///
    /// `Arc`-backed like arrays: clones bump, field writes copy once.
    Object(std::sync::Arc<ObjectValue>),
    /// `a..b` or `a..b..step` — an integer range (used by `for` loops).
    Range(Box<RangeValue>),
    /// `(v1, v2, ...)` — tuple value.
    ///
    /// `Arc`-backed like arrays (tuples share the array representation
    /// and support index-set).
    Tuple(std::sync::Arc<Vec<Value>>),
    /// Thread-safe channel (unbounded queue + condvar).
    Chan(Arc<ChanState>),
    /// Join handle from spawn — recv() blocks until task completes.
    TaskJoin(Arc<TaskJoinState>),
    /// A weak reference to a heap-allocated value, used to break reference
    /// cycles (e.g. `a.b = weak(a)` or closure cycles `f := |x| x(f)`).
    ///
    /// Does not keep the referent alive: when the last strong reference is
    /// dropped, the referent is freed and `upgrade()` returns `None`.
    /// Stored as a boxed `std::sync::Weak` so `Value` stays at 16 bytes.
    Weak(Box<std::sync::Weak<Value>>),
}

// SAFETY: `Value` is `Send` because all cross-thread usage (via
// `task.spawn`) operates on snapshots with frozen envs
// (`EnvLink::Frozen`). `FuncValue.env` may be `EnvLink::Owned`
// (`Rc<RefCell<Env>>`, not `Send`) for same-thread closures, but spawn
// paths (`zz_stdlib::natives::concurrency::spawn` and
// `spawn_hook`) always call `env.freeze_arc()` before crossing thread
// boundaries, so only `Frozen` envs are ever sent across threads.
// The compiler cannot verify this structurally.
unsafe impl Send for Value {}
unsafe impl Sync for Value {}
// SAFETY: `FuncValue` is safe to send across threads when its env is
// `EnvLink::Frozen` (see `spawn` and `spawn_hook`, which always call
// `env.freeze_arc()` before crossing thread boundaries). Same-thread
// closures may use `EnvLink::Owned` for mutable capture and must never
// be sent across threads.
unsafe impl Send for FuncValue {}

// `state` access preserves the `Send`/`Sync` invariants above: all
// cross-thread state goes through the single process-global state lock
// (`StateRegistry` in the VM, `zz_state_mutex` in AOT). Snapshots are
// frozen before crossing thread boundaries, so no `Value` containing a
// non-`Send` payload is ever shared between threads without the lock held.

/// Flatten a captured environment into a self-contained `HashMap`.
///
/// Walks the scope chain root→leaf, deep-clones every value, and rewrites
/// nested closures so they carry their own copy of the captured env (no
/// dangling `Rc` references to the original scope chain).  This makes the
/// result safe to move across thread boundaries.
pub fn snapshot_env(env: &EnvLink) -> HashMap<String, Value> {
    let flat = env.flatten();
    // ONE memo for all entries: captured values routinely share envs (e.g.
    // every stdlib func aliases its module scope). A fresh memo per entry
    // re-clones the shared graph once per entry (measured 130ms/spawn for
    // 131 entries); sharing makes it linear.
    let mut seen: HashMap<usize, Value> = HashMap::new();
    flat.into_iter()
        .map(|(k, v)| (k, deep_clone_value(v, &mut seen)))
        .collect()
}

/// Like [`snapshot_env`], but keeps only the `keep` names (exact match).
/// Used for HTTP route handlers: a handler's captured env is the whole
/// global scope (every stdlib/user function), and cloning all of it per
/// route is quadratic across registrations (each new closure captures
/// the server value holding all previous snapshots). Callers pass the
/// handler's static load set (see [`reachable_refs`]); anything unkept
/// resolves at request time through the per-thread funcs/natives tables,
/// exactly as `task.spawn` workers do. One shared memo, same as above.
///
/// Entries whose name is covered by the `funcs`/`natives` tables are
/// dropped even when kept: at request time they resolve to the same
/// table entry (module functions live in the table snapshot, not the
/// env). Without this, a kept dotted name (`routes.handle_search`)
/// drags its entire captured global scope back in through
/// [`deep_clone_value`]. Genuine data bindings and table-unknown
/// closures (e.g. `Decl`-bound) are always cloned.
pub fn snapshot_env_filtered(
    env: &EnvLink,
    keep: &HashSet<String>,
    funcs: &HashMap<String, std::rc::Rc<FuncValue>>,
    natives: &std::sync::Arc<HashMap<String, NativeEntry>>,
) -> HashMap<String, Value> {
    let flat = env.flatten();
    let mut seen: HashMap<usize, Value> = HashMap::new();
    flat.into_iter()
        .filter(|(k, _)| keep.contains(k.as_str()))
        .filter(|(k, v)| match v {
            Value::Func(_) => !funcs.contains_key(k.as_str()),
            Value::Native(_) => !natives.contains_key(k.as_str()),
            _ => true,
        })
        .map(|(k, v)| (k, deep_clone_value(v, &mut seen)))
        .collect()
}

/// Flatten a captured environment into a self-contained `HashMap`, keeping
/// only what the worker chunk may reference.
///
/// `loads` (from [`reachable_refs`]) names every environment resolution
/// Build a worker environment snapshot under copy-on-write.
///
/// The worker gets a fresh owned leaf whose parent is the spawner's
/// frozen ancestors (shared by `Arc`, O(1)) — no per-value deep clones
/// for anything above the leaf. The current leaf's referenced bindings
/// are still deep-cloned (the leaf churns per loop iteration and can
/// never be shared).
///
/// # Exactness (why no fallback is needed)
///
/// A frozen copy is a point-in-time clone of the ancestors, exactly like
/// the old deep-clone snapshots — so every behavior matches:
/// - Later spawner writes can't disturb workers (separate maps), same
///   as before.
/// - Later spawns re-validate the parent shape, whose entries carry
///   mutation versions: any `define`/`assign` anywhere above the leaf
///   forces a re-freeze. Stale frozen copies are impossible on a hit.
/// - Unreferenced names stay visible through the frozen chain, but the
///   worker chunk can only resolve names in its `loads` set (structural
///   invariant of [`reachable_refs`]) — extra visibility is unobservable.
///   Store targets are in `loads` too, so a worker store lands on a
///   detached private copy either way (old: pre-cloned map; new:
///   clone-on-write), invisible to the spawner in both cases.
/// - `Func` entries covered by the table slice resolve to the same
///   object either way (frozen shares it; the table carries it).
pub fn snapshot_env_cow(
    env: &EnvLink,
    funcs: &HashMap<String, std::rc::Rc<FuncValue>>,
    reachable: &HashSet<String>,
    loads: &HashSet<String>,
    keep_cache: &mut SpawnKeepCache,
) -> CowSnapshot {
    // Empty-capture fast path: nothing reachable and nothing loadable
    // means no parent and no leaf bindings — skip everything.
    if reachable.is_empty() && loads.is_empty() {
        return CowSnapshot {
            parent: None,
            leaf: Vec::new(),
        };
    }
    // Validate the parent chain (stable across loop iterations): shape
    // entries carry mutation versions, so any write above the leaf
    // forces a re-freeze. Hits share the cached frozen parent by
    // pointer — the whole snapshot fast path.
    let parent = env.parent_link();
    let parent_shape = match &parent {
        Some(p) => crate::env::Env::chain_shape_from(p),
        None => Vec::new(),
    };
    let frozen = match keep_cache {
        // `pinned` keeps the cached scopes alive, so the address-keyed
        // shape match implies the SAME scopes (no ABA after free). The
        // pin must also match the current parent — shape equality alone
        // can't distinguish a live chain from a same-address reuse.
        Some((ps, r, frozen, pinned))
            if *ps == parent_shape
                && *r == *reachable
                && match (pinned.as_ref(), parent.as_ref()) {
                    (Some(a), Some(b)) => EnvLink::ptr_eq(a, b),
                    (None, None) => true,
                    _ => false,
                } =>
        {
            frozen.clone()
        }
        _ => {
            let frozen = parent.as_ref().map(EnvLink::frozen_view);
            *keep_cache = Some((parent_shape, reachable.clone(), frozen.clone(), parent));
            frozen
        }
    };
    // Current-leaf bindings, resolved live every spawn (the leaf is fresh
    // per loop iteration — cached holders would be stale). Filtered by
    // the same rule as before: referenced, and not table-covered `Func`s.
    // ONE shared memo: leaf values routinely share scopes.
    let mut seen: HashMap<usize, Value> = HashMap::new();
    let mut leaf = Vec::new();
    for name in env.local_names() {
        if !loads.contains(name.as_str()) {
            continue;
        }
        let Some(v) = env.get_local(&name) else {
            continue;
        };
        if let Value::Func(fv) = &v {
            let covered = reachable.contains(name.as_str())
                && funcs
                    .get(name.as_str())
                    .is_some_and(|tf| EnvLink::ptr_eq(&tf.env, &fv.env));
            if covered {
                continue;
            }
        }
        leaf.push((name, deep_clone_value(v, &mut seen)));
    }
    CowSnapshot {
        parent: frozen,
        leaf,
    }
}

/// Snapshot a function table so it is safe to send across thread boundaries.
/// Each `FuncValue`'s captured env is flattened into a self-contained copy.
pub fn snapshot_funcs(
    funcs: &HashMap<String, std::rc::Rc<FuncValue>>,
) -> HashMap<String, FuncValue> {
    let mut out = HashMap::new();
    // ONE memo map for the whole table: module scopes share envs, so a
    // fresh map per value re-clones shared graphs exponentially (165
    // funcs hung spawn outright). Same ptr = same object, so sharing
    // the map is exactly as correct, linear instead of exponential.
    let mut seen: HashMap<usize, Value> = HashMap::new();
    // Memoize flatten per env: many funcs alias the same module scopes, and
    // `flatten` clones every layer per call. Without this the table snapshot
    // re-walks shared chains once per func (measured 100ms+/spawn for 98
    // funcs). Same ptr = same scope chain, so reuse is exactly as correct.
    // NOTE: the cached flat maps are consumed read-only below; the per-entry
    // deep clones still produce independent worker-owned values.
    let mut flats: HashMap<usize, HashMap<String, Value>> = HashMap::new();
    for (name, fv) in funcs {
        let key = fv.env.id();
        // Borrow dance: compute the flat map only on first sight of an env.
        let flat = flats.entry(key).or_insert_with(|| fv.env.flatten());
        let mut fresh = crate::env::Env::new();
        for (k, v) in flat {
            fresh.define(k, deep_clone_value(v.clone(), &mut seen));
        }
        let new_env = fresh.freeze();
        out.insert(
            name.clone(),
            FuncValue {
                params: fv.params.clone(),
                body: fv.body.clone(),
                env: new_env,
                chunk: fv.chunk.clone(),
                chunk_defaults: fv.chunk_defaults.clone(),
                tail_value: fv.tail_value,
            },
        );
    }
    out
}

/// Adopt a detached worker snapshot into the interpreter's shared table.
///
/// Snapshots are produced as owned `FuncValue`s (`snapshot_funcs`,
/// `detach_cached_funcs`) because they cross thread boundaries, while
/// `Interp::funcs` hands out `Rc` shares on every lookup. One `Rc` per
/// entry, constructed on the worker thread that owns the interpreter.
pub fn shared_funcs(owned: HashMap<String, FuncValue>) -> HashMap<String, std::rc::Rc<FuncValue>> {
    owned
        .into_iter()
        .map(|(name, fv)| (name, std::rc::Rc::new(fv)))
        .collect()
}

/// Clone a cached (already detached) function-table snapshot for one worker.
///
/// The cached entries are self-contained, so no flattening is needed — but
/// the nested `Rc` envs must still be re-detached per worker, or workers
/// would alias each other's (and the cache's) environments. A single memo
/// is shared across the whole table, same discipline as [`snapshot_funcs`].
pub fn detach_cached_funcs(cached: &HashMap<String, FuncValue>) -> HashMap<String, FuncValue> {
    let mut seen: HashMap<usize, Value> = HashMap::new();
    let mut out = HashMap::with_capacity(cached.len());
    for (name, fv) in cached {
        // Cached envs are single-scope (built by `snapshot_funcs`), so a
        // plain flatten is a one-layer copy — no chain walk.
        let flat = fv.env.flatten();
        let mut fresh = crate::env::Env::new();
        for (k, v) in flat {
            fresh.define(&k, deep_clone_value(v, &mut seen));
        }
        let new_env = fresh.freeze();
        out.insert(
            name.clone(),
            FuncValue {
                params: fv.params.clone(),
                body: fv.body.clone(),
                env: new_env,
                chunk: fv.chunk.clone(),
                chunk_defaults: fv.chunk_defaults.clone(),
                tail_value: fv.tail_value,
            },
        );
    }
    out
}

/// Compute the function-table names plus the environment names a worker
/// chunk may reference.
///
/// Scans the root chunk (plus transitively referenced function bodies and
/// inline closure chunks) for name operands:
/// - `funcs`: candidates that name (or method-match) table entries, for
///   the worker's table slice. Conservative: exact names plus dotted
///   joins/prefixes for paths, plus a `.{method}` suffix rule so
///   struct/impl method calls (`rect.area()` → `Shape.area`) resolve
///   without knowing the receiver's runtime type.
/// - `loads`: names the worker must resolve through its environment
///   (variable loads, path heads, store targets — a store to a missing
///   name errors, so targets are included). The env snapshot keeps exactly
///   these (plus shadowing definitions); everything else the worker never
///   asks for. Under-inclusion would be a loud resolve error, never silent
///   wrong behavior — and the scan covers every name-carrying op, including
///   method tails (env-first method fallback) and transitive bodies.
pub fn reachable_refs(
    root: &Arc<Chunk>,
    funcs: &HashMap<String, std::rc::Rc<FuncValue>>,
) -> (HashSet<String>, HashSet<String>) {
    let mut names: HashSet<String> = HashSet::new();
    let mut loads: HashSet<String> = HashSet::new();
    // Worklist of chunks to scan; `visited` keys chunk identity so shared
    // bodies (and cycles via MakeFunc) are scanned once.
    let mut stack: Vec<Arc<Chunk>> = vec![Arc::clone(root)];
    let mut visited: HashSet<usize> = HashSet::new();

    // Admit one candidate name: if it names (or method-matches) table
    // entries, include them and enqueue their bodies for transitives.
    //
    // Nested fn to keep borrowck happy (borrows `funcs`/`names`/`stack`
    // mutably across the scan loop).
    fn admit(
        cand: &str,
        funcs: &HashMap<String, std::rc::Rc<FuncValue>>,
        names: &mut HashSet<String>,
        stack: &mut Vec<Arc<Chunk>>,
    ) {
        // Suffix rule needs the dotted form: `area` also matches `Shape.area`.
        let suffix = format!(".{cand}");
        for (key, fv) in funcs.iter() {
            if (key == cand || key.ends_with(suffix.as_str())) && names.insert(key.clone()) {
                if let Some(ch) = fv.chunk.as_ref() {
                    stack.push(Arc::clone(ch));
                }
            }
        }
    }

    while let Some(ch) = stack.pop() {
        let ptr = Arc::as_ptr(&ch) as *const () as usize;
        if !visited.insert(ptr) {
            continue;
        }
        for op in ch.code.iter() {
            match op {
                // Value loads and store targets resolve through the env.
                Op::LoadVar(n, _) | Op::StoreVar(n, _) => {
                    loads.insert(n.clone());
                    admit(n, funcs, &mut names, &mut stack);
                }
                // Move-take homes resolve exactly like `LoadVar` (plus
                // storing back through the same binding).
                Op::TakeVar(n, _) => {
                    loads.insert(n.clone());
                    admit(n, funcs, &mut names, &mut stack);
                }
                Op::VecPush { home, .. }
                | Op::VecPushField { home, .. }
                | Op::VecPushMethod { home, .. }
                | Op::SetFieldTake { home, .. }
                | Op::SetFieldIndexTake { home, .. }
                | Op::StoreIndexTake { home, .. }
                | Op::CompoundIndexTake { home, .. }
                | Op::FieldBinopTake { home, .. }
                | Op::GetFieldIndex { home, .. }
                | Op::LenField { home, .. } => {
                    if let crate::vm::op::TakeHome::Env(n) = home {
                        loads.insert(n.clone());
                        admit(n, funcs, &mut names, &mut stack);
                    }
                }
                Op::LoadPath(parts, _) | Op::StorePath(parts, _) => {
                    if parts.is_empty() {
                        continue;
                    }
                    // Every component: heads resolve as values, and the tail
                    // can name a method looked up bare in the env
                    // (`lookup_method` checks the env first).
                    loads.insert(parts.join("."));
                    for p in parts {
                        loads.insert(p.clone());
                    }
                    admit(&parts.join("."), funcs, &mut names, &mut stack);
                    admit(&parts[0], funcs, &mut names, &mut stack);
                }
                Op::CallPath { parts, .. } => {
                    if parts.is_empty() {
                        continue;
                    }
                    // Callee path resolves like a load (env → funcs →
                    // natives), so its names join the load set — including
                    // the tail, which `lookup_method` may resolve bare.
                    loads.insert(parts.join("."));
                    for p in parts {
                        loads.insert(p.clone());
                    }
                    admit(&parts.join("."), funcs, &mut names, &mut stack);
                    admit(&parts[0], funcs, &mut names, &mut stack);
                    // A method path like `p.sum()` lowers to CallPath; the
                    // receiver's type is only known at runtime, so admit the
                    // tail through the `.{method}` suffix rule too.
                    if parts.len() > 1 {
                        admit(
                            parts.last().expect("checked non-empty"),
                            funcs,
                            &mut names,
                            &mut stack,
                        );
                    }
                }
                // Method names can resolve bare through the env
                // (`lookup_method` fallback), so they join the load set.
                // Native names resolve via the registry only.
                Op::CallMethod { name: n, .. } => {
                    loads.insert(n.clone());
                    admit(n, funcs, &mut names, &mut stack);
                }
                Op::CallNative { name: n, .. } | Op::GetField(n, _) | Op::SetField(n, _) => {
                    admit(n, funcs, &mut names, &mut stack)
                }
                // Definitions bind locally; the body chunk may reference.
                Op::MakeFunc { chunk, .. } => {
                    stack.push(Arc::clone(chunk));
                }
                Op::MakeClosure { chunk, .. } => stack.push(Arc::clone(chunk)),
                Op::DefineVar(_) => {}
                _ => {}
            }
        }
    }
    (names, loads)
}

/// Snapshot a subset of the function table (see [`snapshot_funcs`]).
///
/// Used with [`reachable_func_names`] so a spawn carries only the functions
/// its worker can call instead of the whole table.
pub fn snapshot_funcs_subset(
    funcs: &HashMap<String, std::rc::Rc<FuncValue>>,
    names: &HashSet<String>,
) -> HashMap<String, FuncValue> {
    let filtered: HashMap<String, std::rc::Rc<FuncValue>> = funcs
        .iter()
        .filter(|(k, _)| names.contains(k.as_str()))
        .map(|(k, v)| (k.clone(), std::rc::Rc::clone(v)))
        .collect();
    snapshot_funcs(&filtered)
}

/// Detach a subset of a cached table snapshot for one worker (see
/// [`detach_cached_funcs`]).
pub fn detach_cached_subset(
    cached: &HashMap<String, FuncValue>,
    names: &HashSet<String>,
) -> HashMap<String, FuncValue> {
    if names.len() == cached.len() {
        return detach_cached_funcs(cached);
    }
    let filtered: HashMap<String, FuncValue> = cached
        .iter()
        .filter(|(k, _)| names.contains(k.as_str()))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    detach_cached_funcs(&filtered)
}

/// Deep-clone a value, rewriting any `Value::Func` so its captured env is
/// self-contained (no `Rc` back-references to the original scope chain).
fn deep_clone_value(v: Value, seen: &mut HashMap<usize, Value>) -> Value {
    match v {
        Value::Func(fv) => {
            // Dedup key = env identity + function identity, where function
            // identity is the compiled chunk pointer when present, else
            // params/body content. Rationale:
            // - Keying by env id alone collides: every top-level function
            //   shares one env, so all siblings returned the FIRST-cloned
            //   function (wrong arity/bodies after http.route snapshots).
            // - Keying by FuncValue address never hits: each clone gets a
            //   fresh Box, so cyclic closures regressed forever (stack
            //   overflow).
            // - Bodies alone don't discriminate either: compiled functions
            //   (`Op::MakeFunc`) carry an EMPTY body with behavior in
            //   `chunk`, so all same-arity siblings looked identical.
            // The chunk Arc is shared (not re-allocated) by clones, so its
            // pointer is stable; env links are Rc-shared the same way. A
            // true cycle re-presents the identical key and hits the
            // placeholder below, terminating the walk.
            use std::collections::hash_map::DefaultHasher;
            use std::hash::{Hash, Hasher};
            use std::sync::Arc;
            let mut h = DefaultHasher::new();
            fv.env.id().hash(&mut h);
            match &fv.chunk {
                Some(c) => Arc::as_ptr(c).hash(&mut h),
                None => {
                    format!("{:?}", fv.params).hash(&mut h);
                    format!("{:?}", fv.body).hash(&mut h);
                }
            }
            let key = h.finish() as usize;
            if let Some(cloned) = seen.get(&key) {
                return cloned.clone();
            }
            // Seed with a placeholder so recursive calls return the same Arc.
            let placeholder = FuncValue {
                params: fv.params.clone(),
                body: fv.body.clone(),
                env: EnvLink::new(),
                chunk: fv.chunk.clone(),
                chunk_defaults: fv.chunk_defaults.clone(),
                tail_value: fv.tail_value,
            };
            let placeholder_val = Value::Func(std::rc::Rc::new(placeholder));
            seen.insert(key, placeholder_val.clone());

            // Flatten the captured env and create a self-contained version.
            let flat = fv.env.flatten();
            let mut fresh = crate::env::Env::new();
            for (name, val) in flat {
                fresh.define(&name, deep_clone_value(val, seen));
            }
            let new_env = fresh.freeze();
            let cloned = Value::Func(std::rc::Rc::new(FuncValue {
                params: fv.params.clone(),
                body: fv.body.clone(),
                env: new_env,
                chunk: fv.chunk.clone(),
                chunk_defaults: fv.chunk_defaults.clone(),
                tail_value: fv.tail_value,
            }));
            seen.insert(key, cloned.clone());
            cloned
        }
        Value::Array(arr) => Value::Array(std::sync::Arc::new(
            arr.iter()
                .map(|v| deep_clone_value(v.clone(), seen))
                .collect(),
        )),
        Value::FlatArray(fa) => Value::FlatArray(std::sync::Arc::new(FlatArray {
            kind: fa.kind,
            data: match &fa.data {
                FlatData::Int(d) => FlatData::Int(d.clone()),
                FlatData::Float(d) => FlatData::Float(d.clone()),
                FlatData::Bool(d) => FlatData::Bool(d.clone()),
            },
        })),
        Value::Dict(dict) => Value::Dict(std::sync::Arc::new(DictData::from_entries(
            dict.entries()
                .iter()
                .map(|(k, v)| {
                    (
                        deep_clone_value(k.clone(), seen),
                        deep_clone_value(v.clone(), seen),
                    )
                })
                .collect(),
        ))),
        Value::Option(opt) => Value::Option(opt.map(|v| Box::new(deep_clone_value(*v, seen)))),
        Value::Result(res) => Value::Result(Box::new(match *res {
            Ok(v) => Ok(deep_clone_value(v, seen)),
            Err(e) => Err(deep_clone_value(e, seen)),
        })),
        Value::Tuple(items) => Value::Tuple(std::sync::Arc::new(
            items
                .iter()
                .map(|v| deep_clone_value(v.clone(), seen))
                .collect(),
        )),
        Value::Object(obj) => Value::Object(std::sync::Arc::new(ObjectValue {
            name: obj.name.clone(),
            fields: obj
                .fields
                .iter()
                .map(|(n, v)| (n.clone(), deep_clone_value(v.clone(), seen)))
                .collect(),
        })),
        // Primitives and opaque Arc-wrapped types: cheap clone is fine.
        other => other,
    }
}

/// Index threshold: dicts at or below this size stay linear (a hash probe
/// costs more than a few comparisons); larger dicts carry a key index.
/// Small dicts — headers, query pairs, literals — behave exactly as before.
const DICT_INDEX_THRESHOLD: usize = 8;

/// Hashable dict-key fast lane: ints, bools, and strings cover every key
/// the stdlib and fixtures use. Anything else (floats — NaN never equals
/// itself — arrays, objects, funcs, ...) falls back to the linear scan
/// with byte-identical `Value ==` semantics.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum DictKey {
    Int(i64),
    Bool(bool),
    Str(std::sync::Arc<String>),
}

impl DictKey {
    pub(crate) fn of(key: &Value) -> Option<DictKey> {
        match key {
            Value::Int(i) => Some(DictKey::Int(*i)),
            Value::Bool(b) => Some(DictKey::Bool(*b)),
            // `Arc` bump only: the index shares the key's backing store.
            Value::Str(s) => Some(DictKey::Str(std::sync::Arc::clone(s))),
            _ => None,
        }
    }
}

/// Insertion-ordered dict backing store with a lazy key index.
///
/// `entries` is the source of truth (order, duplicates, iteration);
/// `index` is a pure cache: key → FIRST occurrence (matching the linear
/// `find`), built once the dict outgrows [`DICT_INDEX_THRESHOLD`] and
/// maintained by every mutator. All fields are private so the invariant
/// (index consistent or absent) holds by construction.
#[derive(Debug, Clone, Default)]
pub struct DictData {
    entries: Vec<(Value, Value)>,
    index: Option<HashMap<DictKey, usize>>,
}

impl DictData {
    /// Empty dict.
    pub fn new() -> Self {
        DictData {
            entries: Vec::new(),
            index: None,
        }
    }

    /// Build from ordered pairs, indexing only when large enough to win.
    /// Duplicate keys keep every occurrence; the index (like the old
    /// linear scan) resolves to the first.
    pub fn from_entries(entries: Vec<(Value, Value)>) -> Self {
        let mut dict = DictData {
            entries,
            index: None,
        };
        if dict.entries.len() > DICT_INDEX_THRESHOLD {
            dict.rebuild_index();
        }
        dict
    }

    /// Rebuild the index from scratch (first occurrence wins).
    fn rebuild_index(&mut self) {
        let mut index = HashMap::with_capacity(self.entries.len());
        for (i, (k, _)) in self.entries.iter().enumerate() {
            if let Some(dk) = DictKey::of(k) {
                index.entry(dk).or_insert(i);
            }
        }
        self.index = Some(index);
    }

    /// Build the index once the dict outgrows the linear lane.
    fn ensure_index(&mut self) {
        if self.index.is_none() && self.entries.len() > DICT_INDEX_THRESHOLD {
            self.rebuild_index();
        }
    }

    /// Number of pairs (including duplicate keys, as before).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the dict holds no pairs.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Ordered pair iterator (insertion order, duplicates included).
    pub fn iter(&self) -> std::slice::Iter<'_, (Value, Value)> {
        self.entries.iter()
    }

    /// Ordered pairs as a slice (positional iteration, direct indexing).
    pub fn entries(&self) -> &[(Value, Value)] {
        &self.entries
    }

    /// Consume into the ordered pairs, dropping the index (used by
    /// by-value iteration fast paths that only need the entries).
    pub fn into_entries(self) -> Vec<(Value, Value)> {
        self.entries
    }

    /// Read a key: O(1) on the indexed lane, linear scan otherwise —
    /// same miss errors, same first-match rule.
    pub fn get(&self, key: &Value) -> Option<&Value> {
        match (&self.index, DictKey::of(key)) {
            (Some(index), Some(dk)) => index.get(&dk).map(|&i| &self.entries[i].1),
            _ => self.entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
        }
    }

    /// Owned read (the common `d[k]` path).
    pub fn get_cloned(&self, key: &Value) -> Option<Value> {
        self.get(key).cloned()
    }

    /// Write `dict[key] = value`: first-match update, else append —
    /// exactly the old linear semantics, with the index maintained.
    pub fn insert(&mut self, key: Value, value: Value) {
        if let Some(dk) = DictKey::of(&key) {
            if let Some(index) = self.index.as_mut() {
                if let Some(&i) = index.get(&dk) {
                    debug_assert!(self.entries[i].0 == key);
                    self.entries[i].1 = value;
                    return;
                }
                let i = self.entries.len();
                self.entries.push((key, value));
                index.insert(dk, i);
                return;
            }
        }
        if let Some(slot) = self
            .entries
            .iter_mut()
            .find(|pair| pair.0 == key)
            .map(|pair| &mut pair.1)
        {
            *slot = value;
        } else {
            self.entries.push((key, value));
            self.ensure_index();
        }
    }

    /// Retain only matching pairs, rebuilding the index when present
    /// (positions may have shifted). Rare path (one legacy caller).
    pub fn retain(&mut self, mut pred: impl FnMut(&(Value, Value)) -> bool) {
        self.entries.retain(|e| pred(e));
        if self.index.is_some() {
            if self.entries.len() > DICT_INDEX_THRESHOLD {
                self.rebuild_index();
            } else {
                self.index = None;
            }
        }
    }
}

impl FromIterator<(Value, Value)> for DictData {
    // Lets pair iterators `.collect()` straight into an indexed dict
    // (headers, query pairs, JSON objects built from Rust tuples).
    fn from_iter<I: IntoIterator<Item = (Value, Value)>>(iter: I) -> Self {
        DictData::from_entries(iter.into_iter().collect())
    }
}

impl<'a> IntoIterator for &'a DictData {
    type Item = &'a (Value, Value);
    type IntoIter = std::slice::Iter<'a, (Value, Value)>;
    // Borrowed iteration in insertion order (JSON encoding, header scans).
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl PartialEq for DictData {
    // The index is a pure cache: equality compares entries only, so two
    // dicts with identical pairs are equal however each was built.
    // Order-independent: every (key, value) in self must exist in other.
    // Uses other's index for O(1) key lookup when available.
    fn eq(&self, other: &Self) -> bool {
        if self.entries.len() != other.entries.len() {
            return false;
        }
        for (k, v) in &self.entries {
            match other.get(k) {
                Some(other_v) if other_v == v => {}
                _ => return false,
            }
        }
        true
    }
}

/// Deep-copy a value into a fully independent value (the `clone(x)`
/// builtin, #267). Cycle-safe; shared backing stores are duplicated.
pub fn deep_clone(v: Value) -> Value {
    deep_clone_value(v, &mut HashMap::new())
}

/// Create a weak reference to `v`. The weak reference does not keep `v`
/// alive: when the last strong reference is dropped, `v` is freed and
/// `upgrade()` returns `None`. Used to break reference cycles
/// (e.g. `a.b = weak(a)` or closure cycles `f := |x| x(f)`).
///
/// The referent is heap-allocated via `Arc`; the weak handle only holds a
/// `std::sync::Weak` so it does not contribute to the strong count.
pub fn weak(v: &Value) -> Value {
    let arc = std::sync::Arc::new(v.clone());
    let weak = std::sync::Arc::downgrade(&arc);
    // Keep the strong reference alive so `upgrade()` can succeed. The
    // allocation lives as long as the weak handle exists; `weak()` is
    // intended for infrequent use (cycle breaking), so the small leak is
    // acceptable.
    std::mem::forget(arc);
    Value::Weak(Box::new(weak))
}

/// Attempt to upgrade a `Value::Weak` to a strong reference. Returns
/// `None` if the referent has already been freed. Non-weak values are
/// returned as-is.
pub fn upgrade(v: Value) -> Option<Value> {
    match v {
        Value::Weak(w) => w.upgrade().map(|arc| (*arc).clone()),
        other => Some(other),
    }
}

/// A JSON value (see [`crate::json`]).
pub use crate::json::JsonValue;

/// Contiguous byte buffer with a shared backing store: `data` is
/// reference-counted, `[start, start+len)` is this value's window.
/// Clone and slice only bump the `Arc` (no byte copies).
#[derive(Debug, Clone, PartialEq)]
pub struct BytesData {
    data: std::sync::Arc<Vec<u8>>,
    start: usize,
    len: usize,
}

impl BytesData {
    /// Take ownership of a fresh buffer (whole window).
    pub fn new(data: Vec<u8>) -> Self {
        let len = data.len();
        BytesData {
            data: std::sync::Arc::new(data),
            start: 0,
            len,
        }
    }

    /// Borrow a `Vec` without copying (used by fs reads that already own
    /// the buffer).
    pub fn from_vec(data: Vec<u8>) -> Self {
        Self::new(data)
    }

    /// Share an existing `Arc` buffer (used by the `std.fs` content cache:
    /// repeated `read_bytes`/`read_bytes_at` calls are an `Arc` bump).
    pub fn from_shared(data: std::sync::Arc<Vec<u8>>) -> Self {
        let len = data.len();
        BytesData {
            data,
            start: 0,
            len,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Visible window as a slice (zero-copy).
    pub fn as_slice(&self) -> &[u8] {
        &self.data[self.start..self.start + self.len]
    }

    /// One byte as `u8`, or `None` out of bounds (no negative wrap here —
    /// callers normalize first).
    pub fn get(&self, i: usize) -> Option<u8> {
        if i < self.len {
            Some(self.data[self.start + i])
        } else {
            None
        }
    }

    /// O(1) sub-window sharing the same backing store.
    pub fn slice(&self, a: usize, b: usize) -> Self {
        let a = a.min(self.len);
        let b = b.min(self.len).max(a);
        BytesData {
            data: std::sync::Arc::clone(&self.data),
            start: self.start + a,
            len: b - a,
        }
    }
}

/// An HTTP server: registered (method, path, handler) routes.
#[derive(Debug, Clone, PartialEq)]
pub struct HttpServer {
    pub routes: Vec<(String, String, Value)>,
    pub middlewares: Vec<Value>,
    /// Post-middleware: `fn(req, res) -> res`, applied to handler output
    /// (response-header injection like CORS/secure-headers lives here).
    pub post_middlewares: Vec<Value>,
    pub log_enabled: bool,
    /// Static roots: `(url_prefix, dir)` in registration order.
    /// `serve_dir` registers `("/", dir)`; first matching prefix wins.
    pub static_dirs: Vec<(String, String)>,
    /// Token-bucket rate limit shared across clones/workers (`Arc` state;
    /// equality compares config only — buckets are runtime state).
    pub rate_limit: Option<RateLimit>,
    /// Append `Strict-Transport-Security` when absent. Set by `listen_tls*`
    /// (never on cleartext); handler-set values always win.
    pub hsts: bool,
    /// WebSocket-upgrade routes: `(path_pattern, handler)` where the
    /// handler is `fn(req, tcp_stream)`. Checked before normal dispatch
    /// when the request carries `Upgrade: websocket` (+ key).
    pub hijack_routes: Vec<(String, Value)>,
}

/// Shared token-bucket limiter: `max_requests` per `window_ms`, per client
/// key (peer IP on sockets, `"http.test"` in-process). Buckets refill
/// lazily; the map is capped (fail-open reset) so distinct-IP floods can't
/// grow memory without bound.
#[derive(Debug, Clone)]
pub struct RateLimit {
    pub max_requests: u64,
    pub window_ms: u64,
    pub state: Arc<Mutex<HashMap<String, RateBucket>>>,
}

impl PartialEq for RateLimit {
    fn eq(&self, other: &Self) -> bool {
        self.max_requests == other.max_requests && self.window_ms == other.window_ms
    }
}

/// One client's bucket: fractional tokens + last refill instant.
#[derive(Debug, Clone)]
pub struct RateBucket {
    pub tokens: f64,
    pub last: Instant,
}

/// Max tracked client keys per limiter; overflow resets all buckets
/// (fail-open: availability over precision under key floods).
pub const RATE_LIMIT_MAX_KEYS: usize = 4096;

/// An HTTP response: status code, body, and headers.
#[derive(Debug, Clone, PartialEq)]
pub struct Response {
    pub status: u16,
    pub body: String,
    pub headers: Vec<(String, String)>,
}

/// An HTTP request passed to route handlers and middleware: method, path,
/// body, headers, query pairs, and route params. Owned strings so requests
/// are `Send` and snapshot-safe across connection threads.
///
/// `body` is the lossy-text view (back-compat for `req.body`, `body_json`,
/// `body_form`); `body_raw` is the exact received bytes (`req.body_bytes()`),
/// so binary uploads round-trip without UTF-8 mangling.
#[derive(Debug, Clone, PartialEq)]
pub struct HttpRequest {
    pub method: String,
    pub path: String,
    pub body: String,
    pub body_raw: Option<BytesData>,
    pub headers: Vec<(String, String)>,
    pub query: Vec<(String, String)>,
    pub params: Vec<(String, String)>,
}

/// A native function reference: name + arity. The implementation lives in
/// the interpreter's native registry.
#[derive(Debug, Clone, PartialEq)]
pub struct NativeFunc {
    pub name: String,
    pub arity: usize,
}

/// A callable value: parameter list, body expression, and the environment
/// captured at definition time (shared by reference).
#[derive(Debug, Clone)]
pub struct FuncValue {
    pub params: Vec<Param>,
    pub body: Expr,
    /// Captured environment. For cross-thread spawning, this must be
    /// `EnvLink::Frozen` (see `snapshot_funcs` and `deep_clone_value`).
    /// Same-thread closures may use `EnvLink::Owned` for mutable capture.
    /// The `unsafe impl Send for Value` is sound only because spawn
    /// paths freeze envs before crossing thread boundaries.
    pub env: EnvLink,
    /// Pre-compiled bytecode body, when the function was defined through the
    /// Phase 6 compiler. `None` for tree-walker-created closures.
    pub chunk: Option<std::sync::Arc<crate::vm::Chunk>>,
    /// Pre-compiled default-argument bodies, parallel to `params`. `Some`
    /// entries come from `.zzc` loads (which carry no AST to evaluate);
    /// the normal compile path leaves this empty and evaluates the AST
    /// `Param::default` instead. Tree-walker values never set it.
    pub chunk_defaults: Vec<Option<std::sync::Arc<crate::vm::Chunk>>>,
    /// Whether the body's trailing expression is its value. `true` for
    /// closures (expression bodies); `false` for named functions, which
    /// return only through `return` and fall off with `unit`.
    pub tail_value: bool,
}

impl Value {
    /// Promote a numeric value to float (used for mixed arithmetic).
    pub fn to_float(&self) -> Option<f64> {
        match self {
            Value::Int(i) => Some(*i as f64),
            Value::Float(f) => Some(*f),
            _ => None,
        }
    }

    /// `float(v)` fast path for scalar `v`: a conversion that can never
    /// fail, evaluated in Rust without the C-ABI round trip (FFI + C-side
    /// option malloc). Byte-identical to `zz_float_cast`'s ZZ_INT/ZZ_FLOAT
    /// arms: int widens exactly, float is identity. `None` for
    /// non-scalars — string parsing keeps the C twin's strtod path.
    pub fn fast_float_cast(&self) -> Option<Value> {
        match self {
            Value::Int(i) => Some(Value::Option(Some(Box::new(Value::Float(*i as f64))))),
            Value::Float(_) => Some(Value::Option(Some(Box::new(self.clone())))),
            _ => None,
        }
    }

    /// `int(v)` fast path for scalar `v`. Mirrors `zz_int_cast`'s
    /// ZZ_FLOAT arm exactly (NaN→0, ±∞/out-of-range saturate to the i64
    /// ends, otherwise truncate toward zero) and passes ints through.
    /// `None` for non-scalars — string parsing keeps the C twin.
    pub fn fast_int_cast(&self) -> Option<Value> {
        match self {
            Value::Int(_) => Some(Value::Option(Some(Box::new(self.clone())))),
            Value::Float(f) => {
                // Explicit isnan: never rely on the (saturating) `as`
                // cast for the ends — NaN maps to 0, not 0-saturation.
                let n = if f.is_nan() {
                    0
                } else if *f >= i64::MAX as f64 {
                    i64::MAX
                } else if *f <= i64::MIN as f64 {
                    i64::MIN
                } else {
                    *f as i64
                };
                Some(Value::Option(Some(Box::new(Value::Int(n)))))
            }
            _ => None,
        }
    }

    /// Compiled-function projection for the VM's direct-call fast path:
    /// the bytecode chunk, the definition environment, and the declared
    /// arity — everything entering a frame needs, without the
    /// `FuncValue` clone (`params`, `defaults`) that `Value::clone` costs.
    ///
    /// `None` for everything else, including closures that exist only as
    /// AST and must run through the tree-walker.
    pub fn callable_parts(&self) -> Option<(Arc<Chunk>, EnvLink, usize)> {
        match self {
            Value::Func(fv) => fv
                .chunk
                .as_ref()
                .map(|chunk| (Arc::clone(chunk), fv.env.clone(), fv.params.len())),
            _ => None,
        }
    }

    /// Display string for user-facing output (interpolation, `str()`,
    /// `println` nesting): auto-unwraps `Option` layers so `.some(v)`
    /// renders as `v` and `.none` renders as `none` (no dot), without
    /// exposing the raw variant structure. Nested options inside
    /// arrays/dicts/tuples/objects/results are unwrapped recursively.
    /// `Display` (`to_string`) keeps the explicit `.some(v)` / `.none`
    /// debug form for `dbg(...)` and `:?` specs.
    pub fn to_display_string(&self) -> String {
        let mut out = String::new();
        self.write_display(&mut out, 0);
        out
    }

    fn write_display(&self, out: &mut String, depth: usize) {
        const MAX_DEPTH: usize = 32;
        if depth >= MAX_DEPTH {
            out.push_str("...");
            return;
        }
        match self {
            // Auto-unwrap: consecutive `.some` layers collapse to inner.
            Value::Option(Some(v)) => v.write_display(out, depth + 1),
            Value::Option(None) => out.push_str("none"),
            Value::Array(vs) => {
                out.push('[');
                for (i, v) in vs.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    v.write_display(out, depth + 1);
                }
                out.push(']');
            }
            Value::FlatArray(fa) => {
                out.push('[');
                match &fa.data {
                    FlatData::Int(d) => {
                        for (i, v) in d.iter().enumerate() {
                            if i > 0 {
                                out.push_str(", ");
                            }
                            out.push_str(&v.to_string());
                        }
                    }
                    FlatData::Float(d) => {
                        for (i, v) in d.iter().enumerate() {
                            if i > 0 {
                                out.push_str(", ");
                            }
                            out.push_str(&v.to_string());
                        }
                    }
                    FlatData::Bool(d) => {
                        for (i, v) in d.iter().enumerate() {
                            if i > 0 {
                                out.push_str(", ");
                            }
                            out.push_str(&v.to_string());
                        }
                    }
                }
                out.push(']');
            }
            Value::Dict(entries) => {
                out.push('{');
                for (i, (k, v)) in entries.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    k.write_display(out, depth + 1);
                    out.push_str(": ");
                    v.write_display(out, depth + 1);
                }
                out.push('}');
            }
            Value::Tuple(vs) => {
                out.push('(');
                for (i, v) in vs.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    v.write_display(out, depth + 1);
                }
                out.push(')');
            }
            Value::Object(o) => {
                // Enum variant values print in constructor form:
                // `Token.IntLit(5)`, `Token.Eof`. Shape rule: a dotted
                // name with no fields (unit variant) or exactly one
                // `value` field (payload variant).
                // Edge: a struct with exactly one field named `value`
                // (`struct Wrap { value: int }`) shares the payload shape
                // and prints as `Wrap(5)` — cosmetic only, equality and
                // field access are unaffected.
                let is_enum_shape = o.name.contains('.')
                    && (o.fields.is_empty()
                        || (o.fields.len() == 1 && o.fields[0].0.as_ref() == "value"));
                if is_enum_shape {
                    // Like structs, the module namespace is shortened off
                    // (`shapes.Token.Eof` → `Token.Eof`); identity keeps
                    // the qualified name. Only with a real namespace
                    // present (3+ segments): bare `Token.Eof` prints whole.
                    let segs: Vec<&str> = o.name.split('.').collect();
                    let short = if segs.len() >= 3 {
                        o.name
                            .split_once('.')
                            .map(|(_, rest)| rest)
                            .unwrap_or(&o.name)
                    } else {
                        &o.name
                    };
                    out.push_str(short);
                    out.push('(');
                    for (i, (_, v)) in o.fields.iter().enumerate() {
                        if i > 0 {
                            out.push_str(", ");
                        }
                        v.write_display(out, depth + 1);
                    }
                    out.push(')');
                } else {
                    out.push_str(o.display_name());
                    out.push('{');
                    for (i, (k, v)) in o.fields.iter().enumerate() {
                        if i > 0 {
                            out.push_str(", ");
                        }
                        out.push_str(k);
                        out.push_str(": ");
                        v.write_display(out, depth + 1);
                    }
                    out.push('}');
                }
            }
            Value::Result(r) => match &**r {
                Ok(v) => {
                    out.push_str(".ok(");
                    v.write_display(out, depth + 1);
                    out.push(')');
                }
                Err(e) => {
                    out.push_str(".err(");
                    e.write_display(out, depth + 1);
                    out.push(')');
                }
            },
            // All other variants render like `Display`.
            other => out.push_str(&other.to_string()),
        }
    }

    #[inline(always)]
    pub fn is_truthy(&self) -> bool {
        matches!(self, Value::Bool(true))
    }

    /// The runtime type name of this value (used by `typeof` and error
    /// messages). Struct instances report their type name.
    pub fn type_name(&self) -> String {
        match self {
            Value::Int(_) => "int".to_string(),
            Value::Float(_) => "float".to_string(),
            Value::Str(_) => "str".to_string(),
            Value::Bool(_) => "bool".to_string(),
            Value::Unit => "unit".to_string(),
            Value::Option(_) => "option".to_string(),
            Value::Result(_) => "result".to_string(),
            Value::Func(_) => "func".to_string(),
            Value::Array(_) => "array".to_string(),
            Value::FlatArray(_) => "array".to_string(),
            Value::Bytes(_) => "bytes".to_string(),
            Value::Dict(_) => "dict".to_string(),
            Value::Native(_) => "native".to_string(),
            Value::Json(_) => "json".to_string(),
            Value::HttpServer(_) => "http.server".to_string(),
            Value::TcpStream(_) => "tcp.stream".to_string(),
            Value::TcpListener(_) => "tcp.listener".to_string(),
            Value::Db(_) => "db".to_string(),
            Value::Opaque(h) => h.tag.clone(),
            Value::Response(_) => "http.response".to_string(),
            Value::HttpRequest(_) => "http.request".to_string(),
            Value::Object(o) => o.name.clone(),
            Value::Range(_) => "range".to_string(),
            Value::Tuple(_) => "tuple".to_string(),
            Value::Chan(_) => "chan".to_string(),
            Value::TaskJoin(_) => "task.join".to_string(),
            Value::Weak(_) => "weak".to_string(),
        }
    }

    /// The method namespace for this value type, used for method dispatch.
    /// Returns "str" for strings, "vec" for arrays, the struct namespace for
    /// objects, and None for types without method support.
    ///
    /// Returns an owned `String` (rather than a leaked `&'static str`) so
    /// long-running programs creating many opaque handles or objects do not
    /// grow memory unboundedly.
    pub fn method_namespace(&self) -> Option<String> {
        match self {
            Value::Str(_) => Some("str".to_string()),
            Value::Array(_) => Some("vec".to_string()),
            Value::Bytes(_) => Some("bytes".to_string()),
            Value::Option(_) => Some("option".to_string()),
            Value::Result(_) => Some("result".to_string()),
            Value::Int(_) => Some("int".to_string()),
            Value::Float(_) => Some("float".to_string()),
            Value::Bool(_) => Some("bool".to_string()),
            Value::TcpStream(_) => Some("net".to_string()),
            Value::TcpListener(_) => Some("net".to_string()),
            Value::HttpServer(_) => Some("http".to_string()),
            Value::Db(_) => Some("sqlz".to_string()),
            // Opaque handles dispatch on their tag (e.g. a `"regex"` handle
            // resolves `regex.is_match`). Owned `String` — no `Box::leak`.
            Value::Opaque(h) => Some(h.tag.clone()),
            Value::Response(_) => Some("http".to_string()),
            Value::HttpRequest(_) => Some("http".to_string()),
            Value::Chan(_) => Some("chan".to_string()),
            Value::TaskJoin(_) => None,
            Value::Object(o) => {
                // Extract namespace from struct name (e.g., "shapes.Point" -> "shapes")
                o.name.rsplit_once('.').map(|(ns, _)| ns.to_string())
            }
            _ => None,
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Value::Int(i) => write!(f, "{i}"),
            // Always show a decimal point so floats are distinguishable.
            Value::Float(x) => {
                if x.is_finite() && x.fract() == 0.0 {
                    write!(f, "{x:.1}")
                } else {
                    write!(f, "{x}")
                }
            }
            Value::Str(s) => write!(f, "{s}"),
            Value::Bool(b) => write!(f, "{b}"),
            Value::Unit => write!(f, ""),
            Value::Option(Some(v)) => write!(f, ".some({v})"),
            Value::Option(None) => write!(f, ".none"),
            Value::Result(r) => match &**r {
                Ok(v) => write!(f, ".ok({v})"),
                Err(e) => write!(f, ".err({e})"),
            },
            Value::Func(_) => write!(f, "<func>"),
            Value::Array(vs) => {
                write!(f, "[")?;
                for (i, v) in vs.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{v}")?;
                }
                write!(f, "]")
            }
            Value::FlatArray(fa) => {
                write!(f, "[")?;
                match &fa.data {
                    FlatData::Int(d) => {
                        for (i, v) in d.iter().enumerate() {
                            if i > 0 {
                                write!(f, ", ")?;
                            }
                            write!(f, "{v}")?;
                        }
                    }
                    FlatData::Float(d) => {
                        for (i, v) in d.iter().enumerate() {
                            if i > 0 {
                                write!(f, ", ")?;
                            }
                            write!(f, "{v}")?;
                        }
                    }
                    FlatData::Bool(d) => {
                        for (i, v) in d.iter().enumerate() {
                            if i > 0 {
                                write!(f, ", ")?;
                            }
                            write!(f, "{v}")?;
                        }
                    }
                }
                write!(f, "]")
            }
            // Same shape as an int array (`[104, 105]`) so byte buffers
            // print exactly like the old boxed representation.
            Value::Bytes(b) => {
                write!(f, "[")?;
                for (i, byte) in b.as_slice().iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{byte}")?;
                }
                write!(f, "]")
            }
            Value::Dict(entries) => {
                write!(f, "{{")?;
                for (i, (k, v)) in entries.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{k}: {v}")?;
                }
                write!(f, "}}")
            }
            Value::Native(nf) => write!(f, "<native {}>", nf.name),
            Value::Json(j) => write!(f, "{}", j.as_ref()),
            Value::HttpServer(_) => write!(f, "<http server>"),
            Value::TcpStream(_) => write!(f, "<tcp stream>"),
            Value::TcpListener(_) => write!(f, "<tcp listener>"),
            Value::Response(res) => write!(f, "<http response {}>", res.status),
            Value::HttpRequest(req) => write!(f, "<http request {} {}>", req.method, req.path),
            Value::Object(o) => {
                write!(f, "{}{{", o.display_name())?;
                for (i, (k, v)) in o.fields.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{k}: {v}")?;
                }
                write!(f, "}}")
            }
            Value::Range(r) => {
                if r.step == 1 {
                    write!(f, "{}..{}", r.start, r.end)
                } else {
                    write!(f, "{}..{}..{}", r.start, r.end, r.step)
                }
            }
            Value::Tuple(vs) => {
                write!(f, "(")?;
                for (i, v) in vs.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{v}")?;
                }
                write!(f, ")")
            }
            Value::Chan(_) => write!(f, "<chan>"),
            Value::TaskJoin(_) => write!(f, "<task.join>"),
            Value::Db(_) => write!(f, "<db>"),
            Value::Opaque(h) => write!(f, "<{} #{}>", h.tag, h.id),
            Value::Weak(w) => match w.upgrade() {
                Some(_) => write!(f, "<weak>"),
                None => write!(f, "<weak: expired>"),
            },
        }
    }
}

/// Compare a [`FlatArray`] with a boxed [`Value::Array`] element-by-element.
fn flat_array_eq_array(fa: &std::sync::Arc<FlatArray>, arr: &std::sync::Arc<Vec<Value>>) -> bool {
    match &fa.data {
        FlatData::Int(d) => {
            d.len() == arr.len()
                && d.iter()
                    .zip(arr.iter())
                    .all(|(a, b)| matches!(b, Value::Int(v) if a == v))
        }
        FlatData::Float(d) => {
            d.len() == arr.len()
                && d.iter()
                    .zip(arr.iter())
                    .all(|(a, b)| matches!(b, Value::Float(v) if a == v))
        }
        FlatData::Bool(d) => {
            d.len() == arr.len()
                && d.iter()
                    .zip(arr.iter())
                    .all(|(a, b)| matches!(b, Value::Bool(v) if a == v))
        }
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Value::Int(a), Value::Int(b)) => a == b,
            (Value::Float(a), Value::Float(b)) => a == b,
            (Value::Str(a), Value::Str(b)) => a == b,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Unit, Value::Unit) => true,
            (Value::Option(a), Value::Option(b)) => a == b,
            (Value::Result(a), Value::Result(b)) => a == b,
            (Value::Array(a), Value::Array(b)) => a == b,
            (Value::FlatArray(a), Value::FlatArray(b)) => a == b,
            // Flat vs boxed: compare element-by-element for value equality.
            (Value::FlatArray(fa), Value::Array(arr)) => flat_array_eq_array(fa, arr),
            (Value::Array(arr), Value::FlatArray(fa)) => flat_array_eq_array(fa, arr),
            (Value::Bytes(a), Value::Bytes(b)) => a.as_slice() == b.as_slice(),
            (Value::Dict(a), Value::Dict(b)) => a == b,
            (Value::Json(a), Value::Json(b)) => a == b,
            (Value::Tuple(a), Value::Tuple(b)) => a == b,
            (Value::Response(a), Value::Response(b)) => a == b,
            (Value::HttpRequest(a), Value::HttpRequest(b)) => a == b,
            (Value::HttpServer(_), Value::HttpServer(_)) => std::ptr::eq(self, other),
            (Value::Object(a), Value::Object(b)) => a == b,
            // Opaque types: compare by Arc pointer (identity, not deep equality)
            (Value::TcpStream(a), Value::TcpStream(b)) => Arc::ptr_eq(a, b),
            (Value::TcpListener(a), Value::TcpListener(b)) => Arc::ptr_eq(a, b),
            // Func and Native: compare by reference identity (not deep equality)
            (Value::Func(_), Value::Func(_)) => std::ptr::eq(self, other),
            (Value::Native(_), Value::Native(_)) => std::ptr::eq(self, other),
            (Value::Range(a), Value::Range(b)) => a == b,
            // Chan and TaskJoin: compare by Arc pointer (identity)
            (Value::Chan(a), Value::Chan(b)) => Arc::ptr_eq(a, b),
            (Value::TaskJoin(a), Value::TaskJoin(b)) => Arc::ptr_eq(a, b),
            // Db handles: identity (same connection)
            (Value::Db(a), Value::Db(b)) => a == b,
            // Opaque handles: same tag and pool id (same object).
            (Value::Opaque(a), Value::Opaque(b)) => a == b,
            // Weak references: compare by weak-pointer identity.
            (Value::Weak(a), Value::Weak(b)) => std::ptr::eq(a, b),
            _ => false,
        }
    }
}

#[cfg(test)]
mod size_assert {
    use super::*;
    #[test]
    fn value_fits_in_16_bytes() {
        assert!(
            std::mem::size_of::<Value>() <= 16,
            "Value grew to {} bytes",
            std::mem::size_of::<Value>()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn int_displays_plain() {
        assert_eq!(Value::Int(42).to_string(), "42");
    }

    #[test]
    fn float_always_shows_decimal() {
        assert_eq!(Value::Float(3.0).to_string(), "3.0");
        assert_eq!(Value::Float(3.5).to_string(), "3.5");
    }

    #[test]
    fn unit_displays_empty() {
        assert_eq!(Value::Unit.to_string(), "");
    }

    #[test]
    fn array_displays() {
        assert_eq!(
            Value::Array(std::sync::Arc::new(vec![Value::Int(1), Value::Int(2)])).to_string(),
            "[1, 2]"
        );
    }

    #[test]
    fn dict_displays() {
        assert_eq!(
            Value::Dict(std::sync::Arc::new(DictData::from_entries(vec![
                (Value::Str("a".to_string().into()), Value::Int(1)),
                (Value::Str("b".to_string().into()), Value::Int(2)),
            ])))
            .to_string(),
            "{a: 1, b: 2}"
        );
    }

    #[test]
    fn variants_display() {
        assert_eq!(
            Value::Option(Some(Box::new(Value::Int(1)))).to_string(),
            ".some(1)"
        );
        assert_eq!(Value::Option(None).to_string(), ".none");
        assert_eq!(
            Value::Result(Box::new(Ok(Value::Int(1)))).to_string(),
            ".ok(1)"
        );
        assert_eq!(
            Value::Result(Box::new(Err(Value::Str("x".to_string().into())))).to_string(),
            ".err(x)"
        );
    }

    #[test]
    fn option_display_unwraps_for_interpolation() {
        // Top-level `.some` unwraps; `.none` becomes `none` (no dot).
        assert_eq!(
            Value::Option(Some(Box::new(Value::Int(42)))).to_display_string(),
            "42"
        );
        assert_eq!(Value::Option(None).to_display_string(), "none");
        // Nested layers collapse recursively.
        assert_eq!(
            Value::Option(Some(Box::new(Value::Option(Some(Box::new(Value::Int(1)))))))
                .to_display_string(),
            "1"
        );
        // Debug form still preserves wrappers for `dbg(...)`.
        assert_eq!(
            Value::Option(Some(Box::new(Value::Int(42)))).to_string(),
            ".some(42)"
        );
        // Containers unwrap nested Options for display but keep them for debug.
        let arr = Value::Array(std::sync::Arc::new(vec![
            Value::Option(Some(Box::new(Value::Int(1)))),
            Value::Option(None),
            Value::Int(3),
        ]));
        assert_eq!(arr.to_display_string(), "[1, none, 3]");
        assert_eq!(arr.to_string(), "[.some(1), .none, 3]");
    }

    #[test]
    fn opaque_handle_value() {
        let h = zz_native_rt::alloc("regex", std::sync::Arc::new(1u32));
        let v = Value::Opaque(Box::new(h.clone()));
        assert_eq!(v.type_name(), "regex");
        assert_eq!(v.method_namespace(), Some("regex".to_string()));
        assert_eq!(v.to_string(), format!("<regex #{}>", h.id));
        assert_eq!(v, Value::Opaque(Box::new(h.clone())));
        let other = Value::Opaque(Box::new(zz_native_rt::Handle {
            tag: "uuid".to_string(),
            id: h.id,
        }));
        assert_ne!(v, other);
        assert_ne!(v, Value::Int(1));
        assert!(zz_native_rt::drop_handle(h.id));
    }

    #[test]
    fn method_namespace_owned_no_leak() {
        // Opaque handles dispatch on their tag via an owned String — no
        // Box::leak per distinct tag (issue #649).
        let mut ids = Vec::new();
        for tag in ["regex", "uuid", "http", "sqlz", "net"] {
            let h = zz_native_rt::alloc(tag, std::sync::Arc::new(0u32));
            ids.push(h.id);
            let v = Value::Opaque(Box::new(h));
            assert_eq!(v.method_namespace(), Some(tag.to_string()));
        }
        for id in ids {
            assert!(zz_native_rt::drop_handle(id));
        }

        // Object namespace strips the final dotted segment (issue #649).
        let point = Value::Object(std::sync::Arc::new(ObjectValue {
            name: "shapes.Point".to_string(),
            fields: vec![],
        }));
        assert_eq!(point.method_namespace(), Some("shapes".to_string()));

        let nested = Value::Object(std::sync::Arc::new(ObjectValue {
            name: "a.b.c".to_string(),
            fields: vec![],
        }));
        assert_eq!(nested.method_namespace(), Some("a.b".to_string()));

        // Bare name without a namespace -> None.
        let bare = Value::Object(std::sync::Arc::new(ObjectValue {
            name: "Point".to_string(),
            fields: vec![],
        }));
        assert_eq!(bare.method_namespace(), None);
    }
}

#[cfg(test)]
mod snapshot_tests {
    use super::*;
    use zz_frontend::span::Span as FSpan;

    fn str_body(s: &str) -> Expr {
        Expr::Str {
            value: s.to_string(),
            span: FSpan::new(0, 0),
            node_id: zz_frontend::ast::NodeId::default(),
        }
    }

    fn mk_func(env: &EnvLink, body: &str) -> Value {
        Value::Func(std::rc::Rc::new(FuncValue {
            params: vec![],
            body: str_body(body),
            env: env.clone(),
            chunk: None,
            chunk_defaults: Vec::new(),
            tail_value: true,
        }))
    }

    #[test]
    fn dict_index_first_wins_and_updates_in_place() {
        // Duplicate keys keep every occurrence; reads and writes resolve
        // to the first (the old linear-scan rule).
        let mut d = DictData::from_entries(vec![
            (Value::Int(1), Value::Int(10)),
            (Value::Int(1), Value::Int(20)),
        ]);
        assert_eq!(d.get(&Value::Int(1)), Some(&Value::Int(10)));
        d.insert(Value::Int(1), Value::Int(30));
        assert_eq!(d.len(), 2);
        assert_eq!(d.entries()[0].1, Value::Int(30));
        assert_eq!(d.entries()[1].1, Value::Int(20));
    }

    #[test]
    fn dict_index_grows_and_reads_large_dicts() {
        // 500 string keys: indexed lane, order preserved.
        let mut d = DictData::new();
        for i in 0..500 {
            d.insert(Value::Str(format!("k{i}").into()), Value::Int(i as i64));
        }
        assert_eq!(d.len(), 500);
        let probe = Value::Str("k499".to_string().into());
        assert_eq!(d.get(&probe), Some(&Value::Int(499)));
        assert!(d.get(&Value::Str("missing".to_string().into())).is_none());
        // Insertion order survives indexing.
        assert_eq!(d.entries()[0].0, Value::Str("k0".to_string().into()));
        // Small dicts stay linear (no index allocated).
        let small = DictData::from_entries(vec![(Value::Int(1), Value::Int(2))]);
        assert_eq!(small.get(&Value::Int(1)), Some(&Value::Int(2)));
    }

    #[test]
    fn dict_exotic_keys_keep_linear_semantics() {
        // Floats (and other exotic keys) never enter the index: NaN still
        // never matches, 0.0 still finds its entry.
        let d = DictData::from_entries(vec![
            (Value::Float(0.0), Value::Int(1)),
            (Value::Float(f64::NAN), Value::Int(2)),
        ]);
        assert_eq!(d.get(&Value::Float(0.0)), Some(&Value::Int(1)));
        assert_eq!(d.get(&Value::Float(f64::NAN)), None);
    }

    #[test]
    fn dict_equality_ignores_index_state() {
        // Same pairs built different ways (indexed vs linear) compare equal.
        let mut indexed = DictData::new();
        for i in 0..20 {
            indexed.insert(Value::Int(i), Value::Int(i));
        }
        let linear =
            DictData::from_entries((0..9).map(|i| (Value::Int(i), Value::Int(i))).collect());
        let linear_full =
            DictData::from_entries((0..20).map(|i| (Value::Int(i), Value::Int(i))).collect());
        assert_eq!(indexed, linear_full);
        assert_ne!(indexed, linear);
    }

    #[test]
    fn dict_retain_and_into_entries() {
        let mut d =
            DictData::from_entries((0..20).map(|i| (Value::Int(i), Value::Int(i))).collect());
        d.retain(|(k, _)| matches!(k, Value::Int(i) if i % 2 == 0));
        assert_eq!(d.len(), 10);
        assert_eq!(d.get(&Value::Int(3)), None);
        assert_eq!(d.get(&Value::Int(4)), Some(&Value::Int(4)));
        let v = d.into_entries();
        assert_eq!(v.len(), 10);
        assert_eq!(v[0], (Value::Int(0), Value::Int(0)));
    }

    #[test]
    fn sibling_funcs_survive_snapshot_distinct() {
        // Two module funcs sharing one env (the top-level norm).
        let env = EnvLink::new();
        let snap = {
            let mut m = HashMap::new();
            m.insert("help.first".to_string(), mk_func(&env, "one"));
            m.insert("help.second".to_string(), mk_func(&env, "two"));
            m
        };
        // Simulate flatten output fed through one shared memo.
        let mut seen: HashMap<usize, Value> = HashMap::new();
        let c1 = deep_clone_value(snap["help.first"].clone(), &mut seen);
        let c2 = deep_clone_value(snap["help.second"].clone(), &mut seen);
        let body_str = |v: &Value| match v {
            Value::Func(fv) => format!("{:?}", fv.body),
            other => panic!("not a func: {other:?}"),
        };
        assert!(
            body_str(&c1).contains("one"),
            "c1 lost body: {}",
            body_str(&c1)
        );
        assert!(
            body_str(&c2).contains("two"),
            "c2 lost body: {}",
            body_str(&c2)
        );
    }

    #[test]
    fn weak_upgrade_returns_referent() {
        let arr = Value::Array(std::sync::Arc::new(vec![Value::Int(1), Value::Int(2)]));
        let w = weak(&arr);
        match w {
            Value::Weak(_) => {}
            other => panic!("expected Weak, got {other:?}"),
        }
        let upgraded = upgrade(w).expect("weak should upgrade");
        assert_eq!(upgraded, arr);
    }

    #[test]
    fn weak_display_expired() {
        let arr = Value::Array(std::sync::Arc::new(vec![Value::Int(1)]));
        let w = weak(&arr);
        assert_eq!(w.to_string(), "<weak>");
    }
}
