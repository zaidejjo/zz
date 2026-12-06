//! Scoped variable environments for the interpreter.
//!
//! Scopes form a linked list of [`EnvLink`]s — either owned (`Rc<RefCell>`
//! scopes, single-threaded use) or frozen (`Arc`-shared immutable maps).
//! Snapshots share frozen ancestors by pointer instead of deep-cloning
//! values: freezing is copy-on-write (writers detach), so sharing is
//! exactly as correct as cloning, at O(1) per spawn.

use std::cell::Cell;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::value::Value;
use crate::vm::Chunk;

#[derive(Debug, Default, Clone)]
pub struct Env {
    vars: HashMap<String, Value>,
    parent: Option<EnvLink>,
    /// Mutation counter: bumped on every write (`define`, `assign`,
    /// `absorb_locals`). Snapshot caches key on `(link id, version)` —
    /// any value change invalidates, so frozen copies are never stale.
    /// Per-scope (never global): worker-side writes touch only worker
    /// scopes and can never invalidate the spawner's cache entries.
    version: std::cell::Cell<u64>,
}

/// An immutable scope snapshot, shareable across threads. Created by
/// freezing an owned chain (see [`EnvLink::frozen_scope`]): the map is
/// cloned once, then read freely with no borrow flags and no locks.
/// The parent chain is frozen-only (`Arc`-linked), so a frozen scope is
/// statically `Send + Sync` — the compiler itself proves the
/// cross-thread sharing sound (values cross under the existing
/// `Send for Value` discipline).
#[derive(Debug, Clone, PartialEq)]
pub struct FrozenScope {
    pub(crate) vars: HashMap<String, Value>,
    pub(crate) parent: Option<Arc<FrozenScope>>,
}

impl FrozenScope {
    /// Create a frozen scope from owned data. Used by `snapshot_funcs` and
    /// `deep_clone_value` so snapshotted closures carry `Frozen` (Arc-backed,
    /// Send + Sync) envs instead of `Owned` (Rc-backed, not Send) envs when
    /// crossing thread boundaries.
    #[allow(dead_code)]
    pub(crate) fn new(vars: HashMap<String, Value>, parent: Option<Arc<FrozenScope>>) -> Self {
        Self { vars, parent }
    }

    /// Stable identity for cache keys: the allocation address. Frozen
    /// `Arc`s stay alive while pinned by caches/workers, so reuse-after-
    /// free false hits are impossible (same discipline as the old `Rc`
    /// keys).
    #[allow(dead_code)]
    pub(crate) fn id(env: &Arc<FrozenScope>) -> usize {
        Arc::as_ptr(env) as *const () as usize
    }

    /// Flatten the scope chain root→leaf into a `HashMap`. Leaf values
    /// shadow root values, matching normal scope semantics.
    #[allow(dead_code)]
    pub(crate) fn flatten(&self) -> HashMap<String, Value> {
        let mut chain: Vec<HashMap<String, Value>> = Vec::new();
        chain.push(self.vars.clone());
        let mut cur = self.parent.clone();
        while let Some(parent) = cur {
            chain.push(parent.vars.clone());
            cur = parent.parent.clone();
        }
        let mut flat = HashMap::with_capacity(chain.iter().map(|l| l.len()).sum());
        for mut layer in chain.into_iter().rev() {
            for (k, v) in layer.drain() {
                flat.insert(k, v);
            }
        }
        flat
    }

    /// Read a binding, leaf-first (plain map reads, no borrow flags).
    fn get(&self, name: &str) -> Option<Value> {
        if let Some(v) = self.vars.get(name) {
            Some(v.clone())
        } else {
            self.parent.as_ref().and_then(|p| p.get(name))
        }
    }

    /// Project a binding for the call fast paths ([`Env::bound`]).
    fn bound(&self, name: &str) -> Option<Bound> {
        if let Some(v) = self.vars.get(name) {
            return Some(Bound::of(v));
        }
        self.parent.as_ref().and_then(|p| p.bound(name))
    }
}

/// Pointer equality between two frozen scopes.
#[allow(dead_code)]
pub(crate) fn frozen_ptr_eq(a: &Arc<FrozenScope>, b: &Arc<FrozenScope>) -> bool {
    Arc::ptr_eq(a, b)
}

/// Process-wide environment generation.
///
/// Bumped on every binding create/replace (and on freeze, which *removes*
/// function bindings from the frozen view). The VM memoizes direct-call
/// resolution per op site, and shadowing in ZZ is dynamic (`f := 5` after
/// `func f()` wins), so a memo entry is only valid while this counter is
/// unchanged — one relaxed load per call.
pub(crate) static ENV_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Current generation (see [`ENV_GEN`]).
#[inline]
pub(crate) fn env_gen() -> u64 {
    ENV_GEN.load(std::sync::atomic::Ordering::Relaxed)
}

#[inline]
fn bump_env_gen() {
    ENV_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

/// A binding projected without cloning its value, for callers that only
/// need to dispatch on what a name is bound to.
///
/// [`EnvLink::get`] clones on every hit, which the VM call path pays for
/// with a `FuncValue` (parameters and defaults) per call; [`Env::bound`]
/// reads the same binding in place and hands out only the cheap pieces
/// frame entry actually needs.
#[derive(Debug, Clone)]
pub enum Bound {
    /// A compiled function: its bytecode, its definition environment,
    /// and its declared arity.
    Compiled {
        chunk: Arc<Chunk>,
        env: EnvLink,
        params: usize,
    },
    /// Any other binding (a native, a chunk-less closure, a plain value).
    Other,
}

impl Bound {
    fn of(value: &Value) -> Bound {
        match value.callable_parts() {
            Some((chunk, env, params)) => Bound::Compiled { chunk, env, params },
            None => Bound::Other,
        }
    }
}

/// A scope-chain link: owned (single-threaded, mutable) or frozen
/// (shared, immutable). Same method surface either way; frozen links
/// detach (clone-on-write) when mutation is attempted.
///
/// Owned scopes use `Arc<Mutex<Env>>` so they are `Send` and can safely
/// cross thread boundaries inside `GreenTask`. Frozen scopes are
/// `Arc`-based and already `Send + Sync`.
#[derive(Debug, Clone)]
pub enum EnvLink {
    Owned(Arc<Mutex<Env>>),
    Frozen(Arc<FrozenScope>),
}

impl Env {
    pub fn new() -> Self {
        Env::default()
    }

    /// Freeze this scope into an immutable, `Send + Sync` `EnvLink::Frozen`.
    /// Used by `snapshot_funcs` and `deep_clone_value` so snapshotted
    /// closures carry thread-safe envs when crossing thread boundaries.
    pub(crate) fn freeze(mut self) -> EnvLink {
        let vars = std::mem::take(&mut self.vars);
        let parent = self.parent.take().map(|link| match link {
            EnvLink::Owned(rc) => {
                let env = rc.lock().unwrap();
                Arc::new(FrozenScope::new(env.vars.clone(), None))
            }
            EnvLink::Frozen(f) => Arc::clone(&f),
        });
        EnvLink::Frozen(Arc::new(FrozenScope::new(vars, parent)))
    }

    /// Create a child scope sharing `parent` by reference. Assignments in
    /// the child are visible to the parent and vice versa.
    pub fn with_parent(parent: &EnvLink) -> EnvLink {
        EnvLink::Owned(Arc::new(Mutex::new(Env {
            vars: HashMap::new(),
            parent: Some(parent.clone()),
            version: Cell::new(0),
        })))
    }

    /// Create a child scope whose parent is a frozen scope. Used when
    /// entering a compiled closure whose captured env is `Arc<FrozenScope>`.
    pub fn with_frozen_parent(parent: &Arc<FrozenScope>) -> EnvLink {
        EnvLink::Owned(Arc::new(Mutex::new(Env {
            vars: HashMap::new(),
            parent: Some(EnvLink::Frozen(parent.clone())),
            version: Cell::new(0),
        })))
    }

    /// Current mutation version of this scope (see `version` docs).
    pub fn version(&self) -> u64 {
        self.version.get()
    }

    /// Define a binding in this scope. Phase 0: redefinition shadows.
    /// Bumps the mutation version.
    pub fn define(&mut self, name: &str, value: Value) {
        self.vars.insert(name.to_string(), value);
        self.bump();
        bump_env_gen();
    }

    /// Bump the mutation version (new or replaced binding).
    fn bump(&self) {
        // `Cell`: no borrow flags involved; `&self` suffices.
        self.version.set(self.version.get().wrapping_add(1));
    }

    pub fn get(&self, name: &str) -> Option<Value> {
        if let Some(v) = self.vars.get(name) {
            Some(v.clone())
        } else {
            self.parent.as_ref().and_then(|p| p.get(name))
        }
    }

    /// Look a name up without cloning what it is bound to: [`Bound::Other`]
    /// for a present non-function binding, `None` for an unbound name.
    /// Used by the VM call fast path, where `get`'s clone would copy a
    /// whole `FuncValue` (its parameters and defaults) per call.
    pub fn bound(&self, name: &str) -> Option<Bound> {
        if let Some(v) = self.vars.get(name) {
            return Some(Bound::of(v));
        }
        self.parent.as_ref().and_then(|p| p.bound(name))
    }

    /// Mutable access to a binding in this scope (no parent fallthrough).
    pub fn get_mut(&mut self, name: &str) -> Option<&mut Value> {
        self.vars.get_mut(name)
    }

    /// Direct read from this scope only (no parent walk): for cached
    /// resolutions, where the holder is already known.
    pub fn get_local(&self, name: &str) -> Option<Value> {
        self.vars.get(name).cloned()
    }

    /// Sorted names bound in this scope only (no parent walk): for
    /// spawn keep-cache validation of fresh per-iteration leaves.
    pub fn local_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.vars.keys().cloned().collect();
        names.sort();
        names
    }

    /// Shape fingerprint of one chain link's ancestors: per-scope
    /// `(identity, binding count, mutation version)` from the given scope
    /// upward. Lets caches key on the *parent* chain while the leaf varies
    /// per loop iteration. The version covers value replacement (`assign`
    /// changes no counts but must still invalidate frozen copies).
    pub fn chain_shape_from(env: &EnvLink) -> Vec<(usize, usize, u64)> {
        let mut shape = Vec::new();
        let mut cur: Option<EnvLink> = Some(env.clone());
        while let Some(link) = cur {
            let (key, parent, len, version) = match &link {
                EnvLink::Owned(rc) => {
                    let borrowed = rc.lock().unwrap();
                    (
                        Arc::as_ptr(rc) as *const () as usize,
                        borrowed.parent.clone(),
                        borrowed.vars.len(),
                        borrowed.version(),
                    )
                }
                // Frozen scopes never change: version is fixed at freeze
                // (always 0 — the field exists only for key uniformity).
                EnvLink::Frozen(f) => (
                    Arc::as_ptr(f) as *const () as usize,
                    f.parent.clone().map(EnvLink::Frozen),
                    f.vars.len(),
                    0,
                ),
            };
            shape.push((key, len, version));
            cur = parent;
        }
        shape
    }

    /// Copy all local bindings from `child` into this scope. Used for
    /// or-pattern matching: alternatives are tried in a throwaway child
    /// scope so failed alternatives leave no bindings behind; on success
    /// the winning alternative's bindings are merged here.
    /// Bumps the mutation version when anything was merged.
    pub fn absorb_locals(&mut self, child: &EnvLink) {
        let vars = match child {
            EnvLink::Owned(rc) => rc.lock().unwrap().vars.clone(),
            EnvLink::Frozen(f) => f.vars.clone(),
        };
        if vars.is_empty() {
            return;
        }
        for (k, v) in vars {
            self.vars.insert(k, v);
        }
        self.bump();
    }

    /// The parent scope, if any (used by the VM to leave a scope).
    pub fn parent_rc(&self) -> Option<EnvLink> {
        self.parent.clone()
    }

    /// Assign to a binding, walking up the scope chain. Returns `false` when
    /// the name is not bound anywhere. Bumps the version of the scope that
    /// actually receives the write.
    pub fn assign(&mut self, name: &str, value: Value) -> bool {
        if self.vars.contains_key(name) {
            self.vars.insert(name.to_string(), value);
            self.bump();
            bump_env_gen();
            return true;
        }
        // Recurse through the parent link without holding any borrow
        // across the call; write the (possibly detached) link back so a
        // frozen ancestor's copy-on-write splice persists.
        match self.parent.clone() {
            Some(mut p) => {
                let ok = p.assign(name, value);
                self.parent = Some(p);
                ok
            }
            None => false,
        }
    }

    /// Flatten the scope chain root→leaf into a `HashMap`. Leaf values shadow
    /// root values, matching normal scope semantics.
    pub fn flatten(&self) -> HashMap<String, Value> {
        // Collect the chain leaf→root, then insert root→leaf so leaf values
        // override. Single clone per entry per layer (no intermediate layer
        // copies).
        let mut chain: Vec<HashMap<String, Value>> = Vec::new();
        // NOTE: cannot borrow across the loop (RefCell), so each layer is
        // cloned once here; shadowed entries are simply overwritten below.
        chain.push(self.vars.clone());
        let mut cur = self.parent.clone();
        while let Some(link) = cur {
            let parent_opt = match &link {
                EnvLink::Owned(rc) => {
                    let env = rc.lock().unwrap();
                    chain.push(env.vars.clone());
                    env.parent.clone()
                }
                EnvLink::Frozen(f) => {
                    chain.push(f.vars.clone());
                    f.parent.clone().map(EnvLink::Frozen)
                }
            };
            cur = parent_opt;
        }
        let mut flat = HashMap::with_capacity(chain.iter().map(|l| l.len()).sum());
        // Drain root→leaf: each entry moves exactly once; leaf values
        // overwrite root values via plain insert.
        for mut layer in chain.into_iter().rev() {
            for (k, v) in layer.drain() {
                flat.insert(k, v);
            }
        }
        flat
    }
}

/// Link-level operations shared by owned and frozen scopes (see
/// [`EnvLink`] docs). Reads work identically either way; writes detach
/// frozen links (copy-on-write) so sharing stays sound.
impl Default for EnvLink {
    fn default() -> Self {
        Self::new()
    }
}

impl EnvLink {
    /// Fresh owned root scope.
    pub fn new() -> Self {
        EnvLink::Owned(Arc::new(Mutex::new(Env::new())))
    }

    /// Convert to an `Arc<FrozenScope>` for cross-thread sending.
    /// Owned scopes are cloned and frozen; frozen scopes are cloned as-is.
    pub fn freeze_arc(&self) -> Arc<FrozenScope> {
        match self {
            EnvLink::Owned(rc) => {
                let env = rc.lock().unwrap().clone();
                match env.freeze() {
                    EnvLink::Frozen(f) => f,
                    _ => unreachable!(),
                }
            }
            EnvLink::Frozen(f) => f.clone(),
        }
    }

    /// Stable identity for cache keys: the allocation address. Frozen
    /// `Arc`s stay alive while pinned by caches/workers, so reuse-after-
    /// free false hits are impossible (same discipline as the old `Rc`
    /// keys).
    pub fn id(&self) -> usize {
        match self {
            EnvLink::Owned(rc) => Arc::as_ptr(rc) as *const () as usize,
            EnvLink::Frozen(f) => Arc::as_ptr(f) as *const () as usize,
        }
    }

    /// Pointer equality between links.
    pub fn ptr_eq(a: &EnvLink, b: &EnvLink) -> bool {
        match (a, b) {
            (EnvLink::Owned(x), EnvLink::Owned(y)) => Arc::ptr_eq(x, y),
            (EnvLink::Frozen(x), EnvLink::Frozen(y)) => Arc::ptr_eq(x, y),
            _ => false,
        }
    }

    pub fn is_frozen(&self) -> bool {
        matches!(self, EnvLink::Frozen(_))
    }

    /// Read a binding, leaf-first (owned borrows, frozen reads direct).
    pub fn get(&self, name: &str) -> Option<Value> {
        match self {
            EnvLink::Owned(rc) => rc.lock().unwrap().get(name),
            EnvLink::Frozen(f) => f.get(name),
        }
    }

    /// Project a binding without cloning it (see [`Env::bound`]).
    pub fn bound(&self, name: &str) -> Option<Bound> {
        match self {
            EnvLink::Owned(rc) => rc.lock().unwrap().bound(name),
            EnvLink::Frozen(f) => f.bound(name),
        }
    }

    /// Read from this scope only (no parent walk).
    pub fn get_local(&self, name: &str) -> Option<Value> {
        match self {
            EnvLink::Owned(rc) => rc.lock().unwrap().get_local(name),
            EnvLink::Frozen(f) => f.vars.get(name).cloned(),
        }
    }

    /// Sorted names bound in this scope only (no parent walk).
    pub fn local_names(&self) -> Vec<String> {
        let mut names: Vec<String> = match self {
            EnvLink::Owned(rc) => rc.lock().unwrap().vars.keys().cloned().collect(),
            EnvLink::Frozen(f) => f.vars.keys().cloned().collect(),
        };
        names.sort();
        names
    }

    /// Reset for shell-pool reuse: clear bindings (retain table
    /// capacity), drop the parent link, bump the version (pooled shells
    /// reuse addresses — the version change defeats any stale shape-key
    /// match). Only meaningful on owned links; frozen links detach first
    /// (defense only — pooled shells are always owned by construction).
    pub fn reset_shell(&mut self) {
        if self.is_frozen() {
            *self = self.detached_owned();
        }
        match self {
            EnvLink::Owned(rc) => {
                let mut borrowed = rc.lock().unwrap();
                borrowed.vars.clear();
                borrowed.parent = None;
                borrowed.bump();
            }
            EnvLink::Frozen(_) => unreachable!("reset_shell detaches frozen links first"),
        }
    }

    /// This scope's binding count (for shape keys).
    pub fn len(&self) -> usize {
        match self {
            EnvLink::Owned(rc) => rc.lock().unwrap().vars.len(),
            EnvLink::Frozen(f) => f.vars.len(),
        }
    }

    /// Whether this scope binds nothing.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Parent link, if any.
    pub fn parent_link(&self) -> Option<EnvLink> {
        match self {
            EnvLink::Owned(rc) => rc.lock().unwrap().parent.clone(),
            EnvLink::Frozen(f) => f.parent.clone().map(EnvLink::Frozen),
        }
    }

    /// Replace the parent link (used when assembling worker chains:
    /// fresh owned leaf + frozen shared parent). Detaches frozen links
    /// first so the write always lands in private storage.
    pub fn set_parent(&mut self, parent: Option<EnvLink>) {
        if self.is_frozen() {
            *self = self.detached_owned();
        }
        match self {
            EnvLink::Owned(rc) => rc.lock().unwrap().parent = parent,
            EnvLink::Frozen(_) => unreachable!("set_parent detaches frozen links first"),
        }
    }

    /// Define a binding in this scope. On a frozen link this detaches
    /// first (clone-on-write): the link becomes an owned scope carrying
    /// a copy of the frozen map, then defines normally. Spawner chains
    /// never contain frozen links, so this path runs only for worker
    /// chains sharing frozen ancestors.
    pub fn define(&mut self, name: &str, value: Value) {
        if self.is_frozen() {
            *self = self.detached_owned();
        }
        match self {
            EnvLink::Owned(rc) => rc.lock().unwrap().define(name, value),
            EnvLink::Frozen(_) => unreachable!("define detaches frozen links first"),
        }
    }

    /// Mutable access to a binding in this scope (no parent fallthrough).
    /// Detaches frozen links first (see `define`). No callers in the hot
    /// path; kept for API completeness.
    /// Mutable access to a binding in this scope (no parent fallthrough).
    /// Detaches frozen links first (see `define`). No callers in the hot
    /// path; kept for API completeness.
    pub fn get_mut(&mut self, name: &str) -> Option<Value> {
        if self.is_frozen() {
            *self = self.detached_owned();
        }
        match self {
            EnvLink::Owned(rc) => rc.lock().unwrap().get_mut(name).cloned(),
            EnvLink::Frozen(_) => unreachable!("get_mut detaches frozen links first"),
        }
    }

    /// Assign to a binding, leaf-first. Frozen holders detach (a private
    /// owned copy is spliced at the same position), so a worker assigning
    /// to a shared ancestor never disturbs the spawner or sibling
    /// workers. Returns `false` when unbound anywhere.
    ///
    /// Implemented as a rebuilding recursion: each level returns its
    /// (possibly detached) replacement link, and owned levels splice it
    /// back into their parent slot — so a detach deep in a frozen chain
    /// propagates all the way to the caller's link.
    pub fn assign(&mut self, name: &str, value: Value) -> bool {
        let (ok, replacement) = Self::assign_rec(self, name, value);
        if ok {
            *self = replacement;
        }
        ok
    }

    /// Rebuilding assign recursion (see [`EnvLink::assign`]).
    fn assign_rec(link: &EnvLink, name: &str, value: Value) -> (bool, EnvLink) {
        match link {
            EnvLink::Owned(rc) => {
                if rc.lock().unwrap().vars.contains_key(name) {
                    rc.lock().unwrap().define(name, value);
                    (true, link.clone())
                } else {
                    let parent = rc.lock().unwrap().parent.clone();
                    match parent {
                        Some(p) => {
                            let (ok, np) = Self::assign_rec(&p, name, value);
                            if ok {
                                rc.lock().unwrap().parent = Some(np);
                            }
                            (ok, link.clone())
                        }
                        None => (false, link.clone()),
                    }
                }
            }
            EnvLink::Frozen(f) => {
                if f.vars.contains_key(name) {
                    // Detach: private owned copy carrying the write,
                    // spliced in by the caller.
                    let mut owned = Env {
                        vars: f.vars.clone(),
                        parent: f.parent.clone().map(EnvLink::Frozen),
                        version: Cell::new(0),
                    };
                    owned.define(name, value);
                    (true, EnvLink::Owned(Arc::new(Mutex::new(owned))))
                } else {
                    match &f.parent {
                        Some(fp) => {
                            let wrapped = EnvLink::Frozen(Arc::clone(fp));
                            let (ok, np) = Self::assign_rec(&wrapped, name, value);
                            if ok {
                                // Preserve this frozen link's vars: detach
                                // it into an owned copy whose parent is the
                                // replacement, so intermediate frozen vars
                                // are not dropped.
                                let owned = Env {
                                    vars: f.vars.clone(),
                                    parent: Some(np),
                                    version: Cell::new(0),
                                };
                                (true, EnvLink::Owned(Arc::new(Mutex::new(owned))))
                            } else {
                                (false, link.clone())
                            }
                        }
                        None => (false, link.clone()),
                    }
                }
            }
        }
    }

    /// The link owning `name` (leaf-first), if bound anywhere. Identity
    /// anchor for move-fusion visibility guards: a callee whose captured
    /// chain contains this link can observe the take transient, so the
    /// fused path must not run for it.
    pub fn owner_link(&self, name: &str) -> Option<EnvLink> {
        match self {
            EnvLink::Owned(rc) => {
                if rc.lock().unwrap().vars.contains_key(name) {
                    return Some(self.clone());
                }
                rc.lock().unwrap().parent.clone()?.owner_link(name)
            }
            EnvLink::Frozen(f) => {
                if f.vars.contains_key(name) {
                    return Some(self.clone());
                }
                f.parent.clone().map(EnvLink::Frozen)?.owner_link(name)
            }
        }
    }

    /// Move a binding's value out, leaving `Unit` behind — the take half
    /// of fused move ops. Walks like [`EnvLink::assign`] (same owning
    /// scope, same frozen-detach discipline), but moves instead of
    /// cloning: no per-take deep copy. Returns `None` when unbound.
    pub fn take(&mut self, name: &str) -> Option<Value> {
        let (val, replacement) = Self::take_rec(self, name);
        if val.is_some() {
            *self = replacement;
        }
        val
    }

    /// Take recursion (see [`EnvLink::take`]).
    fn take_rec(link: &EnvLink, name: &str) -> (Option<Value>, EnvLink) {
        match link {
            EnvLink::Owned(rc) => {
                if rc.lock().unwrap().vars.contains_key(name) {
                    let v = {
                        let mut b = rc.lock().unwrap();
                        let slot = b.vars.get_mut(name).unwrap();
                        let v = std::mem::replace(slot, Value::Unit);
                        b.bump();
                        v
                    };
                    (Some(v), link.clone())
                } else {
                    let parent = rc.lock().unwrap().parent.clone();
                    match parent {
                        Some(p) => {
                            let (val, np) = Self::take_rec(&p, name);
                            if val.is_some() {
                                rc.lock().unwrap().parent = Some(np);
                            }
                            (val, link.clone())
                        }
                        None => (None, link.clone()),
                    }
                }
            }
            EnvLink::Frozen(f) => {
                if f.vars.contains_key(name) {
                    // Detach (see `assign_rec`): the owned copy carries
                    // the `Unit` left behind, spliced in by the caller.
                    let mut owned = Env {
                        vars: f.vars.clone(),
                        parent: f.parent.clone().map(EnvLink::Frozen),
                        version: std::cell::Cell::new(0),
                    };
                    let v = {
                        let slot = owned.vars.get_mut(name).unwrap();
                        std::mem::replace(slot, Value::Unit)
                    };
                    owned.bump();
                    (Some(v), EnvLink::Owned(Arc::new(Mutex::new(owned))))
                } else {
                    match &f.parent {
                        Some(fp) => {
                            let wrapped = EnvLink::Frozen(Arc::clone(fp));
                            let (val, np) = Self::take_rec(&wrapped, name);
                            if val.is_some() {
                                // Preserve this frozen link's vars: detach
                                // it into an owned copy whose parent is the
                                // replacement, so intermediate frozen vars
                                // are not dropped.
                                let owned = Env {
                                    vars: f.vars.clone(),
                                    parent: Some(np),
                                    version: std::cell::Cell::new(0),
                                };
                                (val, EnvLink::Owned(Arc::new(Mutex::new(owned))))
                            } else {
                                (val, link.clone())
                            }
                        }
                        None => (None, link.clone()),
                    }
                }
            }
        }
    }

    /// Assign, but only when the name is already bound (no define
    /// fallback): the restore half of fused move ops. Consumes `value`
    /// on success; returns it on miss so the caller loses nothing.
    /// The miss is unreachable for restores (the take proved the
    /// binding, and nothing unbinds mid-statement), but the signature
    /// keeps the impossible path honest instead of cloning defensively.
    pub fn try_assign(&mut self, name: &str, value: Value) -> Result<(), Value> {
        let (res, replacement) = Self::try_assign_rec(self, name, value);
        if res.is_ok() {
            *self = replacement;
        }
        res
    }

    /// Restore recursion (see [`EnvLink::try_assign`]).
    fn try_assign_rec(link: &EnvLink, name: &str, value: Value) -> (Result<(), Value>, EnvLink) {
        match link {
            EnvLink::Owned(rc) => {
                if rc.lock().unwrap().vars.contains_key(name) {
                    rc.lock().unwrap().define(name, value);
                    (Ok(()), link.clone())
                } else {
                    let parent = rc.lock().unwrap().parent.clone();
                    match parent {
                        Some(p) => {
                            let (res, np) = Self::try_assign_rec(&p, name, value);
                            if res.is_ok() {
                                rc.lock().unwrap().parent = Some(np);
                            }
                            (res, link.clone())
                        }
                        None => (Err(value), link.clone()),
                    }
                }
            }
            EnvLink::Frozen(f) => {
                if f.vars.contains_key(name) {
                    let mut owned = Env {
                        vars: f.vars.clone(),
                        parent: f.parent.clone().map(EnvLink::Frozen),
                        version: Cell::new(0),
                    };
                    owned.define(name, value);
                    (Ok(()), EnvLink::Owned(Arc::new(Mutex::new(owned))))
                } else {
                    match &f.parent {
                        Some(fp) => {
                            let wrapped = EnvLink::Frozen(Arc::clone(fp));
                            let (res, np) = Self::try_assign_rec(&wrapped, name, value);
                            if res.is_ok() {
                                // Preserve this frozen link's vars: detach
                                // it into an owned copy whose parent is the
                                // replacement, so intermediate frozen vars
                                // are not dropped.
                                let owned = Env {
                                    vars: f.vars.clone(),
                                    parent: Some(np),
                                    version: Cell::new(0),
                                };
                                (res, EnvLink::Owned(Arc::new(Mutex::new(owned))))
                            } else {
                                (res, link.clone())
                            }
                        }
                        None => (Err(value), link.clone()),
                    }
                }
            }
        }
    }

    /// Merge a child's locals into this scope (or-pattern bindings).
    /// Detaches frozen links first (see `define`).
    pub fn absorb_locals(&mut self, child: &EnvLink) {
        if self.is_frozen() {
            *self = self.detached_owned();
        }
        match (self, child) {
            (EnvLink::Owned(rc), EnvLink::Owned(crc)) => {
                let vars = crc.lock().unwrap().vars.clone();
                if !vars.is_empty() {
                    let mut this = rc.lock().unwrap();
                    for (k, v) in vars {
                        this.vars.insert(k, v);
                    }
                    this.bump();
                }
            }
            (EnvLink::Owned(rc), EnvLink::Frozen(f)) => {
                let mut this = rc.lock().unwrap();
                if !f.vars.is_empty() {
                    for (k, v) in f.vars.iter() {
                        this.define(k, v.clone());
                    }
                }
            }
            (EnvLink::Frozen(_), _) => unreachable!("absorb_locals detaches first"),
        }
    }

    /// Clone this scope's map into a fresh owned link with the same
    /// parent (copy-on-write detach). Values are shared by `Clone`
    /// (same as snapshot clones — `Value: Clone` is the transfer
    /// discipline everywhere).
    fn detached_owned(&self) -> EnvLink {
        let (vars, parent) = match self {
            EnvLink::Owned(rc) => {
                let borrowed = rc.lock().unwrap();
                (borrowed.vars.clone(), borrowed.parent.clone())
            }
            EnvLink::Frozen(f) => (f.vars.clone(), f.parent.clone().map(EnvLink::Frozen)),
        };
        EnvLink::Owned(Arc::new(Mutex::new(Env {
            vars,
            parent,
            version: Cell::new(0),
        })))
    }

    /// Freeze an owned chain into a shared-frozen root: every owned scope
    /// becomes an immutable `Arc` map; already-frozen links are reused by
    /// pointer (no re-clone). The spawner's chain is untouched — the
    /// frozen copy is independent, so later spawner writes can never
    /// disturb workers holding it (point-in-time semantics, exactly like
    /// the old deep-clone snapshots).
    ///
    /// `Func` bindings are OMITTED, not shared (#398): a frozen `Func`
    /// carries its spawner-owned capture env (`Rc<RefCell>`), and workers
    /// resolve globals env-first — so every worker would execute the SAME
    /// function value on the SAME live env, racing the spawner and each
    /// other on one borrow flag (panics + hangs with 2+ workers calling
    /// one global). Workers resolve table-covered functions through their
    /// per-spawn detached table copies instead; a name the table lacks
    /// fails loudly as undefined rather than aliasing live state.
    /// Non-function values are plain data (or thread-safe handles) and
    /// stay shared: reachable containers ride the per-spawn leaf as
    /// private deep clones, so frozen ones are unreachable in practice.
    pub fn frozen_scope(link: &EnvLink) -> Arc<FrozenScope> {
        match link {
            EnvLink::Frozen(f) => Arc::clone(f),
            EnvLink::Owned(rc) => {
                let (vars, parent) = {
                    let borrowed = rc.lock().unwrap();
                    (borrowed.vars.clone(), borrowed.parent.clone())
                };
                let vars: HashMap<String, Value> = vars
                    .into_iter()
                    .filter(|(_, v)| !matches!(v, Value::Func(_)))
                    .collect();
                Arc::new(FrozenScope {
                    vars,
                    parent: parent.as_ref().map(Self::frozen_scope),
                })
            }
        }
    }

    /// [`frozen_scope`](Self::frozen_scope) as a link (for chain slots).
    pub fn frozen_view(link: &EnvLink) -> EnvLink {
        // Freezing drops `Value::Func` bindings, so a memoized direct call
        // must not survive it.
        bump_env_gen();
        EnvLink::Frozen(Self::frozen_scope(link))
    }

    /// Flatten the chain root→leaf (both link kinds).
    pub fn flatten(&self) -> HashMap<String, Value> {
        match self {
            EnvLink::Owned(rc) => rc.lock().unwrap().flatten(),
            EnvLink::Frozen(f) => {
                let mut chain: Vec<HashMap<String, Value>> = Vec::new();
                chain.push(f.vars.clone());
                let mut cur: Option<EnvLink> = f.parent.clone().map(EnvLink::Frozen);
                while let Some(link) = cur {
                    match &link {
                        EnvLink::Owned(rc) => {
                            let env = rc.lock().unwrap();
                            chain.push(env.vars.clone());
                            cur = env.parent.clone();
                        }
                        EnvLink::Frozen(ff) => {
                            chain.push(ff.vars.clone());
                            cur = ff.parent.clone().map(EnvLink::Frozen);
                        }
                    }
                }
                let mut flat = HashMap::with_capacity(chain.iter().map(|l| l.len()).sum());
                for mut layer in chain.into_iter().rev() {
                    for (k, v) in layer.drain() {
                        flat.insert(k, v);
                    }
                }
                flat
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_lookup_falls_through() {
        let mut outer = EnvLink::new();
        outer.define("a", Value::Int(1));
        let mut inner = Env::with_parent(&outer);
        inner.define("b", Value::Int(2));
        assert_eq!(inner.get("a"), Some(Value::Int(1)));
        assert_eq!(inner.get("b"), Some(Value::Int(2)));
        // Parent doesn't see child bindings.
        assert_eq!(outer.get("b"), None);
    }

    #[test]
    fn assignment_propagates_to_parent() {
        let mut outer = EnvLink::new();
        outer.define("a", Value::Int(1));
        let mut inner = Env::with_parent(&outer);
        assert!(inner.assign("a", Value::Int(99)));
        assert_eq!(outer.get("a"), Some(Value::Int(99)));
    }

    #[test]
    fn flatten_collects_root_to_leaf() {
        let mut root = EnvLink::new();
        root.define("a", Value::Int(1));
        root.define("b", Value::Int(10));
        let mut mid = Env::with_parent(&root);
        mid.define("b", Value::Int(2));
        mid.define("c", Value::Int(3));
        let mut leaf = Env::with_parent(&mid);
        leaf.define("c", Value::Int(30));
        leaf.define("d", Value::Int(4));
        let flat = leaf.flatten();
        assert_eq!(flat.get("a"), Some(&Value::Int(1))); // root only
        assert_eq!(flat.get("b"), Some(&Value::Int(2))); // mid shadows root
        assert_eq!(flat.get("c"), Some(&Value::Int(30))); // leaf shadows mid
        assert_eq!(flat.get("d"), Some(&Value::Int(4))); // leaf only
    }

    #[test]
    fn flatten_empty_env() {
        let env = Env::new();
        assert!(env.flatten().is_empty());
    }

    #[test]
    fn frozen_view_shares_reads() {
        let mut root = EnvLink::new();
        root.define("a", Value::Int(1));
        let frozen = EnvLink::frozen_view(&root);
        assert!(frozen.is_frozen());
        // Original keeps working; frozen sees the point-in-time state.
        root.define("b", Value::Int(2));
        assert_eq!(frozen.get("a"), Some(Value::Int(1)));
        assert_eq!(frozen.get("b"), None);
        assert_eq!(root.get("b"), Some(Value::Int(2)));
    }

    #[test]
    fn frozen_assign_detaches() {
        let mut root = EnvLink::new();
        root.define("a", Value::Int(1));
        let mut frozen = EnvLink::frozen_view(&root);
        // Writing through a frozen link detaches: the frozen view's
        // siblings (and the spawner) never observe it.
        assert!(frozen.assign("a", Value::Int(99)));
        assert_eq!(frozen.get("a"), Some(Value::Int(99)));
        assert_eq!(root.get("a"), Some(Value::Int(1)));
        // And the spawner assigning later doesn't disturb the worker.
        root.assign("a", Value::Int(7));
        assert_eq!(frozen.get("a"), Some(Value::Int(99)));
        assert_eq!(root.get("a"), Some(Value::Int(7)));
    }

    #[test]
    fn frozen_assign_preserves_intermediate_frozen_vars() {
        // Chain: leaf (Owned) -> mid (Frozen, {a: 1}) -> root (Frozen, {x: 10}).
        // Assigning to `x` (in root) through `leaf` must not drop `mid`'s
        // var `a` — the intermediate frozen link must be preserved.
        let mut root = EnvLink::new();
        root.define("x", Value::Int(10));
        let mut mid = Env::with_frozen_parent(&root.freeze_arc());
        mid.define("a", Value::Int(1));
        let mid_frozen = EnvLink::frozen_view(&mid);
        let mut leaf = Env::with_parent(&mid_frozen);
        leaf.define("leaf_only", Value::Int(2));

        // Assign to `x` (in root) through `leaf`.
        assert!(leaf.assign("x", Value::Int(99)));

        // `x` was updated.
        assert_eq!(leaf.get("x"), Some(Value::Int(99)));
        // Intermediate frozen var `a` must still be accessible.
        assert_eq!(leaf.get("a"), Some(Value::Int(1)));
        // Leaf-only var still present.
        assert_eq!(leaf.get("leaf_only"), Some(Value::Int(2)));
    }

    #[test]
    fn frozen_view_reuses_frozen_links() {
        let mut root = EnvLink::new();
        root.define("a", Value::Int(1));
        let frozen = EnvLink::frozen_view(&root);
        // Re-freezing an already-frozen link reuses the pointer (no
        // re-clone): identity is preserved.
        let again = EnvLink::frozen_view(&frozen);
        assert!(EnvLink::ptr_eq(&frozen, &again));
    }

    #[test]
    fn frozen_links_are_sync() {
        // Compile-time proof of the thread-safety claim: frozen scopes
        // (the only scope data that crosses threads) are Send + Sync.
        // Owned links stay thread-local — sharing them would be a
        // compile error, which is exactly the guarantee we want.
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<FrozenScope>();
    }
}
