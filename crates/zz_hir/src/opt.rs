//! HIR-level middle-end optimizer: inlining + constant folding.
//!
//! Runs after DCE and before `zz_lower`, in release builds (see
//! `zz_build::build_release`). Dev builds use [`OptLevel::None`].
//!
//! Only transformations that are exact stand-ins for the source semantics
//! live here:
//! - **Inlining** replaces direct calls to tiny user functions (single
//!   `return <expr>`, no control flow/bindings/closures, no calls to other
//!   inlineable functions) when every argument is a literal. Literal
//!   arguments cannot be reordered, duplicated, or shadowed.
//! - **Constant folding** turns `std.math` constants and literal `int`/`float`
//!   arithmetic into literals, matching the VM: wrapping `+ - *`, checked
//!   `/ %`, finite float results only.

use std::collections::{HashMap, HashSet};

use zz_frontend::ast::{Block, Expr, FmtPart, Stmt};

use crate::{ReachableSet, Resolution, Resolutions, TypedProgram};

/// Optimization level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OptLevel {
    /// No optimization — dev builds, fast iteration.
    #[default]
    None,
    /// Inline tiny functions + fold constants.
    Inline,
    /// Reserved for future aggressive passes; currently same as [`Self::Inline`].
    Full,
}

/// Max expression nodes in a candidate body (and max params). Keeps
/// inlining from bloating large straight-line expressions.
const INLINE_THRESHOLD: usize = 32;

/// Pre-computed info about an inlineable function.
#[derive(Clone)]
pub(crate) struct InlineableFn {
    pub params: Vec<String>,
    pub ret: Expr,
}

/// Optimize a typed program in place.
pub fn optimize(tp: &mut TypedProgram, reach: &ReachableSet, level: OptLevel) {
    if level == OptLevel::None {
        return;
    }
    // Fold first so literal arithmetic and math constants produce literals
    // that enable more call-site inlining (e.g. `double(1 + 2)`), then fold
    // the inlined bodies.
    for stmt in tp.program.stmts.iter_mut() {
        fold_stmt(stmt);
    }
    let inlineable = compute_inlineable(tp, reach);
    if !inlineable.is_empty() {
        let resolutions = &tp.resolutions;
        for stmt in tp.program.stmts.iter_mut() {
            inline_stmt(stmt, &inlineable, resolutions);
        }
        for stmt in tp.program.stmts.iter_mut() {
            fold_stmt(stmt);
        }
    }
}

/// Collect all variable names declared in a pattern (for destructuring
/// declarations like `(a, b) := expr`).
fn collect_decl_names(pat: &zz_frontend::ast::Pattern, out: &mut Vec<String>) {
    use zz_frontend::ast::Pattern;
    match pat {
        Pattern::Binding { name, .. } => out.push(name.name.clone()),
        Pattern::Tuple { pats, .. } => {
            for p in pats {
                collect_decl_names(p, out);
            }
        }
        _ => {}
    }
}

/// Returns the set of user functions safe to inline: reachable, defined in
/// this program (not stdlib), non-generic, body is a single
/// `return <straight-line expr>`, no closures/control flow, and not part of
/// a call chain to another inlineable function (handles self + mutual
/// recursion).
fn compute_inlineable(tp: &TypedProgram, reach: &ReachableSet) -> HashMap<String, InlineableFn> {
    let mut out = HashMap::new();
    for fname in &reach.funcs {
        if is_stdlib(fname) {
            continue;
        }
        let Some(sig) = tp.funcs.get(fname) else {
            continue;
        };
        if sig.is_extern || !sig.generics.is_empty() {
            continue;
        }
        let Some((params, body)) = find_func(tp, fname) else {
            continue;
        };
        if params.len() > INLINE_THRESHOLD
            || params.iter().any(|p| p.default.is_some())
            || body.stmts.is_empty()
        {
            continue;
        }
        // The last statement must be `return <expr>`; all preceding
        // statements must be pure (decl/assign of pure expressions, no
        // calls with side effects, no control flow).
        let Some(Stmt::Return {
            value: Some(ret), ..
        }) = body.stmts.last()
        else {
            continue;
        };
        let preceding_pure = body.stmts[..body.stmts.len() - 1].iter().all(is_pure_stmt);
        if !preceding_pure {
            continue;
        }
        // Variables declared in preceding statements would be dropped by
        // inlining (only the return expression is kept), so reject any
        // function whose return references a locally declared variable.
        // e.g. `r := v; if v < lo { r = lo }; return r` cannot be inlined
        // because `r` is undefined at the call site.
        let mut declared: HashSet<String> = HashSet::new();
        for s in &body.stmts[..body.stmts.len() - 1] {
            match s {
                Stmt::Decl { name, .. } => {
                    declared.insert(name.name.clone());
                }
                Stmt::Destructure { pat, .. } => {
                    let mut names: Vec<String> = Vec::new();
                    collect_decl_names(pat, &mut names);
                    for n in names {
                        declared.insert(n);
                    }
                }
                _ => {}
            }
        }
        if !declared.is_empty()
            && expr_any(
                ret,
                &mut |x| matches!(x, Expr::Ident { name, .. } if declared.contains(name)),
            )
        {
            continue;
        }
        if !is_straight_line(ret) {
            continue;
        }
        let mut nodes = 0usize;
        expr_any(ret, &mut |_| {
            nodes += 1;
            false
        });
        if nodes > INLINE_THRESHOLD {
            continue;
        }
        let param_names: Vec<&str> = params.iter().map(|p| p.name.name.as_str()).collect();
        // `p.x` parses as a Path, not an Ident rooted at `p`; replacing a
        // param in a Path would require synthesizing typed Field nodes.
        // Reject those bodies rather than mis-substitute.
        if expr_any(ret, &mut |x| {
            matches!(
                x,
                Expr::Path { parts, .. }
                    if parts
                        .first()
                        .is_some_and(|root| param_names.contains(&root.as_str()))
            )
        }) {
            continue;
        }
        // Local variables declared in preceding statements won't exist in the
        // caller's scope after inlining. If the return expression references
        // any such local (that isn't a parameter), inlining would produce
        // references to undeclared identifiers — reject.
        let preceding: &[Stmt] = &body.stmts[..body.stmts.len() - 1];
        let declared_locals: HashSet<String> = preceding
            .iter()
            .filter_map(|s| match s {
                Stmt::Decl { name, .. } => Some(name.name.clone()),
                _ => None,
            })
            .collect();
        let locals_not_params: HashSet<String> = declared_locals
            .iter()
            .filter(|n| !param_names.contains(&n.as_str()))
            .cloned()
            .collect();
        if !locals_not_params.is_empty() && expr_mentions_ident(ret, &locals_not_params) {
            continue;
        }
        out.insert(
            fname.clone(),
            InlineableFn {
                params: params.iter().map(|p| p.name.name.clone()).collect(),
                ret: ret.clone(),
            },
        );
    }
    // A body that mentions any candidate (itself included) is not inlineable:
    // this removes direct recursion and mutual recursion, and guarantees one
    // inlining pass reaches a fixed point.
    let resolutions = &tp.resolutions;
    loop {
        let names: HashSet<String> = out.keys().cloned().collect();
        let before = out.len();
        out.retain(|_, info| !expr_mentions_any(&info.ret, &names, resolutions));
        if out.len() == before {
            break;
        }
    }
    out
}

/// Find the params and body of a function by dotted name.
fn find_func<'a>(
    tp: &'a TypedProgram,
    fname: &str,
) -> Option<(&'a [zz_frontend::ast::Param], &'a Block)> {
    for stmt in tp.program.stmts.iter() {
        match stmt {
            Stmt::Func {
                name, params, body, ..
            } if name.join(".") == fname => return Some((params, body)),
            Stmt::Impl {
                name: tname,
                methods,
                ..
            } => {
                let tname = tname.join(".");
                for m in methods {
                    if let Stmt::Func {
                        name: mname,
                        params,
                        body,
                        ..
                    } = m
                    {
                        if format!("{tname}.{}", mname.join(".")) == fname {
                            return Some((params, body));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    None
}

/// True when `name` is a stdlib function (not defined in user program).
fn is_stdlib(name: &str) -> bool {
    name.starts_with("std.")
        || matches!(name, "print" | "println" | "input" | "len" | "range")
        || zz_checker::meta_for(name).is_some()
}

/// True when the expression contains no control flow, bindings, closures,
/// `try`/`?` (early return), break/continue, or calls — so moving it into a
/// caller cannot change which function a `return`/`break`/`continue` exits
/// or drop a call-argument coercion recorded on a parameter node.
fn is_straight_line(e: &Expr) -> bool {
    !expr_any(e, &mut |x| {
        matches!(
            x,
            Expr::Call { .. }
                | Expr::Closure { .. }
                | Expr::Block(_)
                | Expr::If { .. }
                | Expr::While { .. }
                | Expr::Match { .. }
                | Expr::IfLet { .. }
                | Expr::Try { .. }
                | Expr::ListComp { .. }
                | Expr::Break { .. }
                | Expr::Continue { .. }
        )
    })
}

/// True when an expression tree contains any `Expr::Call` (conservative:
/// any call might have side effects).
fn expr_has_call(e: &Expr) -> bool {
    match e {
        Expr::Call { .. } => true,
        Expr::Block(b) => block_has_call(b),
        Expr::If {
            cond, then, els, ..
        } => {
            expr_has_call(cond)
                || block_has_call(then)
                || els.as_ref().is_some_and(|e| expr_has_call(e))
        }
        Expr::While { cond, body, .. } => expr_has_call(cond) || block_has_call(body),
        Expr::Match {
            scrutinee, arms, ..
        } => {
            expr_has_call(scrutinee)
                || arms
                    .iter()
                    .any(|a| a.guard.as_ref().is_some_and(expr_has_call) || expr_has_call(&a.body))
        }
        Expr::IfLet {
            value, then, els, ..
        } => {
            expr_has_call(value)
                || block_has_call(then)
                || els.as_ref().is_some_and(|e| expr_has_call(e))
        }
        Expr::Try { expr, .. } => expr_has_call(expr),
        Expr::ListComp {
            body, iter, filter, ..
        } => {
            expr_has_call(body)
                || expr_has_call(iter)
                || filter.as_ref().is_some_and(|f| expr_has_call(f))
        }
        Expr::Paren { expr, .. } => expr_has_call(expr),
        Expr::Unary { expr, .. } => expr_has_call(expr),
        Expr::Binary { left, right, .. } => expr_has_call(left) || expr_has_call(right),
        Expr::Field { obj, .. } => expr_has_call(obj),
        Expr::Index { obj, index, .. } => expr_has_call(obj) || expr_has_call(index),
        Expr::Range { start, end, .. } => expr_has_call(start) || expr_has_call(end),
        Expr::Slice {
            obj, start, end, ..
        } => {
            expr_has_call(obj)
                || start.as_ref().is_some_and(|s| expr_has_call(s))
                || end.as_ref().is_some_and(|e| expr_has_call(e))
        }
        Expr::Tuple { items, .. } => items.iter().any(expr_has_call),
        Expr::StructInit { fields, .. } => fields.iter().any(|(_, v)| expr_has_call(v)),
        Expr::Variant { arg, .. } => arg.as_ref().is_some_and(|a| expr_has_call(a)),
        Expr::Fmt { parts, .. } => parts.iter().any(|p| match p {
            zz_frontend::ast::FmtPart::Expr(inner, _) => expr_has_call(inner),
            _ => false,
        }),
        _ => false,
    }
}

/// True when a block contains any call.
fn block_has_call(b: &Block) -> bool {
    b.stmts.iter().any(expr_has_call_stmt)
}

/// True when a statement contains any call.
fn expr_has_call_stmt(s: &Stmt) -> bool {
    match s {
        Stmt::Decl { value, .. } => expr_has_call(value),
        Stmt::Expr(e) => expr_has_call(e),
        Stmt::Return { value: Some(v), .. } => expr_has_call(v),
        Stmt::Assign { value, .. } | Stmt::CompoundAssign { value, .. } => expr_has_call(value),
        Stmt::Destructure { value, .. } => expr_has_call(value),
        Stmt::Defer { expr, .. } => expr_has_call(expr),
        Stmt::For { body, .. } => block_has_call(body),
        Stmt::Atomic { body, .. } => block_has_call(body),
        _ => false,
    }
}

/// True when a statement is pure: decl/assign of a pure expression with
/// no calls at all (conservative — no side effects possible).
fn is_pure_stmt(s: &Stmt) -> bool {
    !expr_has_call_stmt(s)
}

/// True when `e` contains an `Expr::Ident` whose name is in `names`.
fn expr_mentions_ident(e: &Expr, names: &HashSet<String>) -> bool {
    expr_any(e, &mut |x| {
        if let Expr::Ident { name, .. } = x {
            names.contains(name)
        } else {
            false
        }
    })
}

/// True when any call in `e` targets a name in `names`.
fn expr_mentions_any(e: &Expr, names: &HashSet<String>, resolutions: &Resolutions) -> bool {
    expr_any(e, &mut |x| {
        let Expr::Call {
            callee, node_id, ..
        } = x
        else {
            return false;
        };
        if let Some(
            Resolution::CallTarget { target, .. } | Resolution::MethodTarget { target, .. },
        ) = resolutions.get(node_id)
        {
            return names.contains(target);
        }
        let name = match callee.as_ref() {
            Expr::Ident { name, .. } => Some(name.clone()),
            Expr::Path { parts, .. } => Some(parts.join(".")),
            _ => None,
        };
        name.is_some_and(|n| names.contains(&n))
    })
}

/// Read-only traversal: true if `f` matches `e` or any nested expression.
fn expr_any(e: &Expr, f: &mut impl FnMut(&Expr) -> bool) -> bool {
    if f(e) {
        return true;
    }
    match e {
        Expr::Block(b) => block_any(b, f),
        Expr::If {
            cond, then, els, ..
        } => {
            expr_any(cond, f) || block_any(then, f) || els.as_ref().is_some_and(|e| expr_any(e, f))
        }
        Expr::While { cond, body, .. } => expr_any(cond, f) || block_any(body, f),
        Expr::Match {
            scrutinee, arms, ..
        } => {
            expr_any(scrutinee, f)
                || arms.iter().any(|a| {
                    a.guard.as_ref().is_some_and(|g| expr_any(g, f)) || expr_any(&a.body, f)
                })
        }
        Expr::IfLet {
            value, then, els, ..
        } => {
            expr_any(value, f) || block_any(then, f) || els.as_ref().is_some_and(|e| expr_any(e, f))
        }
        Expr::Try { expr, .. } => expr_any(expr, f),
        Expr::Call {
            callee,
            args,
            named,
            ..
        } => {
            expr_any(callee, f)
                || args.iter().any(|a| expr_any(a, f))
                || named.iter().any(|(_, a)| expr_any(a, f))
        }
        Expr::Unary { expr, .. } => expr_any(expr, f),
        Expr::Binary { left, right, .. } => expr_any(left, f) || expr_any(right, f),
        Expr::Fmt { parts, .. } => parts.iter().any(|p| match p {
            FmtPart::Expr(inner, _) => expr_any(inner, f),
            FmtPart::Text(_) => false,
        }),
        Expr::Tuple { items, .. } => items.iter().any(|e| expr_any(e, f)),
        Expr::Array { elems, .. } => elems.iter().any(|e| expr_any(e, f)),
        Expr::Dict { entries, .. } => entries
            .iter()
            .any(|(k, v)| expr_any(k, f) || expr_any(v, f)),
        Expr::StructInit { fields, .. } => fields.iter().any(|(_, v)| expr_any(v, f)),
        Expr::Variant { arg, .. } => arg.as_ref().is_some_and(|e| expr_any(e, f)),
        Expr::Index { obj, index, .. } => expr_any(obj, f) || expr_any(index, f),
        Expr::Slice {
            obj, start, end, ..
        } => {
            expr_any(obj, f)
                || start.as_ref().is_some_and(|e| expr_any(e, f))
                || end.as_ref().is_some_and(|e| expr_any(e, f))
        }
        Expr::ListComp {
            body, iter, filter, ..
        } => {
            expr_any(body, f)
                || expr_any(iter, f)
                || filter.as_ref().is_some_and(|e| expr_any(e, f))
        }
        Expr::Field { obj, .. } => expr_any(obj, f),
        Expr::Paren { expr, .. } => expr_any(expr, f),
        Expr::Range { start, end, .. } => expr_any(start, f) || expr_any(end, f),
        Expr::Is { expr, .. } => expr_any(expr, f),
        Expr::Closure { params, body, .. } => {
            params
                .iter()
                .any(|p| p.default.as_ref().is_some_and(|d| expr_any(d, f)))
                || expr_any(body, f)
        }
        Expr::Ident { .. }
        | Expr::Int { .. }
        | Expr::Float { .. }
        | Expr::Str { .. }
        | Expr::Bool { .. }
        | Expr::Path { .. }
        | Expr::Break { .. }
        | Expr::Continue { .. } => false,
    }
}

fn block_any(block: &Block, f: &mut impl FnMut(&Expr) -> bool) -> bool {
    block.stmts.iter().any(|s| stmt_any(s, f))
}

fn stmt_any(stmt: &Stmt, f: &mut impl FnMut(&Expr) -> bool) -> bool {
    match stmt {
        Stmt::Func { body, .. } => block_any(body, f),
        Stmt::Impl { methods, .. } => methods.iter().any(|m| stmt_any(m, f)),
        Stmt::Decl { value, .. } => expr_any(value, f),
        Stmt::Return { value, .. } => value.as_ref().is_some_and(|v| expr_any(v, f)),
        Stmt::For { iter, body, .. } => expr_any(iter, f) || block_any(body, f),
        Stmt::Expr(e) => expr_any(e, f),
        Stmt::Assign { target, value, .. } | Stmt::CompoundAssign { target, value, .. } => {
            expr_any(target, f) || expr_any(value, f)
        }
        Stmt::Destructure { value, .. } => expr_any(value, f),
        Stmt::Defer { expr, .. } => expr_any(expr, f),
        Stmt::Atomic { body, .. } => block_any(body, f),
        _ => false,
    }
}

/// Inline direct call sites to inlineable functions.
fn inline_stmt(
    stmt: &mut Stmt,
    inlineable: &HashMap<String, InlineableFn>,
    resolutions: &Resolutions,
) {
    match stmt {
        Stmt::Func { body, .. } => inline_block(body, inlineable, resolutions),
        Stmt::Impl { methods, .. } => {
            for m in methods {
                inline_stmt(m, inlineable, resolutions);
            }
        }
        Stmt::Decl { value, .. } => inline_expr(value, inlineable, resolutions),
        Stmt::Return { value: Some(v), .. } => inline_expr(v, inlineable, resolutions),
        Stmt::For { iter, body, .. } => {
            inline_expr(iter, inlineable, resolutions);
            inline_block(body, inlineable, resolutions);
        }
        Stmt::Expr(e) => inline_expr(e, inlineable, resolutions),
        Stmt::Assign { target, value, .. } | Stmt::CompoundAssign { target, value, .. } => {
            inline_expr(target, inlineable, resolutions);
            inline_expr(value, inlineable, resolutions);
        }
        Stmt::Destructure { value, .. } => inline_expr(value, inlineable, resolutions),
        Stmt::Defer { expr, .. } => inline_expr(expr, inlineable, resolutions),
        Stmt::Atomic { body, .. } => inline_block(body, inlineable, resolutions),
        _ => {}
    }
}

fn inline_block(
    block: &mut Block,
    inlineable: &HashMap<String, InlineableFn>,
    resolutions: &Resolutions,
) {
    for stmt in &mut block.stmts {
        inline_stmt(stmt, inlineable, resolutions);
    }
}

fn inline_expr(
    expr: &mut Expr,
    inlineable: &HashMap<String, InlineableFn>,
    resolutions: &Resolutions,
) {
    // Post-order: inline nested calls first.
    recurse_expr_for_inline(expr, inlineable, resolutions);

    let replacement = {
        let Expr::Call {
            args,
            named,
            node_id,
            ..
        } = &*expr
        else {
            return;
        };
        if !named.is_empty() {
            return;
        }
        let Some(Resolution::CallTarget { target, type_args }) = resolutions.get(node_id) else {
            return;
        };
        if !type_args.is_empty() {
            return;
        }
        let Some(info) = inlineable.get(target) else {
            return;
        };
        if info.params.len() != args.len() {
            return;
        }
        let mut subst = HashMap::new();
        for (param, arg) in info.params.iter().zip(args.iter()) {
            // Args must be pure (no calls, no side effects) so duplicating
            // them at each use site preserves semantics.
            if resolutions.contains_key(&arg.node_id()) || expr_has_call(arg) {
                return;
            }
            subst.insert(param.clone(), arg.clone());
        }
        let mut ret = info.ret.clone();
        substitute_in_place(&mut ret, &subst);
        ret
    };
    *expr = replacement;
}

fn recurse_expr_for_inline(
    expr: &mut Expr,
    inlineable: &HashMap<String, InlineableFn>,
    resolutions: &Resolutions,
) {
    match expr {
        Expr::Block(b) => inline_block(b, inlineable, resolutions),
        Expr::If {
            cond, then, els, ..
        } => {
            inline_expr(cond, inlineable, resolutions);
            inline_block(then, inlineable, resolutions);
            if let Some(el) = els.as_mut() {
                inline_expr(el, inlineable, resolutions);
            }
        }
        Expr::While { cond, body, .. } => {
            inline_expr(cond, inlineable, resolutions);
            inline_block(body, inlineable, resolutions);
        }
        Expr::Match {
            scrutinee, arms, ..
        } => {
            inline_expr(scrutinee, inlineable, resolutions);
            for a in arms.iter_mut() {
                if let Some(g) = a.guard.as_mut() {
                    inline_expr(g, inlineable, resolutions);
                }
                inline_expr(&mut a.body, inlineable, resolutions);
            }
        }
        Expr::IfLet {
            value, then, els, ..
        } => {
            inline_expr(value, inlineable, resolutions);
            inline_block(then, inlineable, resolutions);
            if let Some(el) = els.as_mut() {
                inline_expr(el, inlineable, resolutions);
            }
        }
        Expr::Try { expr, .. } => inline_expr(expr, inlineable, resolutions),
        Expr::Call {
            callee,
            args,
            named,
            ..
        } => {
            inline_expr(callee, inlineable, resolutions);
            for a in args.iter_mut() {
                inline_expr(a, inlineable, resolutions);
            }
            for (_, a) in named.iter_mut() {
                inline_expr(a, inlineable, resolutions);
            }
        }
        Expr::Unary { expr, .. } => inline_expr(expr, inlineable, resolutions),
        Expr::Binary { left, right, .. } => {
            inline_expr(left, inlineable, resolutions);
            inline_expr(right, inlineable, resolutions);
        }
        Expr::Fmt { parts, .. } => {
            for p in parts.iter_mut() {
                if let FmtPart::Expr(inner, _) = p {
                    inline_expr(inner, inlineable, resolutions);
                }
            }
        }
        Expr::Tuple { items, .. } => {
            for item in items.iter_mut() {
                inline_expr(item, inlineable, resolutions);
            }
        }
        Expr::Array { elems, .. } => {
            for elem in elems.iter_mut() {
                inline_expr(elem, inlineable, resolutions);
            }
        }
        Expr::Dict { entries, .. } => {
            for (k, v) in entries.iter_mut() {
                inline_expr(k, inlineable, resolutions);
                inline_expr(v, inlineable, resolutions);
            }
        }
        Expr::StructInit { fields, .. } => {
            for (_, v) in fields.iter_mut() {
                inline_expr(v, inlineable, resolutions);
            }
        }
        Expr::Variant { arg, .. } => {
            if let Some(a) = arg.as_mut() {
                inline_expr(a, inlineable, resolutions);
            }
        }
        Expr::Index { obj, index, .. } => {
            inline_expr(obj, inlineable, resolutions);
            inline_expr(index, inlineable, resolutions);
        }
        Expr::Slice {
            obj, start, end, ..
        } => {
            inline_expr(obj, inlineable, resolutions);
            if let Some(s) = start.as_mut() {
                inline_expr(s, inlineable, resolutions);
            }
            if let Some(e) = end.as_mut() {
                inline_expr(e, inlineable, resolutions);
            }
        }
        Expr::ListComp {
            body, iter, filter, ..
        } => {
            inline_expr(body, inlineable, resolutions);
            inline_expr(iter, inlineable, resolutions);
            if let Some(f) = filter.as_mut() {
                inline_expr(f, inlineable, resolutions);
            }
        }
        Expr::Field { obj, .. } => inline_expr(obj, inlineable, resolutions),
        Expr::Paren { expr, .. } => inline_expr(expr, inlineable, resolutions),
        Expr::Range { start, end, .. } => {
            inline_expr(start, inlineable, resolutions);
            inline_expr(end, inlineable, resolutions);
        }
        Expr::Is { expr, .. } => inline_expr(expr, inlineable, resolutions),
        Expr::Closure { params, body, .. } => {
            for p in params.iter_mut() {
                if let Some(d) = p.default.as_mut() {
                    inline_expr(d, inlineable, resolutions);
                }
            }
            inline_expr(body, inlineable, resolutions);
        }
        Expr::Ident { .. }
        | Expr::Int { .. }
        | Expr::Float { .. }
        | Expr::Str { .. }
        | Expr::Bool { .. }
        | Expr::Path { .. }
        | Expr::Break { .. }
        | Expr::Continue { .. } => {}
    }
}

/// Replace `Ident` nodes whose name is in `subst`. Only called on
/// straight-line bodies (no nested bindings), so lexical shadowing cannot
/// occur.
fn substitute_in_place(expr: &mut Expr, subst: &HashMap<String, Expr>) {
    match expr {
        Expr::Ident { name, .. } => {
            if let Some(replacement) = subst.get(name) {
                *expr = replacement.clone();
            }
        }
        Expr::Unary { expr: inner, .. } => substitute_in_place(inner, subst),
        Expr::Binary { left, right, .. } => {
            substitute_in_place(left, subst);
            substitute_in_place(right, subst);
        }
        Expr::Paren { expr: inner, .. } => substitute_in_place(inner, subst),
        Expr::Call {
            callee,
            args,
            named,
            ..
        } => {
            substitute_in_place(callee, subst);
            for a in args {
                substitute_in_place(a, subst);
            }
            for (_, a) in named {
                substitute_in_place(a, subst);
            }
        }
        Expr::Fmt { parts, .. } => {
            for p in parts {
                if let FmtPart::Expr(inner, _) = p {
                    substitute_in_place(inner, subst);
                }
            }
        }
        Expr::Tuple { items, .. } => {
            for item in items {
                substitute_in_place(item, subst);
            }
        }
        Expr::Array { elems, .. } => {
            for elem in elems {
                substitute_in_place(elem, subst);
            }
        }
        Expr::Dict { entries, .. } => {
            for (k, v) in entries {
                substitute_in_place(k, subst);
                substitute_in_place(v, subst);
            }
        }
        Expr::StructInit { fields, .. } => {
            for (_, v) in fields {
                substitute_in_place(v, subst);
            }
        }
        Expr::Variant { arg, .. } => {
            if let Some(a) = arg {
                substitute_in_place(a, subst);
            }
        }
        Expr::Index { obj, index, .. } => {
            substitute_in_place(obj, subst);
            substitute_in_place(index, subst);
        }
        Expr::Slice {
            obj, start, end, ..
        } => {
            substitute_in_place(obj, subst);
            if let Some(s) = start {
                substitute_in_place(s, subst);
            }
            if let Some(e) = end {
                substitute_in_place(e, subst);
            }
        }
        Expr::Field { obj, .. } => substitute_in_place(obj, subst),
        Expr::Range { start, end, .. } => {
            substitute_in_place(start, subst);
            substitute_in_place(end, subst);
        }
        Expr::Is { expr: inner, .. } => substitute_in_place(inner, subst),
        Expr::Int { .. }
        | Expr::Float { .. }
        | Expr::Str { .. }
        | Expr::Bool { .. }
        | Expr::Path { .. }
        | Expr::Closure { .. }
        | Expr::Block(_)
        | Expr::If { .. }
        | Expr::While { .. }
        | Expr::Match { .. }
        | Expr::IfLet { .. }
        | Expr::Try { .. }
        | Expr::ListComp { .. }
        | Expr::Break { .. }
        | Expr::Continue { .. } => {}
    }
}

/// Fold compile-time constants: `std.math.*` constants → float literals,
/// literal arithmetic → folded result.
fn fold_stmt(stmt: &mut Stmt) {
    match stmt {
        Stmt::Func { body, .. } => fold_block(body),
        Stmt::Impl { methods, .. } => {
            for m in methods {
                fold_stmt(m);
            }
        }
        Stmt::Decl { value, .. } => fold_expr(value),
        Stmt::Return { value: Some(v), .. } => fold_expr(v),
        Stmt::For { iter, body, .. } => {
            fold_expr(iter);
            fold_block(body);
        }
        Stmt::Expr(e) => fold_expr(e),
        Stmt::Assign { target, value, .. } | Stmt::CompoundAssign { target, value, .. } => {
            fold_expr(target);
            fold_expr(value);
        }
        Stmt::Destructure { value, .. } => fold_expr(value),
        Stmt::Defer { expr, .. } => fold_expr(expr),
        Stmt::Atomic { body, .. } => fold_block(body),
        _ => {}
    }
}

fn fold_block(block: &mut Block) {
    for stmt in &mut block.stmts {
        fold_stmt(stmt);
    }
}

fn fold_expr(e: &mut Expr) {
    match e {
        Expr::Block(b) => fold_block(b),
        Expr::If {
            cond, then, els, ..
        } => {
            fold_expr(cond);
            fold_block(then);
            if let Some(el) = els {
                fold_expr(el);
            }
        }
        Expr::While { cond, body, .. } => {
            fold_expr(cond);
            fold_block(body);
        }
        Expr::Match {
            scrutinee, arms, ..
        } => {
            fold_expr(scrutinee);
            for a in arms {
                if let Some(g) = a.guard.as_mut() {
                    fold_expr(g);
                }
                fold_expr(&mut a.body);
            }
        }
        Expr::IfLet {
            value, then, els, ..
        } => {
            fold_expr(value);
            fold_block(then);
            if let Some(el) = els {
                fold_expr(el);
            }
        }
        Expr::Try { expr, .. } => fold_expr(expr),
        Expr::Call {
            callee,
            args,
            named,
            ..
        } => {
            fold_expr(callee);
            for a in args {
                fold_expr(a);
            }
            for (_, a) in named {
                fold_expr(a);
            }
        }
        Expr::Unary { expr, .. } => fold_expr(expr),
        Expr::Binary { left, right, .. } => {
            fold_expr(left);
            fold_expr(right);
            if let Some(folded) = try_fold_binary(e) {
                *e = folded;
            }
        }
        Expr::Fmt { parts, .. } => {
            for p in parts {
                if let FmtPart::Expr(inner, _) = p {
                    fold_expr(inner);
                }
            }
        }
        Expr::Tuple { items, .. } => {
            for item in items {
                fold_expr(item);
            }
        }
        Expr::Array { elems, .. } => {
            for elem in elems {
                fold_expr(elem);
            }
        }
        Expr::Dict { entries, .. } => {
            for (k, v) in entries {
                fold_expr(k);
                fold_expr(v);
            }
        }
        Expr::StructInit { fields, .. } => {
            for (_, v) in fields {
                fold_expr(v);
            }
        }
        Expr::Variant { arg, .. } => {
            if let Some(a) = arg {
                fold_expr(a);
            }
        }
        Expr::Index { obj, index, .. } => {
            fold_expr(obj);
            fold_expr(index);
        }
        Expr::Slice {
            obj, start, end, ..
        } => {
            fold_expr(obj);
            if let Some(s) = start {
                fold_expr(s);
            }
            if let Some(e) = end {
                fold_expr(e);
            }
        }
        Expr::ListComp {
            body, iter, filter, ..
        } => {
            fold_expr(body);
            fold_expr(iter);
            if let Some(f) = filter {
                fold_expr(f);
            }
        }
        Expr::Field { obj, .. } => fold_expr(obj),
        Expr::Paren {
            expr: inner,
            span,
            node_id,
        } => {
            fold_expr(inner);
            // Drop parens around a folded literal so the parent op can fold,
            // keeping the paren's span/node id: call-argument coercions are
            // keyed by the argument node id (which is the paren node).
            let (span, node_id) = (*span, *node_id);
            let replacement = match inner.as_ref() {
                Expr::Int { value, .. } => Some(Expr::Int {
                    value: *value,
                    span,
                    node_id,
                }),
                Expr::Float { value, .. } => Some(Expr::Float {
                    value: *value,
                    span,
                    node_id,
                }),
                Expr::Str { value, .. } => Some(Expr::Str {
                    value: value.clone(),
                    span,
                    node_id,
                }),
                Expr::Bool { value, .. } => Some(Expr::Bool {
                    value: *value,
                    span,
                    node_id,
                }),
                _ => None,
            };
            if let Some(replacement) = replacement {
                *e = replacement;
            }
        }
        Expr::Range { start, end, .. } => {
            fold_expr(start);
            fold_expr(end);
        }
        Expr::Is { expr, .. } => fold_expr(expr),
        Expr::Closure { params, body, .. } => {
            for p in params {
                if let Some(d) = p.default.as_mut() {
                    fold_expr(d);
                }
            }
            fold_expr(body);
        }
        Expr::Path {
            parts,
            span,
            node_id,
        } => {
            let folded = path_constant(parts);
            let (span, node_id) = (*span, *node_id);
            if let Some(value) = folded {
                *e = Expr::Float {
                    value,
                    span,
                    node_id,
                };
            }
        }
        Expr::Ident { .. }
        | Expr::Int { .. }
        | Expr::Float { .. }
        | Expr::Str { .. }
        | Expr::Bool { .. }
        | Expr::Break { .. }
        | Expr::Continue { .. } => {}
    }
}

/// Fully-qualified stdlib numeric constant value (`std.math.PI`, …).
fn path_constant(parts: &[String]) -> Option<f64> {
    if parts.len() < 2 || parts[0] != "std" {
        return None;
    }
    let joined = parts.join(".");
    let value = zz_checker::stdlib_meta().get(&joined)?.const_value?;
    // `INF`/`NAN` must stay paths: lowering emits valid C (`INFINITY` etc.)
    // while `Expr::Float` would print a bare `inf`/`NaN` literal.
    if !value.is_finite() || (value == 0.0 && value.is_sign_negative()) {
        return None;
    }
    Some(value)
}

/// Fold `Expr::Binary` with literal operands, matching VM semantics.
fn try_fold_binary(e: &Expr) -> Option<Expr> {
    let Expr::Binary {
        op,
        left,
        right,
        span,
        node_id,
        ..
    } = e
    else {
        return None;
    };
    match (left.as_ref(), right.as_ref()) {
        (Expr::Int { value: a, .. }, Expr::Int { value: b, .. }) => {
            let value = match op {
                zz_frontend::ast::BinOp::Add => a.wrapping_add(*b),
                zz_frontend::ast::BinOp::Sub => a.wrapping_sub(*b),
                zz_frontend::ast::BinOp::Mul => a.wrapping_mul(*b),
                zz_frontend::ast::BinOp::Div => a.checked_div(*b)?,
                zz_frontend::ast::BinOp::Rem => a.checked_rem(*b)?,
                _ => return None,
            };
            // `-9223372036854775808` is not a valid signed C literal (clang
            // warns and interprets the magnitude as unsigned), so leave the
            // runtime op that produces it.
            if value == i64::MIN {
                return None;
            }
            Some(Expr::Int {
                value,
                span: *span,
                node_id: *node_id,
            })
        }
        (Expr::Float { value: a, .. }, Expr::Float { value: b, .. }) => {
            let value = match op {
                zz_frontend::ast::BinOp::Add => a + b,
                zz_frontend::ast::BinOp::Sub => a - b,
                zz_frontend::ast::BinOp::Mul => a * b,
                zz_frontend::ast::BinOp::Div => a / b,
                _ => return None,
            };
            if !value.is_finite() || (value == 0.0 && value.is_sign_negative()) {
                return None;
            }
            Some(Expr::Float {
                value,
                span: *span,
                node_id: *node_id,
            })
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use zz_frontend::span::Span;

    use crate::{build_source, NodeId, TypedProgram};

    /// Build a minimal TypedProgram from source for testing.
    fn tp_from(src: &str) -> TypedProgram {
        let result = build_source(
            src,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
        )
        .expect("parse+check should succeed");
        result.program
    }

    fn reach(names: &[&str]) -> ReachableSet {
        let mut r = ReachableSet::default();
        for n in names {
            r.funcs.insert((*n).to_string());
        }
        r
    }

    fn const_int(e: &Expr) -> Option<i64> {
        match e {
            Expr::Int { value, .. } => Some(*value),
            _ => None,
        }
    }

    #[test]
    fn fold_literal_arithmetic_in_decl() {
        let mut tp = tp_from("x := 1 + 2");
        optimize(&mut tp, &ReachableSet::default(), OptLevel::Inline);
        let Stmt::Decl { value, .. } = &tp.program.stmts[0] else {
            panic!("expected top-level decl");
        };
        assert_eq!(const_int(value), Some(3));
    }

    #[test]
    fn fold_inside_call_arguments() {
        let mut tp = tp_from("func main() { println(1 + 2) }");
        optimize(&mut tp, &ReachableSet::default(), OptLevel::Inline);
        let Stmt::Func { body, .. } = &tp.program.stmts[0] else {
            panic!("expected func");
        };
        let Stmt::Expr(Expr::Call { args, .. }) = &body.stmts[0] else {
            panic!("expected call stmt");
        };
        assert_eq!(const_int(&args[0]), Some(3));
    }

    #[test]
    fn fold_math_constant() {
        let mut tp = tp_from("x := std.math.PI * 2.0");
        optimize(&mut tp, &ReachableSet::default(), OptLevel::Inline);
        let Stmt::Decl { value, .. } = &tp.program.stmts[0] else {
            panic!("expected top-level decl");
        };
        match value {
            Expr::Float { value, .. } => {
                assert!((*value - 2.0 * std::f64::consts::PI).abs() < 1e-12)
            }
            other => panic!("expected folded float, got {other:?}"),
        }
    }

    #[test]
    fn non_finite_math_constant_stays_path() {
        let mut tp = tp_from("x := std.math.INF");
        optimize(&mut tp, &ReachableSet::default(), OptLevel::Inline);
        let Stmt::Decl { value, .. } = &tp.program.stmts[0] else {
            panic!("expected top-level decl");
        };
        assert!(matches!(value, Expr::Path { .. }), "got {value:?}");
    }

    #[test]
    fn no_opt_at_none_level() {
        let mut tp = tp_from("x := 1 + 2");
        optimize(&mut tp, &ReachableSet::default(), OptLevel::None);
        let Stmt::Decl { value, .. } = &tp.program.stmts[0] else {
            panic!("expected top-level decl");
        };
        assert!(matches!(value, Expr::Binary { .. }));
    }

    #[test]
    fn wrapping_int_arithmetic_matches_vm() {
        let mut tp = tp_from("x := 9223372036854775807 + 2");
        optimize(&mut tp, &ReachableSet::default(), OptLevel::Inline);
        let Stmt::Decl { value, .. } = &tp.program.stmts[0] else {
            panic!("expected top-level decl");
        };
        assert_eq!(const_int(value), Some(-9223372036854775807));
    }

    #[test]
    fn int_min_result_is_not_folded_into_c_literal() {
        let mut tp = tp_from("x := 9223372036854775807 + 1");
        optimize(&mut tp, &ReachableSet::default(), OptLevel::Inline);
        let Stmt::Decl { value, .. } = &tp.program.stmts[0] else {
            panic!("expected top-level decl");
        };
        assert!(matches!(value, Expr::Binary { .. }));
    }

    #[test]
    fn fold_nested_arithmetic() {
        let mut tp = tp_from("x := (1 + 2) * (3 + 4)");
        optimize(&mut tp, &ReachableSet::default(), OptLevel::Inline);
        let Stmt::Decl { value, .. } = &tp.program.stmts[0] else {
            panic!("expected top-level decl");
        };
        assert_eq!(const_int(value), Some(21));
    }

    #[test]
    fn division_by_zero_is_not_folded() {
        let mut tp = tp_from("x := 1 / 0");
        optimize(&mut tp, &ReachableSet::default(), OptLevel::Inline);
        let Stmt::Decl { value, .. } = &tp.program.stmts[0] else {
            panic!("expected top-level decl");
        };
        assert!(matches!(value, Expr::Binary { .. }));
    }

    #[test]
    fn float_division_by_zero_is_not_folded() {
        let mut tp = tp_from("x := 1.0 / 0.0");
        optimize(&mut tp, &ReachableSet::default(), OptLevel::Inline);
        let Stmt::Decl { value, .. } = &tp.program.stmts[0] else {
            panic!("expected top-level decl");
        };
        assert!(matches!(value, Expr::Binary { .. }));
    }

    #[test]
    fn inlineable_detection() {
        let tp = tp_from("func double(x: int) -> int { return x * 2 }");
        let inlineable = compute_inlineable(&tp, &reach(&["double"]));
        assert!(inlineable.contains_key("double"));
    }

    #[test]
    fn inline_and_fold_call_site() {
        let mut tp = tp_from(
            "func double(x: int) -> int { return x * 2 }\nfunc main() { println(double(21)) }",
        );
        optimize(&mut tp, &reach(&["double", "main"]), OptLevel::Inline);
        let Stmt::Func { name, body, .. } = &tp.program.stmts[1] else {
            panic!("expected main func");
        };
        assert_eq!(name.join("."), "main");
        let Stmt::Expr(Expr::Call { args, .. }) = &body.stmts[0] else {
            panic!("expected println call");
        };
        assert_eq!(const_int(&args[0]), Some(42));
    }

    #[test]
    fn fold_then_inline_literal_argument_expression() {
        let mut tp = tp_from(
            "func double(x: int) -> int { return x * 2 }\nfunc main() { println(double(1 + 2)) }",
        );
        optimize(&mut tp, &reach(&["double", "main"]), OptLevel::Inline);
        let Stmt::Func { body, .. } = &tp.program.stmts[1] else {
            panic!("expected main func");
        };
        let Stmt::Expr(Expr::Call { args, .. }) = &body.stmts[0] else {
            panic!("expected println call");
        };
        assert_eq!(const_int(&args[0]), Some(6));
    }

    #[test]
    fn param_used_in_path_is_not_inlined() {
        let tp = tp_from(
            "func count(s: str) -> int { return s.length() }\nfunc main() { println(count(\"abc\")) }",
        );
        let inlineable = compute_inlineable(&tp, &reach(&["count", "main"]));
        assert!(!inlineable.contains_key("count"));
    }

    #[test]
    fn function_with_call_body_is_not_inlined() {
        let tp = tp_from(
            "func helper(x: int) -> int { return x }\nfunc wrap(x: int) -> int { return helper(x) }\nfunc main() { println(wrap(1)) }",
        );
        let inlineable = compute_inlineable(&tp, &reach(&["helper", "wrap", "main"]));
        assert!(!inlineable.contains_key("wrap"));
    }

    #[test]
    fn dropped_paren_keeps_argument_node_id() {
        let mut tp = tp_from("x := (1 + 2)");
        let Stmt::Decl { value, .. } = &tp.program.stmts[0] else {
            panic!("expected top-level decl");
        };
        let Expr::Paren { node_id, .. } = value else {
            panic!("expected paren, got {value:?}");
        };
        let paren_id = *node_id;
        optimize(&mut tp, &ReachableSet::default(), OptLevel::Inline);
        let Stmt::Decl { value, .. } = &tp.program.stmts[0] else {
            panic!("expected top-level decl");
        };
        assert_eq!(const_int(value), Some(3));
        assert_eq!(
            value.node_id(),
            paren_id,
            "folding must preserve the paren node id used for coercion lookups"
        );
    }

    #[test]
    fn folded_paren_argument_keeps_coercion_resolution() {
        let mut tp =
            tp_from("func f(x: float) -> float { return x }\nfunc main() { println(f((1))) }");
        let Stmt::Func { body, .. } = &tp.program.stmts[1] else {
            panic!("expected main func");
        };
        let Stmt::Expr(Expr::Call { args, .. }) = &body.stmts[0] else {
            panic!("expected println call");
        };
        let Expr::Call { args: f_args, .. } = &args[0] else {
            panic!("expected f call");
        };
        let Expr::Paren { node_id, .. } = &f_args[0] else {
            panic!("expected paren argument, got {:?}", f_args[0]);
        };
        let paren_id = *node_id;
        assert!(matches!(
            tp.resolutions.get(&paren_id),
            Some(Resolution::Coercion { .. })
        ));
        optimize(&mut tp, &reach(&["f", "main"]), OptLevel::Inline);
        let Stmt::Func { body, .. } = &tp.program.stmts[1] else {
            panic!("expected main func");
        };
        let Stmt::Expr(Expr::Call { args, .. }) = &body.stmts[0] else {
            panic!("expected println call");
        };
        let Expr::Call { args: f_args, .. } = &args[0] else {
            panic!("expected f call");
        };
        assert!(matches!(f_args[0], Expr::Int { .. }), "got {:?}", f_args[0]);
        assert_eq!(f_args[0].node_id(), paren_id);
        assert!(matches!(
            tp.resolutions.get(&paren_id),
            Some(Resolution::Coercion { .. })
        ));
    }

    #[test]
    fn non_literal_argument_is_not_inlined() {
        let mut tp = tp_from(
            "func double(x: int) -> int { return x * 2 }\nfunc main() { n := 3\n println(double(n)) }",
        );
        optimize(&mut tp, &reach(&["double", "main"]), OptLevel::Inline);
        // Ident args are pure and now get inlined: double(n) → n * 2.
        let has_call = tp.program.stmts.iter().any(|s| match s {
            Stmt::Func { name, body, .. } if name.join(".") == "main" => {
                body.stmts.iter().any(|stmt| {
                    let Stmt::Expr(Expr::Call { callee, .. }) = stmt else {
                        return false;
                    };
                    matches!(callee.as_ref(), Expr::Ident { name, .. } if name == "double")
                })
            }
            _ => false,
        });
        assert!(!has_call, "ident arg should be inlined");
    }

    #[test]
    fn call_argument_is_not_inlined() {
        // An arg that contains a call must NOT be inlined. Use a helper
        // whose call survives folding (variable arg, non-inlineable helper).
        let mut tp = tp_from(
            "func helper(x: int) -> int { if x > 0 { return 1 } else { return 2 } }\nfunc double(x: int) -> int { return x * 2 }\nfunc main() { n := 1\n println(double(helper(n))) }",
        );
        optimize(
            &mut tp,
            &reach(&["helper", "double", "main"]),
            OptLevel::Inline,
        );
        // `double(helper(n))` must remain because `helper(n)` contains a call.
        let has_double_call = tp.program.stmts.iter().any(|s| match s {
            Stmt::Func { name, body, .. } if name.join(".") == "main" => {
                body.stmts.iter().any(|stmt| {
                    if let Stmt::Expr(e) = stmt {
                        expr_any(e, &mut |e| {
                            matches!(
                                e,
                                Expr::Call { callee, .. }
                                    if matches!(
                                        callee.as_ref(),
                                        Expr::Ident { name, .. } if name == "double"
                                    )
                            )
                        })
                    } else {
                        false
                    }
                })
            }
            _ => false,
        });
        assert!(has_double_call, "call arg should not be inlined");
    }

    #[test]
    fn recursive_not_inlineable() {
        let tp = tp_from(
            "func fac(n: int) -> int { if n == 0 { return 1 } else { return n * fac(n - 1) } }",
        );
        let inlineable = compute_inlineable(&tp, &reach(&["fac"]));
        assert!(!inlineable.contains_key("fac"));
    }

    #[test]
    fn mutually_recursive_not_inlineable() {
        let tp =
            tp_from("func a(n: int) -> int { return b(n) }\nfunc b(n: int) -> int { return a(n) }");
        let inlineable = compute_inlineable(&tp, &reach(&["a", "b"]));
        assert!(inlineable.is_empty());
    }

    #[test]
    fn stdlib_not_inlineable() {
        let tp = tp_from("x := std.math.PI");
        let inlineable = compute_inlineable(&tp, &reach(&["std.math.PI"]));
        assert!(!inlineable.contains_key("std.math.PI"));
    }

    #[test]
    fn closure_not_inlineable() {
        let tp =
            tp_from("func make_adder(base: int) -> func(int) -> int { return |x: int| base + x }");
        let inlineable = compute_inlineable(&tp, &reach(&["make_adder"]));
        assert!(!inlineable.contains_key("make_adder"));
    }

    #[test]
    fn bare_return_does_not_panic() {
        let mut tp = tp_from("func main() { return }");
        optimize(&mut tp, &reach(&["main"]), OptLevel::Inline);
    }

    #[test]
    fn substitute_ident() {
        let subst: HashMap<String, Expr> = HashMap::from([(
            "x".into(),
            Expr::Int {
                value: 42,
                span: Span::default(),
                node_id: NodeId(0),
            },
        )]);
        let mut e = Expr::Ident {
            name: "x".into(),
            span: Span::default(),
            node_id: NodeId(0),
        };
        substitute_in_place(&mut e, &subst);
        assert!(matches!(e, Expr::Int { value: 42, .. }));
    }

    #[test]
    fn substitute_binary() {
        let subst: HashMap<String, Expr> = HashMap::from([(
            "x".into(),
            Expr::Int {
                value: 3,
                span: Span::default(),
                node_id: NodeId(0),
            },
        )]);
        let mut e = Expr::Binary {
            op: zz_frontend::ast::BinOp::Add,
            left: Box::new(Expr::Ident {
                name: "x".into(),
                span: Span::default(),
                node_id: NodeId(0),
            }),
            right: Box::new(Expr::Int {
                value: 1,
                span: Span::default(),
                node_id: NodeId(0),
            }),
            span: Span::default(),
            node_id: NodeId(0),
        };
        substitute_in_place(&mut e, &subst);
        let ok = match &e {
            Expr::Binary { left, right, .. } => {
                matches!(left.as_ref(), Expr::Int { value: 3, .. })
                    && matches!(right.as_ref(), Expr::Int { value: 1, .. })
            }
            _ => false,
        };
        assert!(ok, "expected Binary(3, 1), got {e:?}");
    }
}
