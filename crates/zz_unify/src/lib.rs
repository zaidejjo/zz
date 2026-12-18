//! Type unification (HM-lite).
//!
//! Inference variables form a union-find structure: each `Var(id)` maps to
//! its resolved type, which may itself contain vars. `resolve` follows the
//! chain; `unify` binds vars and reports the offending pair on conflict.
//! An occurs check prevents infinite types (`let f = |x| f(x)` style).
//!
//! Every variable also records *where it came from* ([`VarOrigin`]), so an
//! unresolved variable can be reported at the expression that introduced it
//! instead of being silently dropped. Speculative checks (method probing,
//! union member trials, candidate ranking) bracket themselves with
//! [`Unifier::snapshot`] / [`Unifier::rollback`], which restores bindings,
//! variable ids, and origins exactly.

use std::collections::HashMap;

use zz_span_ast::span::Span;
use zz_types::Type;

/// Where an inference variable came from: the source span that introduced it
/// and a short static reason (`"closure param"`, `"generic T"`, `"empty []"`,
/// …). Reasons are static so allocating a variable stays allocation-free.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VarOrigin {
    pub span: Span,
    pub reason: &'static str,
}

/// A point in unification history that [`Unifier::rollback`] can return to.
///
/// Snapshots are LIFO: roll back the most recent one first (nesting is
/// allowed as long as it is unwound in order).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    mark: usize,
    next_var: u32,
}

#[derive(Debug, Default, Clone)]
pub struct Unifier {
    vars: HashMap<u32, Type>,
    /// Union-by-rank: tree depth heuristic, only meaningful for bound vars.
    /// Keeps the resolve chain shallow so path compression + rank give O(α(n)).
    rank: HashMap<u32, u32>,
    /// Origin of every allocated variable, keyed by id.
    origins: HashMap<u32, VarOrigin>,
    next_var: u32,
    /// Bindings recorded while at least one snapshot is live, so a rollback
    /// can undo them. Cleared as soon as the last snapshot is committed.
    journal: Vec<(u32, Option<Type>)>,
    /// Journal length at each live snapshot, innermost last.
    snapshot_marks: Vec<usize>,
}

/// A unification error between two types, with optional source spans for each
/// side so diagnostics can render secondary labels (e.g. "expected `int`
/// because of this annotation here").
#[derive(Debug, Clone, PartialEq)]
pub struct UnifyError {
    pub left: String,
    pub right: String,
    pub message: String,
    /// Optional description of what the expected type is for — parameter
    /// name, field name, return type, etc. When set, diagnostics render
    /// "expected `{right}` for `{context}`, found `{left}`" instead of the
    /// generic "expected `{right}`, found `{left}`".
    pub context: Option<String>,
    /// Span where the expected (left) type was declared/inferred, if known.
    pub left_span: Option<Span>,
    /// Span where the found (right) type was declared/inferred, if known.
    pub right_span: Option<Span>,
    /// The actual left `Type` (resolved) for structural diffing in diagnostics.
    pub left_ty: Box<Type>,
    /// The actual right `Type` (resolved) for structural diffing in diagnostics.
    pub right_ty: Box<Type>,
}

impl Unifier {
    pub fn new() -> Self {
        Unifier::default()
    }

    /// Allocate a fresh inference variable with a recorded origin.
    ///
    /// Call this (not [`Unifier::fresh_var`]) wherever the span is known: an
    /// unresolved variable then produces a diagnostic at the expression that
    /// introduced it rather than vanishing.
    pub fn fresh_var_at(&mut self, span: Span, reason: &'static str) -> Type {
        let id = self.next_var;
        self.next_var += 1;
        self.origins.insert(id, VarOrigin { span, reason });
        Type::Var(id)
    }

    /// Allocate a fresh inference variable with no known origin.
    ///
    /// Kept as the default entry point so call sites can be migrated to
    /// [`Unifier::fresh_var_at`] one category at a time.
    pub fn fresh_var(&mut self) -> Type {
        self.fresh_var_at(Span::new(0, 0), "inference")
    }

    /// Origin recorded when the variable was allocated, if it carries one.
    pub fn origin_of(&self, id: u32) -> Option<&VarOrigin> {
        self.origins.get(&id)
    }

    /// Mark the current unification state so it can be rolled back.
    ///
    /// While any snapshot is live, bindings are journalled; when the last one
    /// is committed the journal is dropped, so non-speculative checking pays
    /// nothing beyond one `Vec::push` per binding.
    pub fn snapshot(&mut self) -> Snapshot {
        let snap = Snapshot {
            mark: self.journal.len(),
            next_var: self.next_var,
        };
        self.snapshot_marks.push(snap.mark);
        snap
    }

    /// Undo every binding made since `snap` and free the variables allocated
    /// after it, restoring the exact state at snapshot time.
    pub fn rollback(&mut self, snap: Snapshot) {
        if let Some(pos) = self.snapshot_marks.iter().rposition(|&m| m == snap.mark) {
            self.snapshot_marks.truncate(pos);
        }
        self.undo_to(snap.mark);
        // Variables allocated after the snapshot are free again; drop their
        // origins so a reused id never inherits a stale span.
        if self.next_var > snap.next_var {
            self.origins.retain(|id, _| *id < snap.next_var);
        }
        self.next_var = snap.next_var;
        if self.snapshot_marks.is_empty() {
            self.journal.clear();
        }
    }

    /// Keep the bindings made since `snap` and stop recording them.
    pub fn commit(&mut self, snap: Snapshot) {
        if let Some(pos) = self.snapshot_marks.iter().rposition(|&m| m == snap.mark) {
            self.snapshot_marks.truncate(pos);
        }
        if self.snapshot_marks.is_empty() {
            self.journal.clear();
        }
    }

    /// Ids of every variable in `t` that is still unbound after resolution.
    ///
    /// Deduplicated and in ascending order so diagnostics are stable.
    pub fn unresolved_ids(&self, t: &Type) -> Vec<u32> {
        let mut out = Vec::new();
        self.collect_unresolved(t, &mut out);
        out.sort_unstable();
        out.dedup();
        out
    }

    /// Print all inference variables (id, origin span/reason, resolved value)
    /// for `--explain-inference` debugging. Called after all bodies are checked.
    pub fn dump_inference(&mut self) {
        let mut ids: Vec<u32> = self.vars.keys().copied().collect();
        ids.sort_unstable();
        for id in ids {
            let origin = self.origins.get(&id).cloned();
            let resolved = self.resolve(&Type::Var(id));
            eprintln!(
                "  var #{}: origin={:?} resolved={}",
                id,
                origin.map(|o| format!("{}@{:?}", o.reason, o.span)),
                resolved
            );
        }
        if !self.snapshot_marks.is_empty() {
            eprintln!("  (live snapshot marks: {:?})", self.snapshot_marks);
        }
    }

    fn collect_unresolved(&self, t: &Type, out: &mut Vec<u32>) {
        match t {
            Type::Var(id) => match self.vars.get(id) {
                Some(inner) => self.collect_unresolved(inner, out),
                None => out.push(*id),
            },
            Type::Tuple(ts) | Type::Union(ts) => {
                for x in ts {
                    self.collect_unresolved(x, out);
                }
            }
            Type::Option(x) | Type::Array(x) | Type::Range(x) => self.collect_unresolved(x, out),
            Type::Result(a, b) | Type::Dict(a, b) => {
                self.collect_unresolved(a, out);
                self.collect_unresolved(b, out);
            }
            Type::Func(params, ret) => {
                for p in params {
                    self.collect_unresolved(p, out);
                }
                self.collect_unresolved(ret, out);
            }
            Type::Ptr { inner, .. } => self.collect_unresolved(inner, out),
            Type::Struct(_, args) | Type::Enum(_, args) => {
                for a in args {
                    self.collect_unresolved(a, out);
                }
            }
            _ => {}
        }
    }

    /// Directly bind a variable to a type (no occurs check — use when the
    /// type cannot contain the variable). Uses union-by-rank when `ty`
    /// resolves to a var root, keeping trees shallow.
    pub fn bind(&mut self, id: u32, ty: Type) {
        let root_ty = self.resolve(&ty);
        if let Type::Var(root_id) = &root_ty {
            if *root_id == id {
                return; // binding a var to itself is a no-op
            }
            let id_rank = self.rank.get(&id).copied().unwrap_or(0);
            let root_rank = self.rank.get(root_id).copied().unwrap_or(0);
            let (under, over) = if id_rank < root_rank {
                (id, *root_id)
            } else {
                (*root_id, id)
            };
            if id_rank == root_rank {
                self.rank.insert(over, id_rank + 1);
            }
            if self.snapshot_marks.is_empty() {
                self.vars.insert(under, root_ty);
            } else {
                self.journal.push((under, self.vars.get(&under).cloned()));
                self.vars.insert(under, root_ty);
            }
        } else {
            if self.snapshot_marks.is_empty() {
                self.vars.insert(id, root_ty);
            } else {
                self.journal.push((id, self.vars.get(&id).cloned()));
                self.vars.insert(id, root_ty);
            }
        }
    }

    /// Ensure `next_var` is at least `min`, so fresh-var ids never collide
    /// with variables imported from already-checked modules. Replaces the
    /// removed `reserve_vars_above`.
    pub fn ensure_next_var_at_least(&mut self, min: u32) {
        if self.next_var < min {
            self.next_var = min;
        }
    }

    /// Bind a type (which must resolve to a variable) to another type.
    pub fn bind_var(&mut self, t: &Type, ty: Type) {
        if let Type::Var(id) = self.resolve(t) {
            self.bind(id, ty);
        }
    }

    /// Check whether a variable is still unresolved (not bound in vars).
    pub fn is_unresolved(&self, id: u32) -> bool {
        !self.vars.contains_key(&id)
    }

    /// Bind a variable to `default` only if it is still unresolved.
    pub fn bind_if_unresolved(&mut self, id: u32, default: Type) -> bool {
        match self.vars.entry(id) {
            std::collections::hash_map::Entry::Occupied(_) => false,
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert(default);
                true
            }
        }
    }

    /// Follow variable chains to a concrete (or outermost var) type,
    /// compressing the path so future resolves are O(α(n)).
    pub fn resolve(&mut self, t: &Type) -> Type {
        // Phase 1: walk the chain collecting var ids (shared borrows only).
        let mut path: Vec<u32> = Vec::new();
        let mut cur = t.clone();
        loop {
            let next = match &cur {
                Type::Var(id) => self.vars.get(id).map(|inner| (*id, inner.clone())),
                _ => None,
            };
            match next {
                Some((id, inner)) => {
                    path.push(id);
                    cur = inner;
                }
                None => break,
            }
        }
        // Phase 2: compress — point every var on the path directly at the root.
        // Skip when a snapshot is live so rollback stays exact (journaled
        // bindings are the only ones undo_to can revert).
        if !path.is_empty() && self.snapshot_marks.is_empty() {
            for id in path {
                self.vars.insert(id, cur.clone());
            }
        }
        cur
    }

    /// Deep-resolve all type variables in `t` recursively.
    pub fn resolve_deep(&self, t: &Type) -> Type {
        match t {
            Type::Var(id) => match self.vars.get(id) {
                Some(inner) => self.resolve_deep(inner),
                None => t.clone(),
            },
            Type::Tuple(ts) => Type::Tuple(ts.iter().map(|x| self.resolve_deep(x)).collect()),
            Type::Option(x) => Type::Option(Box::new(self.resolve_deep(x))),
            Type::Result(a, b) => Type::Result(
                Box::new(self.resolve_deep(a)),
                Box::new(self.resolve_deep(b)),
            ),
            Type::Func(params, ret) => Type::Func(
                params.iter().map(|x| self.resolve_deep(x)).collect(),
                Box::new(self.resolve_deep(ret)),
            ),
            Type::Array(x) => Type::Array(Box::new(self.resolve_deep(x))),
            Type::Dict(k, v) => Type::Dict(
                Box::new(self.resolve_deep(k)),
                Box::new(self.resolve_deep(v)),
            ),
            Type::Union(ts) => Type::Union(ts.iter().map(|x| self.resolve_deep(x)).collect()),
            Type::Struct(name, args) => Type::Struct(
                name.clone(),
                args.iter().map(|x| self.resolve_deep(x)).collect(),
            ),
            Type::Enum(name, args) => Type::Enum(
                name.clone(),
                args.iter().map(|x| self.resolve_deep(x)).collect(),
            ),
            Type::Range(t) => Type::Range(Box::new(self.resolve_deep(t))),
            Type::Opaque(name) => Type::Opaque(name.clone()),
            Type::Bytes => Type::Bytes,
            Type::Json => Type::Json,
            Type::Db => Type::Db,
            Type::HttpServer => Type::HttpServer,
            Type::TcpStream => Type::TcpStream,
            Type::TcpListener => Type::TcpListener,
            Type::Response => Type::Response,
            Type::HttpRequest => Type::HttpRequest,
            Type::Chan => Type::Chan,
            Type::TaskJoin => Type::TaskJoin,
            Type::Ptr { inner, .. } => Type::Ptr {
                mutable: false,
                inner: Box::new(self.resolve_deep(inner)),
            },
            Type::Named(name) => Type::Named(name.clone()),
            Type::Int
            | Type::Float
            | Type::Bool
            | Type::Str
            | Type::Unit
            | Type::Void
            | Type::Error
            | Type::Never => t.clone(),
        }
    }

    /// If `t` resolves through the union-find chain to an *unbound*
    /// variable, return its id. Pure shared traversal — zero allocation.
    /// Returns `None` for concrete nodes (including Vars bound to a type).
    fn terminal_var(&self, t: &Type) -> Option<u32> {
        match t {
            Type::Var(id) => match self.vars.get(id) {
                Some(inner) => self.terminal_var(inner),
                None => Some(*id),
            },
            _ => None,
        }
    }

    /// Structural equality through variable chains, without cloning.
    ///
    /// Used by duplicate-type scans that previously compared
    /// `resolve(a) == resolve(b)` (two full-tree clones per comparison).
    ///
    /// An *unbound* variable matches any type: it is a slot the merge can
    /// still pin, and callers follow a `true` with `unify`, which binds it.
    /// Treating it as distinct instead produced unions nobody resolves —
    /// `[.some(1), .none]` merged `Option<int>` with `Option<?err>` into
    /// `Union(Option<int>, Option<?err>)`, the declaration's annotation only
    /// reached the first member, and `?err` survived to the "cannot infer"
    /// check (#533).
    pub fn eq_resolved(&self, a: &Type, b: &Type) -> bool {
        let (mut a, mut b) = (a, b);
        // Peel bound top-level Vars iteratively (shared borrows only).
        loop {
            let mut progressed = false;
            if let Type::Var(id) = a {
                if let Some(inner) = self.vars.get(id) {
                    a = inner;
                    progressed = true;
                }
            }
            if let Type::Var(id) = b {
                if let Some(inner) = self.vars.get(id) {
                    b = inner;
                    progressed = true;
                }
            }
            if !progressed {
                break;
            }
        }
        match (a, b) {
            // Unbound variable: compatible with anything (see the doc above).
            (Type::Var(_), _) | (_, Type::Var(_)) => true,
            (Type::Int, Type::Int)
            | (Type::Float, Type::Float)
            | (Type::Bool, Type::Bool)
            | (Type::Str, Type::Str)
            | (Type::Unit, Type::Unit)
            | (Type::Void, Type::Void) => true,
            (Type::Error, _) | (_, Type::Error) => true,
            (Type::Never, _) | (_, Type::Never) => true,
            (Type::Named(a), Type::Named(b)) => a == b,
            (Type::Enum(a, aa), Type::Enum(b, bb)) => a == b && aa == bb,
            (Type::Struct(a, aa), Type::Struct(b, bb)) => a == b && aa == bb,
            (Type::Union(ms), Type::Union(ns)) => ms == ns,
            (Type::Ptr { inner: a, .. }, Type::Ptr { inner: b, .. }) => self.eq_resolved(a, b),
            (Type::Tuple(xs), Type::Tuple(ys)) => {
                xs.len() == ys.len()
                    && xs
                        .iter()
                        .zip(ys.iter())
                        .all(|(x, y)| self.eq_resolved(x, y))
            }
            (Type::Option(x), Type::Option(y)) => self.eq_resolved(x, y),
            (Type::Result(a1, e1), Type::Result(a2, e2)) => {
                self.eq_resolved(a1, a2) && self.eq_resolved(e1, e2)
            }
            (Type::Func(p1, r1), Type::Func(p2, r2)) => {
                p1.len() == p2.len()
                    && p1
                        .iter()
                        .zip(p2.iter())
                        .all(|(x, y)| self.eq_resolved(x, y))
                    && self.eq_resolved(r1, r2)
            }
            (Type::Array(x), Type::Array(y)) => self.eq_resolved(x, y),
            _ => false,
        }
    }

    /// Occurs check: does variable `id` appear free inside `t`?
    fn occurs(&self, id: u32, t: &Type) -> bool {
        match t {
            Type::Var(v) if *v == id => true,
            Type::Var(_) => false,
            Type::Tuple(ts) => ts.iter().any(|x| self.occurs(id, x)),
            Type::Array(x) => self.occurs(id, x),
            Type::Option(x) => self.occurs(id, x),
            Type::Result(a, b) => self.occurs(id, a) || self.occurs(id, b),
            Type::Func(params, ret) => {
                params.iter().any(|p| self.occurs(id, p)) || self.occurs(id, ret)
            }
            Type::Ptr { inner, .. } => self.occurs(id, inner),
            Type::Dict(k, v) => self.occurs(id, k) || self.occurs(id, v),
            Type::Range(x) => self.occurs(id, x),
            Type::Named(_)
            | Type::Int
            | Type::Float
            | Type::Bool
            | Type::Str
            | Type::Unit
            | Type::Void
            | Type::Error
            | Type::Never
            | Type::Enum(_, _)
            | Type::Opaque(_)
            | Type::Bytes
            | Type::Json
            | Type::Db
            | Type::HttpServer
            | Type::TcpStream
            | Type::TcpListener
            | Type::Response
            | Type::HttpRequest
            | Type::Chan
            | Type::TaskJoin
            | Type::Union(_)
            | Type::Struct(_, _) => false,
        }
    }

    /// Record a binding `id := ty` in the journal so it can be rolled back
    /// on a failed union attempt.
    fn journaled_insert(&mut self, journal: &mut Vec<(u32, Option<Type>)>, id: u32, ty: Type) {
        journal.push((id, self.vars.get(&id).cloned()));
        self.vars.insert(id, ty);
    }

    /// Roll back all bindings recorded in `journal` since `mark`.
    fn undo_journal(&mut self, journal: &mut Vec<(u32, Option<Type>)>, mark: usize) {
        while journal.len() > mark {
            let (id, old) = journal.pop().unwrap();
            match old {
                Some(ty) => self.vars.insert(id, ty),
                None => self.vars.remove(&id),
            };
        }
    }

    /// Roll back all bindings recorded in the internal journal since `mark`.
    fn undo_to(&mut self, mark: usize) {
        while self.journal.len() > mark {
            let (id, old) = self.journal.pop().unwrap();
            match old {
                Some(ty) => self.vars.insert(id, ty),
                None => self.vars.remove(&id),
            };
        }
    }

    #[allow(clippy::result_large_err)]
    fn unify_inner(
        &mut self,
        a: &Type,
        b: &Type,
        journal: &mut Vec<(u32, Option<Type>)>,
    ) -> Result<(), UnifyError> {
        // Fast path: unbound terminal variables bind immediately.
        match (self.terminal_var(a), self.terminal_var(b)) {
            (Some(x), Some(y)) if x == y => return Ok(()),
            (Some(x), _) => {
                if self.occurs(x, b) {
                    return Err(UnifyError {
                        left: format!("var{x}"),
                        right: b.to_string(),
                        message: "infinite type".into(),
                        context: None,
                        left_span: None,
                        right_span: None,
                        left_ty: Box::new(a.clone()),
                        right_ty: Box::new(b.clone()),
                    });
                }
                self.journaled_insert(journal, x, b.clone());
                return Ok(());
            }
            (_, Some(y)) => {
                if self.occurs(y, a) {
                    return Err(UnifyError {
                        left: a.to_string(),
                        right: format!("var{y}"),
                        message: "infinite type".into(),
                        context: None,
                        left_span: None,
                        right_span: None,
                        left_ty: Box::new(a.clone()),
                        right_ty: Box::new(b.clone()),
                    });
                }
                self.journaled_insert(journal, y, a.clone());
                return Ok(());
            }
            (None, None) => {}
        }
        // Both tops are concrete-or-bound. Peel one bound-`Var` level per
        // side into frame-owned temporaries (one subtree clone per bound
        // node; concrete nodes cost nothing). The peeled refs borrow the
        // temporaries/inputs — never `self` — so recursion stays mutable.
        let a_owned: Option<Type>;
        let mut a: &Type = a;
        if let Type::Var(id) = a {
            if let Some(bound) = self.vars.get(id) {
                a_owned = Some(bound.clone());
                a = a_owned.as_ref().expect("just assigned");
            }
        }
        let b_owned: Option<Type>;
        let mut b: &Type = b;
        if let Type::Var(id) = b {
            if let Some(bound) = self.vars.get(id) {
                b_owned = Some(bound.clone());
                b = b_owned.as_ref().expect("just assigned");
            }
        }
        match (a, b) {
            (Type::Var(x), Type::Var(y)) if x == y => Ok(()),
            (Type::Var(x), t) | (t, Type::Var(x)) => {
                let x = *x;
                if self.occurs(x, t) {
                    Err(UnifyError {
                        left: format!("var{x}"),
                        right: t.to_string(),
                        message: "infinite type".into(),
                        context: None,
                        left_span: None,
                        right_span: None,
                        left_ty: Box::new(a.clone()),
                        right_ty: Box::new(b.clone()),
                    })
                } else {
                    self.journaled_insert(journal, x, t.clone());
                    Ok(())
                }
            }
            (Type::Int, Type::Int)
            | (Type::Float, Type::Float)
            | (Type::Bool, Type::Bool)
            | (Type::Str, Type::Str)
            | (Type::Unit, Type::Unit)
            | (Type::Void, Type::Void) => Ok(()),
            // Error is an absorbing type: unify with anything without binding,
            // suppressing cascading type errors from earlier undefined symbols.
            (Type::Error, _) | (_, Type::Error) => Ok(()),
            // Never is the bottom type for diverging control flow: it
            // unifies with anything without binding (so a divergent arm
            // never constrains its siblings), but it never *becomes* the
            // join result — join sites (if/match) explicitly pick the
            // surviving arm instead (join(Never, T) = T).
            (Type::Never, _) | (_, Type::Never) => Ok(()),
            (Type::Named(a), Type::Named(b)) if a == b => Ok(()),
            (Type::Enum(a, aa), Type::Enum(b, bb)) if a == b => {
                if aa.len() != bb.len() {
                    return Err(UnifyError {
                        left: a.to_string(),
                        right: b.to_string(),
                        message: "type argument arity mismatch".into(),
                        context: None,
                        left_span: None,
                        right_span: None,
                        left_ty: Box::new(Type::Enum(a.clone(), aa.clone())),
                        right_ty: Box::new(Type::Enum(b.clone(), bb.clone())),
                    });
                }
                for (x, y) in aa.iter().zip(bb.iter()) {
                    self.unify_inner(x, y, journal)?;
                }
                Ok(())
            }
            (Type::Struct(a, aa), Type::Struct(b, bb)) if a == b => {
                if aa.len() != bb.len() {
                    return Err(UnifyError {
                        left: a.to_string(),
                        right: b.to_string(),
                        message: "type argument arity mismatch".into(),
                        context: None,
                        left_span: None,
                        right_span: None,
                        left_ty: Box::new(Type::Struct(a.clone(), aa.clone())),
                        right_ty: Box::new(Type::Struct(b.clone(), bb.clone())),
                    });
                }
                for (x, y) in aa.iter().zip(bb.iter()) {
                    self.unify_inner(x, y, journal)?;
                }
                Ok(())
            }
            // Opaque handles unify only within the same module tag.
            (Type::Opaque(a), Type::Opaque(b)) if a == b => Ok(()),
            (Type::Range(x), Type::Range(y)) => self.unify_inner(x, y, journal),
            (Type::Json, Type::Json)
            | (Type::Db, Type::Db)
            | (Type::Bytes, Type::Bytes)
            | (Type::HttpServer, Type::HttpServer)
            | (Type::TcpStream, Type::TcpStream)
            | (Type::TcpListener, Type::TcpListener)
            | (Type::Response, Type::Response)
            | (Type::HttpRequest, Type::HttpRequest)
            | (Type::Chan, Type::Chan)
            | (Type::TaskJoin, Type::TaskJoin) => Ok(()),
            (Type::Tuple(xs), Type::Tuple(ys)) => {
                if xs.len() != ys.len() {
                    return Err(UnifyError {
                        left: format!(
                            "({})",
                            xs.iter()
                                .map(|t| t.to_string())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                        right: format!(
                            "({})",
                            ys.iter()
                                .map(|t| t.to_string())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                        message: "tuple arity mismatch".into(),
                        context: None,
                        left_span: None,
                        right_span: None,
                        left_ty: Box::new(a.clone()),
                        right_ty: Box::new(b.clone()),
                    });
                }
                for (x, y) in xs.iter().zip(ys.iter()) {
                    self.unify_inner(x, y, journal)?;
                }
                Ok(())
            }
            (Type::Option(x), Type::Option(y)) => self.unify_inner(x, y, journal),
            (Type::Result(a1, e1), Type::Result(a2, e2)) => {
                self.unify_inner(a1, a2, journal)?;
                self.unify_inner(e1, e2, journal)
            }
            (Type::Func(p1, r1), Type::Func(p2, r2)) => {
                if p1.len() != p2.len() {
                    return Err(UnifyError {
                        left: format!(
                            "func({})",
                            p1.iter()
                                .map(|t| t.to_string())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                        right: format!(
                            "func({})",
                            p2.iter()
                                .map(|t| t.to_string())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                        message: "function arity mismatch".into(),
                        context: None,
                        left_span: None,
                        right_span: None,
                        left_ty: Box::new(a.clone()),
                        right_ty: Box::new(b.clone()),
                    });
                }
                for (x, y) in p1.iter().zip(p2.iter()) {
                    self.unify_inner(x, y, journal)?;
                }
                self.unify_inner(r1, r2, journal)
            }
            (Type::Array(x), Type::Array(y)) => self.unify_inner(x, y, journal),
            (
                Type::Ptr {
                    mutable: m1,
                    inner: x,
                },
                Type::Ptr {
                    mutable: m2,
                    inner: y,
                },
            ) => {
                if m1 != m2 {
                    return Err(UnifyError {
                        left: a.to_string(),
                        right: b.to_string(),
                        message: "pointer mutability mismatch (`*const` vs `*mut`)".into(),
                        context: None,
                        left_span: None,
                        right_span: None,
                        left_ty: Box::new(a.clone()),
                        right_ty: Box::new(b.clone()),
                    });
                }
                self.unify_inner(x, y, journal)
            }
            (Type::Dict(k1, v1), Type::Dict(k2, v2)) => {
                self.unify_inner(k1, k2, journal)?;
                self.unify_inner(v1, v2, journal)
            }
            (Type::Union(ms), Type::Union(ns)) => {
                // Every member of `ms` must match the `ns` union. Member
                // trials share the journal (rollback per failed member).
                for m in ms {
                    self.unify_against_union(m, ns, journal)?;
                }
                Ok(())
            }
            (Type::Union(ms), t) => {
                // Union on the left vs a concrete type on the right: fail.
                // Not every union member may fit the concrete type, so
                // assigning a union to a concrete type is unsafe. The only
                // exception is an unbound var on the right, which binds to
                // the whole union (Phase 0 item 0.4).
                if let Type::Var(id) = t {
                    if !self.vars.contains_key(id) {
                        self.journaled_insert(journal, *id, Type::Union(ms.clone()));
                        return Ok(());
                    }
                }
                Err(UnifyError {
                    left: Type::Union(ms.clone()).to_string(),
                    right: t.to_string(),
                    message: "type mismatch".into(),
                    context: None,
                    left_span: None,
                    right_span: None,
                    left_ty: Box::new(Type::Union(ms.clone())),
                    right_ty: Box::new(t.clone()),
                })
            }
            (t, Type::Union(ms)) => {
                // Union on the right vs a concrete type on the left: safe
                // narrowing — the concrete value is definitely one of the
                // members. Try each member with journal rollback. An
                // unbound var on the left binds to the whole union.
                if let Type::Var(id) = t {
                    if !self.vars.contains_key(id) {
                        self.journaled_insert(journal, *id, Type::Union(ms.clone()));
                        return Ok(());
                    }
                }
                self.unify_against_union(t, ms, journal)
            }
            (a, b) => Err(UnifyError {
                left: a.to_string(),
                right: b.to_string(),
                message: "type mismatch".into(),
                context: None,
                left_span: None,
                right_span: None,
                left_ty: Box::new(a.clone()),
                right_ty: Box::new(b.clone()),
            }),
        }
    }

    /// Unify `a` and `b`, returning an error if they cannot be unified.
    ///
    /// Bindings made before a failure are kept (the caller reports the error
    /// and continues). While a [`Unifier::snapshot`] is live, the bindings are
    /// journalled so the caller can [`Unifier::rollback`] the attempt.
    #[allow(clippy::result_large_err)]
    pub fn unify(&mut self, a: &Type, b: &Type) -> Result<(), UnifyError> {
        if self.snapshot_marks.is_empty() {
            // Non-speculative path: journal into a scratch buffer and drop it,
            // so checking a large body does not retain every binding.
            let mut journal = Vec::new();
            self.unify_inner(a, b, &mut journal)
        } else {
            let mut journal = std::mem::take(&mut self.journal);
            let out = self.unify_inner(a, b, &mut journal);
            self.journal = journal;
            out
        }
    }

    /// Unify `a` and `b`, recording bindings in `journal` so they can be
    /// rolled back if a later unification fails.
    ///
    /// Only for callers running their own scratch transaction; a live
    /// [`Unifier::snapshot`] cannot see these bindings, so the two must not be
    /// mixed.
    #[allow(clippy::result_large_err)]
    pub fn unify_with_journal(
        &mut self,
        a: &Type,
        b: &Type,
        journal: &mut Vec<(u32, Option<Type>)>,
    ) -> Result<(), UnifyError> {
        debug_assert!(
            self.snapshot_marks.is_empty(),
            "unify_with_journal bypasses the snapshot journal"
        );
        self.unify_inner(a, b, journal)
    }

    /// Unify `t` against a union's members, committing the first success.
    /// Failed member attempts roll back to the entry mark, so only the
    /// winning attempt's bindings survive.
    #[allow(clippy::result_large_err)]
    fn unify_against_union(
        &mut self,
        t: &Type,
        members: &[Type],
        journal: &mut Vec<(u32, Option<Type>)>,
    ) -> Result<(), UnifyError> {
        let mut last_err = None;
        for m in members {
            let mark = journal.len();
            match self.unify_inner(m, t, journal) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    self.undo_journal(journal, mark);
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| UnifyError {
            left: t.to_string(),
            right: members
                .iter()
                .map(|m| m.to_string())
                .collect::<Vec<_>>()
                .join(" | "),
            message: "type mismatch".into(),
            context: None,
            left_span: None,
            right_span: None,
            left_ty: Box::new(t.clone()),
            right_ty: Box::new(Type::Union(members.to_vec())),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn sp(start: u32, end: u32) -> Span {
        Span::new(start, end)
    }

    #[test]
    fn fresh_var_records_origin() {
        let mut u = Unifier::new();
        let t = u.fresh_var_at(sp(10, 14), "closure param");
        let Type::Var(id) = t else {
            panic!("fresh_var_at must return a variable");
        };
        let origin = u.origin_of(id).expect("origin recorded");
        assert_eq!(origin.span, sp(10, 14));
        assert_eq!(origin.reason, "closure param");
    }

    #[test]
    fn snapshot_rollback_restores_bindings_and_next_var() {
        let mut u = Unifier::new();
        let a = u.fresh_var();
        let b = u.fresh_var();
        u.unify(&a, &Type::Int).expect("a := int");

        let snap = u.snapshot();
        let c = u.fresh_var();
        u.unify(&c, &Type::Str).expect("c := str");
        u.unify(&b, &Type::Str).expect("b := str");
        assert_eq!(u.resolve(&b), Type::Str);

        u.rollback(snap);
        assert_eq!(u.resolve(&a), Type::Int, "pre-snapshot binding survives");
        assert_eq!(u.resolve(&b), b, "post-snapshot binding is undone");

        // The id allocated after the snapshot is free again.
        let d = u.fresh_var();
        assert_eq!(d, c, "rolled-back variable id is reused");
    }

    #[test]
    fn rollback_drops_origins_above_mark() {
        let mut u = Unifier::new();
        let a = u.fresh_var_at(sp(1, 2), "first");
        let snap = u.snapshot();
        let b = u.fresh_var_at(sp(3, 4), "second");
        u.rollback(snap);

        let Type::Var(aid) = a else { panic!() };
        let Type::Var(bid) = b else { panic!() };
        assert!(
            u.origin_of(bid).is_none(),
            "rolled-back variable must not keep an origin"
        );
        assert_eq!(u.origin_of(aid).map(|o| o.reason), Some("first"));
    }

    #[test]
    fn commit_keeps_bindings() {
        let mut u = Unifier::new();
        let a = u.fresh_var();
        let snap = u.snapshot();
        u.unify(&a, &Type::Int).expect("a := int");
        u.commit(snap);
        assert_eq!(u.resolve(&a), Type::Int);
        assert!(u.snapshot_marks.is_empty());
        assert!(u.journal.is_empty(), "journal dropped after last commit");
    }

    #[test]
    fn unify_outside_snapshot_does_not_retain_journal() {
        let mut u = Unifier::new();
        let a = u.fresh_var();
        u.unify(&a, &Type::Int).expect("a := int");
        assert!(u.journal.is_empty());
    }

    #[test]
    fn unresolved_ids_lists_free_vars_only() {
        let mut u = Unifier::new();
        let a = u.fresh_var();
        let b = u.fresh_var();
        u.unify(&a, &Type::Int).expect("a := int");
        let t = Type::Tuple(vec![Type::Int, b.clone(), Type::Array(Box::new(a))]);

        let Type::Var(bid) = b else { panic!() };
        assert_eq!(u.unresolved_ids(&t), vec![bid]);
    }

    fn ty_strategy() -> impl Strategy<Value = Type> {
        let leaf = prop_oneof![
            Just(Type::Int),
            Just(Type::Float),
            Just(Type::Bool),
            Just(Type::Str),
            Just(Type::Unit),
        ];
        leaf.prop_recursive(3, 24, 4, |inner| {
            prop_oneof![
                inner.clone().prop_map(|t| Type::Array(Box::new(t))),
                inner.clone().prop_map(|t| Type::Option(Box::new(t))),
                (inner.clone(), inner.clone())
                    .prop_map(|(a, b)| Type::Result(Box::new(a), Box::new(b))),
                prop::collection::vec(inner.clone(), 0..3).prop_map(Type::Tuple),
                prop::collection::vec(inner.clone(), 2..3).prop_map(Type::Union),
                (prop::collection::vec(inner.clone(), 0..3), inner)
                    .prop_map(|(ps, r)| Type::Func(ps, Box::new(r))),
            ]
        })
    }

    proptest! {
        #[test]
        fn resolve_is_idempotent(t in ty_strategy()) {
            let u = Unifier::new();
            let r = u.resolve_deep(&t);
            prop_assert_eq!(u.resolve_deep(&r), r);
        }

        #[test]
        fn unify_is_reflexive(t in ty_strategy()) {
            let mut u = Unifier::new();
            prop_assert!(u.unify(&t, &t).is_ok());
        }

        #[test]
        fn rollback_is_exact(t in ty_strategy()) {
            let mut u = Unifier::new();
            let v = u.fresh_var_at(sp(1, 2), "test");
            let before = u.resolve_deep(&v);
            let snap = u.snapshot();
            let _ = u.unify(&v, &t);
            u.rollback(snap);
            prop_assert_eq!(u.resolve_deep(&v), before);
        }
    }

    // --- additional unifier laws (Phase 8) ----------------------------------

    /// `unify(a, b)` succeeds iff `unify(b, a)` succeeds, and yields the same
    /// resolved type. Unification must not depend on argument order.
    #[test]
    fn unify_is_symmetric_prop() {
        let cases: &[(Type, Type)] = &[
            (Type::Int, Type::Float),
            (
                Type::Array(Box::new(Type::Int)),
                Type::Array(Box::new(Type::Int)),
            ),
            (
                Type::Option(Box::new(Type::Int)),
                Type::Option(Box::new(Type::Int)),
            ),
            (Type::Int, Type::Int),
        ];
        for (a, b) in cases {
            let mut ua = Unifier::new();
            let mut ub = Unifier::new();
            let ok_ab = ua.unify(a, b).is_ok();
            let ok_ba = ub.unify(b, a).is_ok();
            assert_eq!(ok_ab, ok_ba, "unify order must agree: {:?} vs {:?}", a, b);
            if ok_ab && ok_ba {
                assert_eq!(
                    ua.resolve_deep(a),
                    ub.resolve_deep(b),
                    "symmetric unify must resolve equal"
                );
            }
        }
    }

    /// The occurs check must reject a variable unified with a type that
    /// contains itself (e.g. `X = [X]`), otherwise inference diverges.
    #[test]
    fn unify_occurs_check_rejects_self_containing() {
        let mut u = Unifier::new();
        let v = u.fresh_var_at(Span::new(1, 2), "recursive");
        let err = u.unify(&v, &Type::Array(Box::new(v.clone())));
        assert!(
            err.is_err(),
            "unify of a variable with a self-containing type must fail: {:?}",
            err
        );
    }

    /// `unify` must never panic on well-formed types; it reports failure as
    /// an `Err` instead.
    proptest! {
        #[test]
        fn unify_never_panics(t in ty_strategy(), u in ty_strategy()) {
            let mut unifier = Unifier::new();
            let _ = unifier.unify(&t, &u);
        }
    }
}
