use std::collections::{HashMap, HashSet};

use zz_frontend::ast::{Block, Expr, FmtPart, Pattern, Stmt, Ty, TyKind};

pub struct Rewriter<'a> {
    pub(crate) ns: &'a str,
    pub(crate) top: &'a HashSet<String>,
    /// Top-level value bindings (`x := ...` at module scope). They are
    /// receivers like any local: `w.get()` on one must resolve through the
    /// receiver's own `impl`/type namespace, not through a same-named
    /// module-level free function (#500).
    pub(crate) top_bindings: &'a HashSet<String>,
    /// Top-level `state` bindings. State bindings live in the shared
    /// registry, not as namespaced C globals, so they must NOT be rewritten
    /// to `ns.name` when used as `cfg.x` field access receivers.
    pub(crate) state_names: &'a HashSet<String>,
    /// Imported namespace heads (`ops` from `import ops`, `io` from
    /// `import std.str`, explicit aliases). Calls through them
    /// (`ops.resize(...)`) already resolve and must not be rewritten.
    pub imports: HashSet<String>,
    /// Same-file alias heads mapped to their canonical namespace
    /// (`tkeys` → `keys` when one file is bound under both, #380).
    /// References through an alias head rewrite to the canonical
    /// spelling so seeds, types, and runtime values keep one identity.
    /// Skipped for shadowed heads and module-local definitions (locals
    /// win, mirroring every other rule here).
    pub(crate) ns_aliases: HashMap<String, String>,
    /// Stack of shadowing scopes; each holds names declared so far.
    pub(crate) scopes: Vec<HashSet<String>>,
    /// Set while rewriting the `Stmt::Func` directly under a `Stmt::Impl`:
    /// the method name is relative to its type (`Type.method`), never a
    /// module-level symbol, so the top-level rename below must not touch
    /// it even when a top-level function shares the name.
    impl_method: bool,
}

impl<'a> Rewriter<'a> {
    pub fn new(
        ns: &'a str,
        top: &'a HashSet<String>,
        top_bindings: &'a HashSet<String>,
        state_names: &'a HashSet<String>,
    ) -> Self {
        Rewriter {
            ns,
            top,
            top_bindings,
            state_names,
            imports: HashSet::new(),
            ns_aliases: HashMap::new(),
            scopes: vec![HashSet::new()],
            impl_method: false,
        }
    }

    pub(crate) fn is_shadowed(&self, name: &str) -> bool {
        self.scopes.iter().any(|s| s.contains(name))
    }

    /// Canonical namespace for an otherwise-unresolvable head: `Some`
    /// when `head` is a same-file alias bound elsewhere in this load.
    /// Never fires for shadowed names or module-local definitions.
    fn canonical_head(&self, head: &str) -> Option<&str> {
        if self.is_shadowed(head) || self.top.contains(head) {
            return None;
        }
        self.ns_aliases.get(head).map(String::as_str)
    }

    pub fn push_scope(&mut self) {
        self.scopes.push(HashSet::new());
    }

    pub fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    pub(crate) fn declare(&mut self, name: &str) {
        if let Some(s) = self.scopes.last_mut() {
            s.insert(name.to_string());
        }
    }

    fn declare_pattern(pat: &Pattern, declare: &mut impl FnMut(&str)) {
        match pat {
            Pattern::Binding { name, .. } => declare(&name.name),
            Pattern::Variant { arg: Some(a), .. } => Self::declare_pattern(a, declare),
            Pattern::Tuple { pats, .. } | Pattern::Or { pats, .. } => {
                for p in pats {
                    Self::declare_pattern(p, declare);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn rewrite_stmt(&mut self, stmt: &mut Stmt) {
        match stmt {
            Stmt::Decl {
                name, ty, value, ..
            } => {
                if self.top.contains(&name.name) && !self.state_names.contains(&name.name) {
                    name.name = format!("{}.{}", self.ns, name.name);
                }
                if let Some(t) = ty {
                    self.rewrite_ty(t);
                }
                self.rewrite_expr(value);
                self.declare(&name.name);
            }
            Stmt::Func {
                name,
                generics,
                params,
                ret,
                body,
                ..
            } => {
                let is_top = self.top.contains(&name.join("."));
                // Consume the impl-method marker unconditionally: it only
                // ever applies to the statement the `Stmt::Impl` arm just
                // handed us, never to nested items in its body.
                let from_impl = std::mem::take(&mut self.impl_method);
                // Prefix unless already a qualified `ns.*` path. A bare
                // name equal to the namespace itself (e.g. `func main`
                // in `main.zz`) must still become `main.main`, which the
                // auto-call lookup expects.
                let already_qualified = name.len() > 1 && name[0] == self.ns;
                if is_top && !already_qualified && !from_impl {
                    name[0] = format!("{}.{}", self.ns, name[0]);
                }
                self.push_scope();
                if !is_top {
                    // A nested func shadows its own name within its body.
                    self.declare(&name.join("."));
                }
                // Declare generics and canonicalize any bound naming a trait
                // declared in this file to its canonical (`ns.Trait`) spelling,
                // exactly like a call to a top-level function.
                for g in generics.iter_mut() {
                    self.declare(&g.name.name);
                    for bound in g.bounds.iter_mut() {
                        if let zz_frontend::ast::TraitBound::User(tname, _) = bound {
                            if !tname.contains('.') && self.top.contains(tname.as_str()) {
                                *tname = format!("{}.{}", self.ns, tname);
                            }
                        }
                    }
                }
                for p in params {
                    self.declare(&p.name.name);
                    if let Some(t) = &mut p.ty {
                        self.rewrite_ty(t);
                    }
                }
                if let Some(t) = ret {
                    self.rewrite_ty(t);
                }
                self.rewrite_block(body);
                self.pop_scope();
            }
            Stmt::Return { value, .. } => {
                if let Some(v) = value {
                    self.rewrite_expr(v);
                }
            }
            Stmt::Struct { name, fields, .. } => {
                let already_qualified = name.len() > 1 && name[0] == self.ns;
                if self.top.contains(&name.join(".")) && !already_qualified {
                    name[0] = format!("{}.{}", self.ns, name[0]);
                }
                for (_, fty) in fields {
                    self.rewrite_ty(fty);
                }
            }
            Stmt::TypeAlias {
                name,
                generics,
                target,
                ..
            } => {
                let already_qualified = name.len() > 1 && name[0] == self.ns;
                if self.top.contains(&name.join(".")) && !already_qualified {
                    name[0] = format!("{}.{}", self.ns, name[0]);
                }
                // Generic parameters shadow module names inside the
                // target (`type Pair<T> = (T, T)` keeps `T` local).
                self.push_scope();
                for g in generics {
                    self.declare(&g.name);
                }
                self.rewrite_ty(target);
                self.pop_scope();
            }
            Stmt::Enum { name, variants, .. } => {
                let already_qualified = name.len() > 1 && name[0] == self.ns;
                if self.top.contains(&name.join(".")) && !already_qualified {
                    name[0] = format!("{}.{}", self.ns, name[0]);
                }
                // Payload types reference sibling types by name; they
                // need the same namespacing as struct fields.
                for (_, payload) in variants {
                    if let Some(pty) = payload {
                        self.rewrite_ty(pty);
                    }
                }
            }
            // Trait declarations name types only; nothing to qualify or
            // rewrite in their methods. The declaration itself is namespaced
            // like every other top-level item so an importer can reach it by
            // its canonical name (`support.shapes.Draw`).
            Stmt::Trait { name, .. } => {
                let already_qualified = name.len() > 1 && name[0] == self.ns;
                if self.top.contains(&name.join(".")) && !already_qualified {
                    name[0] = format!("{}.{}", self.ns, name[0]);
                }
            }
            Stmt::Impl {
                name,
                trait_name,
                methods,
                ..
            } => {
                let already_qualified = name.len() > 1 && name[0] == self.ns;
                if self.top.contains(&name.join(".")) && !already_qualified {
                    name[0] = format!("{}.{}", self.ns, name[0]);
                }
                // `impl Draw for Circle` in the trait's own module: qualify
                // so the impl lands under the same key the declaration uses.
                if let Some(tn) = trait_name {
                    let already = tn.len() > 1 && tn[0] == self.ns;
                    if self.top.contains(&tn.join(".")) && !already {
                        tn[0] = format!("{}.{}", self.ns, tn[0]);
                    }
                }
                for method in methods {
                    // Method names are relative to the impl type: registered
                    // as `Type.method`, never as module-level symbols. Mark
                    // the statement so a method sharing a top-level
                    // function's name keeps its own key (#500: the collision
                    // used to register `Type.ns.method`, leaving `Type.method`
                    // unreachable in every engine).
                    self.impl_method = matches!(method, Stmt::Func { .. });
                    self.rewrite_stmt(method);
                }
            }
            Stmt::For {
                vars, iter, body, ..
            } => {
                self.rewrite_expr(iter);
                self.push_scope();
                for v in vars {
                    self.declare(&v.name);
                }
                self.rewrite_block(body);
                self.pop_scope();
            }
            Stmt::Break { .. } | Stmt::Continue { .. } => {}
            Stmt::Defer { expr, .. } => {
                self.rewrite_expr(expr);
            }
            Stmt::Atomic { body, .. } => {
                self.rewrite_block(body);
            }
            Stmt::Assign { target, value, .. } => {
                self.rewrite_expr(target);
                self.rewrite_expr(value);
            }
            Stmt::CompoundAssign { target, value, .. } => {
                self.rewrite_expr(target);
                self.rewrite_expr(value);
            }
            Stmt::Destructure { value, .. } => {
                self.rewrite_expr(value);
            }
            Stmt::Expr(e) => self.rewrite_expr(e),
            Stmt::Import { .. } => {}
            // Extern signatures and link directives are global: no namespacing.
            // Extern param/return types still need struct namespacing.
            Stmt::ExternBlock { items, .. } => {
                for item in items {
                    for p in &mut item.params {
                        if let Some(t) = &mut p.ty {
                            self.rewrite_ty(t);
                        }
                    }
                    if let Some(t) = &mut item.ret {
                        self.rewrite_ty(t);
                    }
                }
            }
            Stmt::Link { .. } => {}
        }
    }

    pub fn rewrite_block(&mut self, block: &mut Block) {
        self.push_scope();
        for stmt in &mut block.stmts {
            self.rewrite_stmt(stmt);
        }
        self.pop_scope();
    }

    /// Rewrite type annotations: struct names defined in this module become
    /// namespaced (`Point` → `shapes.Point`). Same-file alias heads
    /// (`tkeys.Canvas`) rewrite through the canonical namespace (#380).
    pub(crate) fn rewrite_ty(&mut self, ty: &mut Ty) {
        match &mut ty.kind {
            TyKind::Named(name, args) => {
                if self.top.contains(name)
                    && !self.is_shadowed(name)
                    && !name.starts_with(&format!("{}.", self.ns))
                {
                    *name = format!("{}.{}", self.ns, name);
                } else if let Some((head, rest)) = name.split_once('.') {
                    let (head, rest) = (head.to_string(), rest.to_string());
                    if let Some(canon) = self.canonical_head(&head) {
                        *name = format!("{canon}.{rest}");
                    }
                }
                for a in args {
                    self.rewrite_ty(a);
                }
            }
            TyKind::Tuple(ts) => {
                for t in ts {
                    self.rewrite_ty(t);
                }
            }
            TyKind::Option(t) | TyKind::Array(t) => self.rewrite_ty(t),
            TyKind::Result(a, b) => {
                self.rewrite_ty(a);
                self.rewrite_ty(b);
            }
            TyKind::Func(ps, r) => {
                for p in ps {
                    self.rewrite_ty(p);
                }
                self.rewrite_ty(r);
            }
            TyKind::Dict(k, v) => {
                self.rewrite_ty(k);
                self.rewrite_ty(v);
            }
            TyKind::Union(ts) => {
                for t in ts {
                    self.rewrite_ty(t);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn rewrite_expr(&mut self, expr: &mut Expr) {
        match expr {
            Expr::Ident {
                name,
                span,
                node_id,
            } => {
                if self.top.contains(name)
                    && !self.is_shadowed(name)
                    && !self.state_names.contains(name)
                {
                    *expr = Expr::Path {
                        parts: vec![self.ns.to_string(), name.clone()],
                        span: *span,
                        node_id: *node_id,
                    };
                }
            }
            Expr::Paren { expr: inner, .. } => self.rewrite_expr(inner),
            Expr::Unary { expr: inner, .. } => self.rewrite_expr(inner),
            Expr::Is { expr: inner, .. } => self.rewrite_expr(inner),
            Expr::Binary { left, right, .. } => {
                self.rewrite_expr(left);
                self.rewrite_expr(right);
            }
            Expr::Call { callee, args, .. } => {
                // Method call: `p.dist()` — the method name is the last path
                // component; qualify it like a bare function reference so the
                // checker/runtime can resolve `ns.dist`. Only when the head
                // is neither a local value (true method call: `b.resize()`)
                // nor an imported namespace (`ops.resize(...)`) — qualifying
                // either corrupts the path whenever the caller's module
                // happens to define its own same-named function.
                if let Expr::Path { parts, .. } = callee.as_mut() {
                    if parts.len() >= 2
                        && !self.is_shadowed(&parts[0])
                        // A module-scope value binding (`w := W{...}`) is a
                        // receiver like any local: qualify the method name
                        // only for heads that are *not* values, otherwise a
                        // module-level free function sharing the method's
                        // name hijacks the call (#500).
                        && !self.top_bindings.contains(&parts[0])
                        && !self.imports.contains(&parts[0])
                    {
                        if let Some(last) = parts.last_mut() {
                            if self.top.contains(last) && !self.is_shadowed(last) {
                                *last = format!("{}.{}", self.ns, last);
                            }
                        }
                    }
                }
                self.rewrite_expr(callee);
                for a in args {
                    self.rewrite_expr(a);
                }
            }
            Expr::Closure { params, body, .. } => {
                self.push_scope();
                for p in params {
                    self.declare(&p.name.name);
                    if let Some(t) = &mut p.ty {
                        self.rewrite_ty(t);
                    }
                }
                self.rewrite_expr(body);
                self.pop_scope();
            }
            Expr::If {
                cond, then, els, ..
            } => {
                self.rewrite_expr(cond);
                self.rewrite_block(then);
                if let Some(e) = els {
                    self.rewrite_expr(e);
                }
            }
            Expr::While { cond, body, .. } => {
                self.rewrite_expr(cond);
                self.rewrite_block(body);
            }
            Expr::Match {
                scrutinee, arms, ..
            } => {
                self.rewrite_expr(scrutinee);
                for arm in arms {
                    self.push_scope();
                    Self::declare_pattern(&arm.pat, &mut |n| self.declare(n));
                    self.rewrite_expr(&mut arm.body);
                    self.pop_scope();
                }
            }
            Expr::IfLet {
                pat,
                value,
                then,
                els,
                ..
            } => {
                self.rewrite_expr(value);
                self.push_scope();
                Self::declare_pattern(pat, &mut |n| self.declare(n));
                self.rewrite_block(then);
                if let Some(e) = els {
                    self.rewrite_expr(e);
                }
                self.pop_scope();
            }
            Expr::Try { expr: inner, .. } => self.rewrite_expr(inner),
            Expr::Block(b) => self.rewrite_block(b),
            Expr::Variant { arg, .. } => {
                if let Some(a) = arg {
                    self.rewrite_expr(a);
                }
            }
            Expr::Array { elems, .. } => {
                for e in elems {
                    self.rewrite_expr(e);
                }
            }
            Expr::Tuple { items, .. } => {
                for e in items {
                    self.rewrite_expr(e);
                }
            }
            Expr::ListComp {
                body,
                var: _,
                iter,
                filter,
                ..
            } => {
                self.rewrite_expr(iter);
                self.rewrite_expr(body);
                if let Some(f) = filter {
                    self.rewrite_expr(f);
                }
            }
            Expr::Dict { entries, .. } => {
                for (k, v) in entries {
                    self.rewrite_expr(k);
                    self.rewrite_expr(v);
                }
            }
            Expr::Fmt { parts, .. } => {
                for part in parts {
                    if let FmtPart::Expr(e, _) = part {
                        self.rewrite_expr(e);
                    }
                }
            }
            Expr::Field { obj, .. } => self.rewrite_expr(obj),
            Expr::Range { start, end, .. } => {
                self.rewrite_expr(start);
                self.rewrite_expr(end);
            }
            Expr::Index { obj, index, .. } => {
                self.rewrite_expr(obj);
                self.rewrite_expr(index);
            }
            Expr::Slice {
                obj, start, end, ..
            } => {
                self.rewrite_expr(obj);
                if let Some(s) = start {
                    self.rewrite_expr(s);
                }
                if let Some(e) = end {
                    self.rewrite_expr(e);
                }
            }
            Expr::StructInit { name, fields, .. } => {
                // A struct defined in this module is referenced by its
                // namespaced name; imported structs are already qualified.
                // Same-file alias heads rewrite through the canonical
                // namespace like types do (#380).
                if self.top.contains(name)
                    && !self.is_shadowed(name)
                    && !name.starts_with(&format!("{}.", self.ns))
                {
                    *name = format!("{}.{}", self.ns, name);
                } else if let Some((head, rest)) = name.split_once('.') {
                    let (head, rest) = (head.to_string(), rest.to_string());
                    if let Some(canon) = self.canonical_head(&head) {
                        *name = format!("{canon}.{rest}");
                    }
                }
                for (_, v) in fields {
                    self.rewrite_expr(v);
                }
            }
            Expr::Path { parts, .. } => {
                // `p.x` on a top-level binding: qualify the root so the
                // struct-field walk finds `ns.p`. State bindings stay bare
                // since they live in the shared registry, not as namespaced
                // globals.
                if let Some(first) = parts.first() {
                    if self.top.contains(first)
                        && !self.is_shadowed(first)
                        && !first.starts_with(&format!("{}.", self.ns))
                        && !self.state_names.contains(first)
                    {
                        parts[0] = format!("{}.{}", self.ns, first);
                    } else if parts.len() > 1 {
                        // Same-file alias head (`tkeys.up` where the file
                        // is bound as `keys`, #380): rewrite through the
                        // canonical spelling. Bare heads stay as written.
                        if let Some(canon) = self.canonical_head(&parts[0].clone()) {
                            parts[0] = canon.to_string();
                        }
                    }
                }
            }
            Expr::Int { .. }
            | Expr::Float { .. }
            | Expr::Str { .. }
            | Expr::Bool { .. }
            | Expr::Break { .. }
            | Expr::Continue { .. } => {}
        }
    }
}

/// Build bare-name → canonical-path rewrites for a module's selective
/// imports (`import std.path(join)` → `join` → `["path", "join"]`),
/// keeping ONLY spellings present in the checker seed (`seed`). The
/// canonical namespace mirrors the loader's own seed rules (statement
/// alias when present, else the last import segment), so the rewrite
/// can never produce an unresolvable name — worst case it leaves the
/// bare call as-is (today's behavior).
///
/// Why: bare selective calls (`join(...)`) resolve through a synthetic
/// runtime binding (`join := path.join`) that has no native equivalent,
/// so AOT lowers them to `unit`. The canonical spelling (`path.join`)
/// resolves statically on every engine (checker, VM, native).
pub(crate) fn selective_rewrites(
    stmts: &[Stmt],
    seed: &std::collections::HashMap<String, zz_checker::FuncSig>,
) -> std::collections::HashMap<String, Vec<String>> {
    use zz_frontend::ast::ImportItem;
    let mut map = std::collections::HashMap::new();
    for stmt in stmts {
        let Stmt::Import {
            path, alias, items, ..
        } = stmt
        else {
            continue;
        };
        if items.is_empty() {
            continue;
        }
        if path.first().map(String::as_str) == Some("std") && path.len() < 2 {
            continue;
        }
        let last = path.last().cloned().unwrap_or_default();
        let head = path.join(".");
        // Candidate namespaces, most-specific first: the statement alias
        // (registry deps seed under it), the last segment (local files
        // and stdlib), then the full dotted head.
        let mut nss = vec![alias.clone().unwrap_or_else(|| last.clone())];
        if last != nss[0] {
            nss.push(last.clone());
        }
        if head != last && Some(&head) != alias.as_ref() {
            nss.push(head.clone());
        }
        for item in items {
            match item {
                ImportItem::Wildcard { .. } => {
                    // Expand like the loader: every seed key under each
                    // candidate namespace with a bare (dot-free) leaf.
                    for ns in &nss {
                        let prefix = format!("{ns}.");
                        let mut keys: Vec<&String> =
                            seed.keys().filter(|k| k.starts_with(&prefix)).collect();
                        keys.sort();
                        for k in keys {
                            let bare = &k[prefix.len()..];
                            if !bare.is_empty() && !bare.contains('.') {
                                map.entry(bare.to_string())
                                    .or_insert_with(|| k.split('.').map(str::to_string).collect());
                            }
                        }
                    }
                }
                ImportItem::Named {
                    name,
                    alias: item_alias,
                    ..
                } => {
                    let target = item_alias.as_ref().unwrap_or(name);
                    for ns in &nss {
                        let key = format!("{ns}.{name}");
                        if seed.contains_key(&key) {
                            map.entry(target.clone())
                                .or_insert_with(|| key.split('.').map(str::to_string).collect());
                            break;
                        }
                    }
                }
            }
        }
    }
    map
}

/// Rewrite bare selective-import *call* callees to their canonical paths
/// (see [`selective_rewrites`]). Value positions are untouched
/// (first-class function values stay on the runtime-binding path), as
/// are struct literals (never `Call` callees). Shadowing is detected
/// coarsely: any binding of the name anywhere in the module disables
/// its rewrite — conservative (falls back to today's behavior), never
/// wrong. Synthetic import decls (`target := ns.sym`) are aliases, not
/// shadowing, and are skipped by the binder scan (a user-written decl
/// of the identical shape targets the same function, so rewriting
/// there stays equivalent too).
pub(crate) fn rewrite_selective_calls(
    program: &mut zz_frontend::ast::Program,
    map: &std::collections::HashMap<String, Vec<String>>,
) {
    let mut bound = HashSet::new();
    for stmt in &program.stmts {
        collect_binds(stmt, &mut bound, map, true);
    }
    for stmt in &mut program.stmts {
        rewrite_calls(stmt, map, &bound);
    }
}

/// Collect bound names; top-level synthetic import decls (whose value is
/// exactly their mapped canonical path) are skipped — they alias.
fn collect_binds(
    stmt: &Stmt,
    bound: &mut HashSet<String>,
    map: &std::collections::HashMap<String, Vec<String>>,
    is_top: bool,
) {
    match stmt {
        Stmt::Decl { name, value, .. } => {
            let synthetic = is_top
                && matches!(value, Expr::Path { parts, .. } if map.get(&name.name).is_some_and(|c| c == parts));
            if !synthetic {
                bound.insert(name.name.clone());
            }
            walk_expr_binds(value, bound);
        }
        Stmt::Func {
            name, params, body, ..
        } => {
            // A nested `func` shadows its own name within its body only;
            // the coarse scan records it module-wide (safe direction).
            if name.len() == 1 {
                bound.insert(name.join("."));
            }
            for p in params {
                bound.insert(p.name.name.clone());
            }
            walk_block_binds(body, bound);
        }
        Stmt::For { vars, body, .. } => {
            for v in vars {
                bound.insert(v.name.clone());
            }
            walk_block_binds(body, bound);
        }
        Stmt::Destructure { pat, value, .. } => {
            Rewriter::declare_pattern(pat, &mut |n| {
                bound.insert(n.to_string());
            });
            walk_expr_binds(value, bound);
        }
        Stmt::Impl { methods, .. } => {
            for m in methods {
                collect_binds(m, bound, map, false);
            }
        }
        Stmt::Return { value: Some(v), .. } => {
            walk_expr_binds(v, bound);
        }
        Stmt::Return { .. } => {}
        Stmt::Expr(e) => walk_expr_binds(e, bound),
        Stmt::Assign { target, value, .. } | Stmt::CompoundAssign { target, value, .. } => {
            walk_expr_binds(target, bound);
            walk_expr_binds(value, bound);
        }
        _ => {}
    }
}

fn walk_block_binds(block: &Block, bound: &mut HashSet<String>) {
    for stmt in &block.stmts {
        collect_binds(stmt, bound, &std::collections::HashMap::new(), false);
    }
}

fn walk_expr_binds(expr: &Expr, bound: &mut HashSet<String>) {
    match expr {
        Expr::Closure { params, body, .. } => {
            for p in params {
                bound.insert(p.name.name.clone());
            }
            walk_expr_binds(body, bound);
        }
        Expr::ListComp { var, .. } => {
            bound.insert(var.name.clone());
        }
        Expr::Match { arms, .. } => {
            for arm in arms {
                Rewriter::declare_pattern(&arm.pat, &mut |n| {
                    bound.insert(n.to_string());
                });
                walk_expr_binds(&arm.body, bound);
            }
        }
        Expr::IfLet { pat, .. } => {
            Rewriter::declare_pattern(pat, &mut |n| {
                bound.insert(n.to_string());
            });
        }
        _ => {}
    }
}

/// Replace bare selective call callees (`join(...)` → `path.join(...)`)
/// unless the name is bound anywhere in the module. Missed positions
/// keep today's behavior — the walk is best-effort by design.
fn rewrite_calls(
    stmt: &mut Stmt,
    map: &std::collections::HashMap<String, Vec<String>>,
    bound: &HashSet<String>,
) {
    match stmt {
        Stmt::Decl { value, .. } => rewrite_call_expr(value, map, bound),
        Stmt::Func { body, .. } => {
            for s in &mut body.stmts {
                rewrite_calls(s, map, bound);
            }
        }
        Stmt::Return { value: Some(v), .. } => {
            rewrite_call_expr(v, map, bound);
        }
        Stmt::Return { .. } => {}
        Stmt::Expr(e) => rewrite_call_expr(e, map, bound),
        Stmt::Assign { target, value, .. } | Stmt::CompoundAssign { target, value, .. } => {
            rewrite_call_expr(target, map, bound);
            rewrite_call_expr(value, map, bound);
        }
        Stmt::For { iter, body, .. } => {
            rewrite_call_expr(iter, map, bound);
            for s in &mut body.stmts {
                rewrite_calls(s, map, bound);
            }
        }
        Stmt::Destructure { value, .. } => rewrite_call_expr(value, map, bound),
        Stmt::Impl { methods, .. } => {
            for m in methods {
                rewrite_calls(m, map, bound);
            }
        }
        _ => {}
    }
}

fn rewrite_call_expr(
    expr: &mut Expr,
    map: &std::collections::HashMap<String, Vec<String>>,
    bound: &HashSet<String>,
) {
    match expr {
        Expr::Call {
            callee,
            args,
            named,
            ..
        } => {
            if let Expr::Ident {
                name,
                span,
                node_id,
            } = callee.as_mut()
            {
                if !bound.contains(name) {
                    if let Some(path) = map.get(name) {
                        **callee = Expr::Path {
                            parts: path.clone(),
                            span: *span,
                            node_id: *node_id,
                        };
                    }
                }
            }
            rewrite_call_expr(callee, map, bound);
            for a in args.iter_mut() {
                rewrite_call_expr(a, map, bound);
            }
            for (_, v) in named.iter_mut() {
                rewrite_call_expr(v, map, bound);
            }
        }
        Expr::Paren { expr: inner, .. } | Expr::Unary { expr: inner, .. } => {
            rewrite_call_expr(inner, map, bound)
        }
        Expr::Is { expr: inner, .. } => rewrite_call_expr(inner, map, bound),
        Expr::Binary { left, right, .. } => {
            rewrite_call_expr(left, map, bound);
            rewrite_call_expr(right, map, bound);
        }
        Expr::Closure { body, .. } => rewrite_call_expr(body, map, bound),
        Expr::If {
            cond, then, els, ..
        } => {
            rewrite_call_expr(cond, map, bound);
            for s in &mut then.stmts {
                rewrite_calls(s, map, bound);
            }
            if let Some(e) = els {
                rewrite_call_expr(e, map, bound);
            }
        }
        Expr::While { cond, body, .. } => {
            rewrite_call_expr(cond, map, bound);
            for s in &mut body.stmts {
                rewrite_calls(s, map, bound);
            }
        }
        Expr::Match {
            scrutinee, arms, ..
        } => {
            rewrite_call_expr(scrutinee, map, bound);
            for arm in arms {
                rewrite_call_expr(&mut arm.body, map, bound);
            }
        }
        Expr::IfLet {
            value, then, els, ..
        } => {
            rewrite_call_expr(value, map, bound);
            for s in &mut then.stmts {
                rewrite_calls(s, map, bound);
            }
            if let Some(e) = els {
                rewrite_call_expr(e, map, bound);
            }
        }
        Expr::Try { expr: inner, .. } => rewrite_call_expr(inner, map, bound),
        Expr::Block(b) => {
            for s in &mut b.stmts {
                rewrite_calls(s, map, bound);
            }
        }
        Expr::Array { elems, .. } => {
            for e in elems {
                rewrite_call_expr(e, map, bound);
            }
        }
        Expr::Tuple { items, .. } => {
            for e in items {
                rewrite_call_expr(e, map, bound);
            }
        }
        Expr::Field { obj, .. } => rewrite_call_expr(obj, map, bound),
        Expr::Index { obj, index, .. } => {
            rewrite_call_expr(obj, map, bound);
            rewrite_call_expr(index, map, bound);
        }
        Expr::Fmt { parts, .. } => {
            for part in parts {
                if let FmtPart::Expr(e, _) = part {
                    rewrite_call_expr(e, map, bound);
                }
            }
        }
        Expr::Dict { entries, .. } => {
            for (k, v) in entries {
                rewrite_call_expr(k, map, bound);
                rewrite_call_expr(v, map, bound);
            }
        }
        Expr::Range { start, end, .. } => {
            rewrite_call_expr(start, map, bound);
            rewrite_call_expr(end, map, bound);
        }
        Expr::Slice {
            obj, start, end, ..
        } => {
            rewrite_call_expr(obj, map, bound);
            if let Some(x) = start {
                rewrite_call_expr(x, map, bound);
            }
            if let Some(x) = end {
                rewrite_call_expr(x, map, bound);
            }
        }
        Expr::StructInit { fields, .. } => {
            // Field VALUES only: the struct type name is never a call.
            for (_, v) in fields {
                rewrite_call_expr(v, map, bound);
            }
        }
        Expr::ListComp {
            body, iter, filter, ..
        } => {
            rewrite_call_expr(iter, map, bound);
            rewrite_call_expr(body, map, bound);
            if let Some(f) = filter {
                rewrite_call_expr(f, map, bound);
            }
        }
        Expr::Variant { arg, .. } => {
            if let Some(a) = arg {
                rewrite_call_expr(a, map, bound);
            }
        }
        Expr::Path { .. }
        | Expr::Ident { .. }
        | Expr::Int { .. }
        | Expr::Float { .. }
        | Expr::Str { .. }
        | Expr::Bool { .. }
        | Expr::Break { .. }
        | Expr::Continue { .. } => {}
    }
}
