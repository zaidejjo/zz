//! Middle-end optimizer (opt-in `--optimize`).
//!
//! Conservative, correctness-first HIR passes run after DCE and before C
//! lowering. A disabled pass returns the program unchanged, so `--optimize`
//! can never turn a previously-passing program into a failing one.
//!
//! - Inline small reachable functions (body <= `INLINE_BODY_LIMIT`
//!   expressions, non-recursive, no closures). One level deep: calls inside
//!   an inlined body are left for a later pass, which keeps the pass
//!   terminating and easy to reason about.
//! - Constant-propagate `std.math.*` constants (`PI`, `E`, `TAU`, …) to
//!   float literals (values mirror `zz_lower::math_const_c_literal`).
//!
//! Substitution preserves types because call-site arguments are already
//! type-checked against the formal parameter types, so inlining cannot
//! introduce a type error.

use std::collections::{HashMap, HashSet};

use zz_frontend::ast::{Block, Expr, MatchArm, Stmt};

use crate::callgraph::{build_callgraph, CallGraph};
use crate::TypedProgram;

/// Max body size (expression count) for a function to be inlined.
const INLINE_BODY_LIMIT: usize = 8;

/// Optimize `tp` when `enabled`; otherwise return it unchanged.
pub fn optimize(tp: &TypedProgram, enabled: bool) -> TypedProgram {
    if !enabled {
        return tp.clone();
    }
    let tp = math_const_propagate(tp);
    inline_small_functions(&tp)
}

/// Mirrors `zz_lower::math_const_c_literal`.
fn math_constant_value(parts: &[String]) -> Option<f64> {
    let name = if parts.len() == 2 && parts[0] == "math" {
        parts[1].as_str()
    } else if parts.len() == 3 && parts[0] == "std" && parts[1] == "math" {
        parts[2].as_str()
    } else {
        return None;
    };
    match name {
        "PI" => Some(std::f64::consts::PI),
        "E" => Some(std::f64::consts::E),
        "TAU" => Some(std::f64::consts::TAU),
        "SQRT_2" => Some(std::f64::consts::SQRT_2),
        "SQRT_1_2" => Some(std::f64::consts::FRAC_1_SQRT_2),
        "LN_2" => Some(std::f64::consts::LN_2),
        "LN_10" => Some(std::f64::consts::LN_10),
        "LOG10_E" => Some(std::f64::consts::LOG10_E),
        "LOG2_E" => Some(std::f64::consts::LOG2_E),
        "INF" => Some(f64::INFINITY),
        "NAN" => Some(f64::NAN),
        _ => None,
    }
}

/// Rewrite every `std.math.<const>` / `math.<const>` path to a float
/// literal.
fn math_const_propagate(tp: &TypedProgram) -> TypedProgram {
    let stmts: Vec<Stmt> = tp.stmts().iter().map(rewrite_stmt_math).collect();
    TypedProgram {
        program: zz_frontend::ast::Program {
            stmts,
            span: tp.program.span,
        },
        ..tp.clone()
    }
}

fn rewrite_stmt_math(s: &Stmt) -> Stmt {
    match s {
        Stmt::Decl {
            ty,
            name,
            value,
            span,
            pub_,
            is_const,
            is_state,
            node_id,
        } => Stmt::Decl {
            ty: ty.clone(),
            name: name.clone(),
            value: rewrite_expr_math(value),
            span: *span,
            pub_: *pub_,
            is_const: *is_const,
            is_state: *is_state,
            node_id: *node_id,
        },
        Stmt::Return {
            value,
            span,
            node_id,
        } => Stmt::Return {
            value: value.as_ref().map(rewrite_expr_math),
            span: *span,
            node_id: *node_id,
        },
        Stmt::Expr(e) => Stmt::Expr(rewrite_expr_math(e)),
        Stmt::For {
            vars,
            iter,
            body,
            span,
            node_id,
        } => Stmt::For {
            vars: vars.clone(),
            iter: Box::new(rewrite_expr_math(iter)),
            body: rewrite_block_math(body),
            span: *span,
            node_id: *node_id,
        },
        _ => s.clone(),
    }
}

fn rewrite_block_math(b: &Block) -> Block {
    Block {
        stmts: b.stmts.iter().map(rewrite_stmt_math).collect(),
        ..b.clone()
    }
}

fn rewrite_expr_math(e: &Expr) -> Expr {
    match e {
        Expr::Path {
            parts,
            span,
            node_id,
        } => {
            if let Some(value) = math_constant_value(parts) {
                return Expr::Float {
                    value,
                    span: *span,
                    node_id: *node_id,
                };
            }
            Expr::Path {
                parts: parts.clone(),
                span: *span,
                node_id: *node_id,
            }
        }
        Expr::Paren {
            expr,
            span,
            node_id,
        } => Expr::Paren {
            expr: Box::new(rewrite_expr_math(expr)),
            span: *span,
            node_id: *node_id,
        },
        Expr::Unary {
            op,
            expr,
            span,
            node_id,
        } => Expr::Unary {
            op: *op,
            expr: Box::new(rewrite_expr_math(expr)),
            span: *span,
            node_id: *node_id,
        },
        Expr::Binary {
            op,
            left,
            right,
            span,
            node_id,
        } => Expr::Binary {
            op: *op,
            left: Box::new(rewrite_expr_math(left)),
            right: Box::new(rewrite_expr_math(right)),
            span: *span,
            node_id: *node_id,
        },
        Expr::Call {
            callee,
            args,
            named,
            span,
            node_id,
        } => Expr::Call {
            callee: Box::new(rewrite_expr_math(callee)),
            args: args.iter().map(rewrite_expr_math).collect(),
            named: named
                .iter()
                .map(|(i, a)| (i.clone(), rewrite_expr_math(a)))
                .collect(),
            span: *span,
            node_id: *node_id,
        },
        Expr::If {
            cond,
            then,
            els,
            span,
            node_id,
        } => Expr::If {
            cond: Box::new(rewrite_expr_math(cond)),
            then: rewrite_block_math(then),
            els: els.as_ref().map(|e| Box::new(rewrite_expr_math(e))),
            span: *span,
            node_id: *node_id,
        },
        Expr::Match {
            scrutinee,
            arms,
            span,
            node_id,
        } => Expr::Match {
            scrutinee: Box::new(rewrite_expr_math(scrutinee)),
            arms: arms
                .iter()
                .map(|arm| MatchArm {
                    guard: arm.guard.as_ref().map(rewrite_expr_math),
                    body: rewrite_expr_math(&arm.body),
                    ..arm.clone()
                })
                .collect(),
            span: *span,
            node_id: *node_id,
        },
        Expr::Block(block) => Expr::Block(rewrite_block_math(block)),
        Expr::Closure {
            params,
            ret_ty,
            body,
            span,
            node_id,
        } => Expr::Closure {
            params: params.clone(),
            ret_ty: ret_ty.clone(),
            body: Box::new(rewrite_expr_math(body)),
            span: *span,
            node_id: *node_id,
        },
        Expr::Tuple {
            items,
            span,
            node_id,
        } => Expr::Tuple {
            items: items.iter().map(rewrite_expr_math).collect(),
            span: *span,
            node_id: *node_id,
        },
        Expr::Array {
            elems,
            span,
            node_id,
        } => Expr::Array {
            elems: elems.iter().map(rewrite_expr_math).collect(),
            span: *span,
            node_id: *node_id,
        },
        Expr::Dict {
            entries,
            span,
            node_id,
        } => Expr::Dict {
            entries: entries
                .iter()
                .map(|(k, v)| (rewrite_expr_math(k), rewrite_expr_math(v)))
                .collect(),
            span: *span,
            node_id: *node_id,
        },
        Expr::Field {
            obj,
            name,
            span,
            node_id,
        } => Expr::Field {
            obj: Box::new(rewrite_expr_math(obj)),
            name: name.clone(),
            span: *span,
            node_id: *node_id,
        },
        Expr::Index {
            obj,
            index,
            span,
            node_id,
        } => Expr::Index {
            obj: Box::new(rewrite_expr_math(obj)),
            index: Box::new(rewrite_expr_math(index)),
            span: *span,
            node_id: *node_id,
        },
        Expr::Slice {
            obj,
            start,
            end,
            span,
            node_id,
        } => Expr::Slice {
            obj: Box::new(rewrite_expr_math(obj)),
            start: start.as_ref().map(|b| Box::new(rewrite_expr_math(b))),
            end: end.as_ref().map(|b| Box::new(rewrite_expr_math(b))),
            span: *span,
            node_id: *node_id,
        },
        Expr::Range {
            start,
            end,
            span,
            node_id,
        } => Expr::Range {
            start: Box::new(rewrite_expr_math(start)),
            end: Box::new(rewrite_expr_math(end)),
            span: *span,
            node_id: *node_id,
        },
        Expr::StructInit {
            name,
            fields,
            span,
            node_id,
        } => Expr::StructInit {
            name: name.clone(),
            fields: fields
                .iter()
                .map(|(n, v)| (n.clone(), rewrite_expr_math(v)))
                .collect(),
            span: *span,
            node_id: *node_id,
        },
        Expr::IfLet {
            pat,
            value,
            then,
            els,
            span,
            node_id,
        } => Expr::IfLet {
            pat: pat.clone(),
            value: Box::new(rewrite_expr_math(value)),
            then: rewrite_block_math(then),
            els: els.as_ref().map(|e| Box::new(rewrite_expr_math(e))),
            span: *span,
            node_id: *node_id,
        },
        Expr::Is {
            expr,
            ty,
            span,
            node_id,
        } => Expr::Is {
            expr: Box::new(rewrite_expr_math(expr)),
            ty: ty.clone(),
            span: *span,
            node_id: *node_id,
        },
        Expr::Try {
            expr,
            span,
            node_id,
        } => Expr::Try {
            expr: Box::new(rewrite_expr_math(expr)),
            span: *span,
            node_id: *node_id,
        },
        Expr::Fmt {
            parts,
            span,
            node_id,
        } => Expr::Fmt {
            parts: parts
                .iter()
                .map(|p| match p {
                    zz_frontend::ast::FmtPart::Expr(inner, spec) => {
                        zz_frontend::ast::FmtPart::Expr(
                            Box::new(rewrite_expr_math(inner)),
                            spec.clone(),
                        )
                    }
                    other => other.clone(),
                })
                .collect(),
            span: *span,
            node_id: *node_id,
        },
        Expr::Variant {
            name,
            arg,
            span,
            node_id,
        } => Expr::Variant {
            name: name.clone(),
            arg: arg.as_ref().map(|b| Box::new(rewrite_expr_math(b))),
            span: *span,
            node_id: *node_id,
        },
        Expr::Int { .. }
        | Expr::Float { .. }
        | Expr::Str { .. }
        | Expr::Bool { .. }
        | Expr::Ident { .. } => e.clone(),
        _ => e.clone(),
    }
}

/// Inline eligible small functions into their callers (one level deep).
fn inline_small_functions(tp: &TypedProgram) -> TypedProgram {
    let cg = build_callgraph(tp);
    let recursive = recursive_funcs(&cg);
    let stmts: Vec<Stmt> = tp
        .stmts()
        .iter()
        .map(|s| inline_stmt(s, tp, &recursive))
        .collect();
    TypedProgram {
        program: zz_frontend::ast::Program {
            stmts,
            span: tp.program.span,
        },
        ..tp.clone()
    }
}

/// Names of functions whose call graph reaches themselves (recursive).
fn recursive_funcs(cg: &CallGraph) -> HashSet<String> {
    cg.defined
        .iter()
        .filter(|fname| reaches_self(cg, fname))
        .cloned()
        .collect()
}

/// Whether `fname`'s call graph reaches `fname` itself.
fn reaches_self(cg: &CallGraph, fname: &str) -> bool {
    let mut stack: Vec<String> = cg
        .edges
        .get(fname)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .collect();
    let mut seen = HashSet::new();
    while let Some(cur) = stack.pop() {
        if cur == fname {
            return true;
        }
        if !seen.insert(cur.clone()) {
            continue;
        }
        stack.extend(cg.edges.get(&cur).cloned().unwrap_or_default());
    }
    false
}

fn inline_stmt(s: &Stmt, tp: &TypedProgram, recursive: &HashSet<String>) -> Stmt {
    match s {
        Stmt::Decl {
            ty,
            name,
            value,
            span,
            pub_,
            is_const,
            is_state,
            node_id,
        } => Stmt::Decl {
            ty: ty.clone(),
            name: name.clone(),
            value: inline_expr(value, tp, recursive),
            span: *span,
            pub_: *pub_,
            is_const: *is_const,
            is_state: *is_state,
            node_id: *node_id,
        },
        Stmt::Return {
            value,
            span,
            node_id,
        } => Stmt::Return {
            value: value.as_ref().map(|v| inline_expr(v, tp, recursive)),
            span: *span,
            node_id: *node_id,
        },
        Stmt::Expr(e) => Stmt::Expr(inline_expr(e, tp, recursive)),
        Stmt::For {
            vars,
            iter,
            body,
            span,
            node_id,
        } => Stmt::For {
            vars: vars.clone(),
            iter: Box::new(inline_expr(iter, tp, recursive)),
            body: inline_block(body, tp, recursive),
            span: *span,
            node_id: *node_id,
        },
        Stmt::Func {
            name,
            generics,
            params,
            ret,
            body,
            span,
            pub_,
            decorators,
            node_id,
        } => Stmt::Func {
            name: name.clone(),
            generics: generics.clone(),
            params: params.clone(),
            ret: ret.clone(),
            body: inline_block(body, tp, recursive),
            span: *span,
            pub_: *pub_,
            decorators: decorators.clone(),
            node_id: *node_id,
        },
        Stmt::Defer {
            expr,
            span,
            node_id,
        } => Stmt::Defer {
            expr: Box::new(inline_expr(expr, tp, recursive)),
            span: *span,
            node_id: *node_id,
        },
        Stmt::Atomic {
            body,
            span,
            node_id,
        } => Stmt::Atomic {
            body: inline_block(body, tp, recursive),
            span: *span,
            node_id: *node_id,
        },
        Stmt::Assign {
            target,
            value,
            span,
            node_id,
        } => Stmt::Assign {
            target: inline_expr(target, tp, recursive),
            value: inline_expr(value, tp, recursive),
            span: *span,
            node_id: *node_id,
        },
        Stmt::CompoundAssign {
            target,
            op,
            value,
            span,
            node_id,
        } => Stmt::CompoundAssign {
            target: inline_expr(target, tp, recursive),
            op: *op,
            value: inline_expr(value, tp, recursive),
            span: *span,
            node_id: *node_id,
        },
        Stmt::Destructure {
            pat,
            value,
            span,
            node_id,
        } => Stmt::Destructure {
            pat: pat.clone(),
            value: inline_expr(value, tp, recursive),
            span: *span,
            node_id: *node_id,
        },
        _ => s.clone(),
    }
}

fn inline_block(b: &Block, tp: &TypedProgram, recursive: &HashSet<String>) -> Block {
    Block {
        stmts: b
            .stmts
            .iter()
            .map(|s| inline_stmt(s, tp, recursive))
            .collect(),
        ..b.clone()
    }
}

/// Recurse into all child expressions, then try to inline this expression
/// if it is a call to an eligible small function.
fn inline_expr(e: &Expr, tp: &TypedProgram, recursive: &HashSet<String>) -> Expr {
    let e = inline_expr_children(e, tp, recursive);
    maybe_inline_call(&e, tp, recursive)
}

fn inline_expr_children(e: &Expr, tp: &TypedProgram, recursive: &HashSet<String>) -> Expr {
    match e {
        Expr::Paren {
            expr,
            span,
            node_id,
        } => Expr::Paren {
            expr: Box::new(inline_expr(expr, tp, recursive)),
            span: *span,
            node_id: *node_id,
        },
        Expr::Unary {
            op,
            expr,
            span,
            node_id,
        } => Expr::Unary {
            op: *op,
            expr: Box::new(inline_expr(expr, tp, recursive)),
            span: *span,
            node_id: *node_id,
        },
        Expr::Binary {
            op,
            left,
            right,
            span,
            node_id,
        } => Expr::Binary {
            op: *op,
            left: Box::new(inline_expr(left, tp, recursive)),
            right: Box::new(inline_expr(right, tp, recursive)),
            span: *span,
            node_id: *node_id,
        },
        Expr::Call {
            callee,
            args,
            named,
            span,
            node_id,
        } => Expr::Call {
            callee: Box::new(inline_expr(callee, tp, recursive)),
            args: args.iter().map(|a| inline_expr(a, tp, recursive)).collect(),
            named: named
                .iter()
                .map(|(i, a)| (i.clone(), inline_expr(a, tp, recursive)))
                .collect(),
            span: *span,
            node_id: *node_id,
        },
        Expr::If {
            cond,
            then,
            els,
            span,
            node_id,
        } => Expr::If {
            cond: Box::new(inline_expr(cond, tp, recursive)),
            then: inline_block(then, tp, recursive),
            els: els
                .as_ref()
                .map(|e| Box::new(inline_expr(e, tp, recursive))),
            span: *span,
            node_id: *node_id,
        },
        Expr::Match {
            scrutinee,
            arms,
            span,
            node_id,
        } => Expr::Match {
            scrutinee: Box::new(inline_expr(scrutinee, tp, recursive)),
            arms: arms
                .iter()
                .map(|arm| MatchArm {
                    guard: arm.guard.as_ref().map(|g| inline_expr(g, tp, recursive)),
                    body: inline_expr(&arm.body, tp, recursive),
                    ..arm.clone()
                })
                .collect(),
            span: *span,
            node_id: *node_id,
        },
        Expr::Block(block) => Expr::Block(inline_block(block, tp, recursive)),
        Expr::Closure {
            params,
            ret_ty,
            body,
            span,
            node_id,
        } => Expr::Closure {
            params: params.clone(),
            ret_ty: ret_ty.clone(),
            body: Box::new(inline_expr(body, tp, recursive)),
            span: *span,
            node_id: *node_id,
        },
        Expr::Tuple {
            items,
            span,
            node_id,
        } => Expr::Tuple {
            items: items
                .iter()
                .map(|a| inline_expr(a, tp, recursive))
                .collect(),
            span: *span,
            node_id: *node_id,
        },
        Expr::Array {
            elems,
            span,
            node_id,
        } => Expr::Array {
            elems: elems
                .iter()
                .map(|a| inline_expr(a, tp, recursive))
                .collect(),
            span: *span,
            node_id: *node_id,
        },
        Expr::Dict {
            entries,
            span,
            node_id,
        } => Expr::Dict {
            entries: entries
                .iter()
                .map(|(k, v)| (inline_expr(k, tp, recursive), inline_expr(v, tp, recursive)))
                .collect(),
            span: *span,
            node_id: *node_id,
        },
        Expr::Field {
            obj,
            name,
            span,
            node_id,
        } => Expr::Field {
            obj: Box::new(inline_expr(obj, tp, recursive)),
            name: name.clone(),
            span: *span,
            node_id: *node_id,
        },
        Expr::Index {
            obj,
            index,
            span,
            node_id,
        } => Expr::Index {
            obj: Box::new(inline_expr(obj, tp, recursive)),
            index: Box::new(inline_expr(index, tp, recursive)),
            span: *span,
            node_id: *node_id,
        },
        Expr::Slice {
            obj,
            start,
            end,
            span,
            node_id,
        } => Expr::Slice {
            obj: Box::new(inline_expr(obj, tp, recursive)),
            start: start
                .as_ref()
                .map(|s| Box::new(inline_expr(s, tp, recursive))),
            end: end
                .as_ref()
                .map(|s| Box::new(inline_expr(s, tp, recursive))),
            span: *span,
            node_id: *node_id,
        },
        Expr::Range {
            start,
            end,
            span,
            node_id,
        } => Expr::Range {
            start: Box::new(inline_expr(start, tp, recursive)),
            end: Box::new(inline_expr(end, tp, recursive)),
            span: *span,
            node_id: *node_id,
        },
        Expr::StructInit {
            name,
            fields,
            span,
            node_id,
        } => Expr::StructInit {
            name: name.clone(),
            fields: fields
                .iter()
                .map(|(n, v)| (n.clone(), inline_expr(v, tp, recursive)))
                .collect(),
            span: *span,
            node_id: *node_id,
        },
        Expr::IfLet {
            pat,
            value,
            then,
            els,
            span,
            node_id,
        } => Expr::IfLet {
            pat: pat.clone(),
            value: Box::new(inline_expr(value, tp, recursive)),
            then: inline_block(then, tp, recursive),
            els: els
                .as_ref()
                .map(|e| Box::new(inline_expr(e, tp, recursive))),
            span: *span,
            node_id: *node_id,
        },
        Expr::Is {
            expr,
            ty,
            span,
            node_id,
        } => Expr::Is {
            expr: Box::new(inline_expr(expr, tp, recursive)),
            ty: ty.clone(),
            span: *span,
            node_id: *node_id,
        },
        Expr::Try {
            expr,
            span,
            node_id,
        } => Expr::Try {
            expr: Box::new(inline_expr(expr, tp, recursive)),
            span: *span,
            node_id: *node_id,
        },
        Expr::Fmt {
            parts,
            span,
            node_id,
        } => Expr::Fmt {
            parts: parts
                .iter()
                .map(|p| match p {
                    zz_frontend::ast::FmtPart::Expr(inner, spec) => {
                        zz_frontend::ast::FmtPart::Expr(
                            Box::new(inline_expr(inner, tp, recursive)),
                            spec.clone(),
                        )
                    }
                    other => other.clone(),
                })
                .collect(),
            span: *span,
            node_id: *node_id,
        },
        Expr::Variant {
            name,
            arg,
            span,
            node_id,
        } => Expr::Variant {
            name: name.clone(),
            arg: arg
                .as_ref()
                .map(|a| Box::new(inline_expr(a, tp, recursive))),
            span: *span,
            node_id: *node_id,
        },
        Expr::Int { .. }
        | Expr::Float { .. }
        | Expr::Str { .. }
        | Expr::Bool { .. }
        | Expr::Ident { .. }
        | Expr::Path { .. } => e.clone(),
        _ => e.clone(),
    }
}

/// If `e` is a call to an eligible small function, return the callee's body
/// return expression with formal parameters substituted by the
/// call-site arguments. Otherwise return `e` unchanged.
fn maybe_inline_call(e: &Expr, tp: &TypedProgram, recursive: &HashSet<String>) -> Expr {
    let Expr::Call {
        callee,
        args,
        named,
        ..
    } = e
    else {
        return e.clone();
    };
    if !named.is_empty() {
        return e.clone();
    }
    let callee_name = match callee.as_ref() {
        Expr::Ident { name, .. } => Some(name.clone()),
        Expr::Path { parts, .. } if parts.len() == 1 => Some(parts[0].clone()),
        _ => None,
    };
    let Some(callee_name) = callee_name else {
        return e.clone();
    };
    // Only inline user functions with a ZZ body.
    let Some(sig) = tp.funcs.get(&callee_name) else {
        return e.clone();
    };
    if sig.is_extern || !sig.generics.is_empty() || recursive.contains(&callee_name) {
        return e.clone();
    }
    let Some((params, body)) = find_body(tp, &callee_name) else {
        return e.clone();
    };
    if params.len() != args.len() {
        return e.clone();
    }
    if count_exprs_in_block(body) > INLINE_BODY_LIMIT {
        return e.clone();
    }
    if block_has_closure(body) {
        return e.clone();
    }
    let Some(body_value) = body_return_value(body) else {
        return e.clone();
    };
    let mut subst: HashMap<String, &Expr> = HashMap::new();
    for (param, arg) in params.iter().zip(args.iter()) {
        subst.insert(param.name.name.clone(), arg);
    }
    substitute_expr(body_value, &subst)
}

/// Find a top-level function body by ZZ name.
fn find_body<'a>(
    tp: &'a TypedProgram,
    fname: &str,
) -> Option<(&'a [zz_frontend::ast::Param], &'a Block)> {
    for stmt in tp.stmts() {
        if let Stmt::Func {
            name, params, body, ..
        } = stmt
        {
            if name.join(".") == fname {
                return Some((params, body));
            }
        }
    }
    None
}

/// The expression a block returns: its last `Stmt::Expr(e)` or
/// `Stmt::Return { value: Some(e) }`, else `None`.
fn body_return_value(block: &Block) -> Option<&Expr> {
    let mut last: Option<&Expr> = None;
    for s in &block.stmts {
        match s {
            Stmt::Expr(e) => last = Some(e),
            Stmt::Return { value, .. } => last = value.as_ref(),
            _ => {}
        }
    }
    last
}

/// Count expressions in a block (recursively).
fn count_exprs_in_block(block: &Block) -> usize {
    block.stmts.iter().map(count_exprs_in_stmt).sum()
}

fn count_exprs_in_stmt(stmt: &Stmt) -> usize {
    match stmt {
        Stmt::Decl { value, .. } => 1 + count_exprs_in_expr(value),
        Stmt::Expr(e) => 1 + count_exprs_in_expr(e),
        Stmt::Return { value, .. } => 1 + value.as_ref().map_or(0, count_exprs_in_expr),
        Stmt::For { body, .. } => count_exprs_in_block(body),
        _ => 0,
    }
}

fn count_exprs_in_expr(e: &Expr) -> usize {
    let mut count = 1usize;
    match e {
        Expr::Binary { left, right, .. } => {
            count += count_exprs_in_expr(left) + count_exprs_in_expr(right);
        }
        Expr::Unary { expr, .. } | Expr::Paren { expr, .. } => {
            count += count_exprs_in_expr(expr);
        }
        Expr::Call { args, named, .. } => {
            for a in args {
                count += count_exprs_in_expr(a);
            }
            for (_, a) in named {
                count += count_exprs_in_expr(a);
            }
        }
        Expr::If {
            cond, then, els, ..
        } => {
            count += count_exprs_in_expr(cond);
            count += count_exprs_in_block(then);
            if let Some(el) = els {
                count += count_exprs_in_expr(el);
            }
        }
        Expr::Match {
            scrutinee, arms, ..
        } => {
            count += count_exprs_in_expr(scrutinee);
            for arm in arms {
                if let Some(g) = &arm.guard {
                    count += count_exprs_in_expr(g);
                }
                count += count_exprs_in_expr(&arm.body);
            }
        }
        Expr::Block(block) => count += count_exprs_in_block(block),
        Expr::Closure { body, .. } => count += count_exprs_in_expr(body),
        Expr::Tuple { items, .. } => {
            for it in items {
                count += count_exprs_in_expr(it);
            }
        }
        Expr::Array { elems, .. } => {
            for el in elems {
                count += count_exprs_in_expr(el);
            }
        }
        Expr::Dict { entries, .. } => {
            for (k, v) in entries {
                count += count_exprs_in_expr(k);
                count += count_exprs_in_expr(v);
            }
        }
        Expr::Field { obj, .. } => count += count_exprs_in_expr(obj),
        Expr::Index { obj, index, .. } => {
            count += count_exprs_in_expr(obj);
            count += count_exprs_in_expr(index);
        }
        Expr::Slice {
            obj, start, end, ..
        } => {
            count += count_exprs_in_expr(obj);
            if let Some(s) = start {
                count += count_exprs_in_expr(s);
            }
            if let Some(e) = end {
                count += count_exprs_in_expr(e);
            }
        }
        Expr::Range { start, end, .. } => {
            count += count_exprs_in_expr(start);
            count += count_exprs_in_expr(end);
        }
        Expr::Try { expr, .. } => count += count_exprs_in_expr(expr),
        Expr::Is { expr, .. } => count += count_exprs_in_expr(expr),
        Expr::IfLet {
            value, then, els, ..
        } => {
            count += count_exprs_in_expr(value);
            count += count_exprs_in_block(then);
            if let Some(el) = els {
                count += count_exprs_in_expr(el);
            }
        }
        Expr::Fmt { parts, .. } => {
            for p in parts {
                if let zz_frontend::ast::FmtPart::Expr(inner, _) = p {
                    count += count_exprs_in_expr(inner);
                }
            }
        }
        Expr::Variant { arg: Some(a), .. } => {
            count += count_exprs_in_expr(a);
        }
        Expr::Variant { arg: None, .. } => {}
        Expr::Int { .. }
        | Expr::Float { .. }
        | Expr::Str { .. }
        | Expr::Bool { .. }
        | Expr::Ident { .. }
        | Expr::Path { .. } => {}
        _ => {}
    }
    count
}

/// Whether `block` contains a closure literal (closures need an env and are
/// not inlined by this conservative pass).
fn block_has_closure(block: &Block) -> bool {
    block.stmts.iter().any(stmt_has_closure)
}

fn stmt_has_closure(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Decl { value, .. } => expr_has_closure(value),
        Stmt::Expr(e) => expr_has_closure(e),
        Stmt::Return { value, .. } => value.as_ref().is_some_and(expr_has_closure),
        Stmt::For { body, .. } => block_has_closure(body),
        _ => false,
    }
}

fn expr_has_closure(e: &Expr) -> bool {
    match e {
        Expr::Closure { .. } => true,
        Expr::Binary { left, right, .. } => expr_has_closure(left) || expr_has_closure(right),
        Expr::Unary { expr, .. } | Expr::Paren { expr, .. } => expr_has_closure(expr),
        Expr::Call { args, named, .. } => {
            args.iter().any(expr_has_closure) || named.iter().any(|(_, a)| expr_has_closure(a))
        }
        Expr::If {
            cond, then, els, ..
        } => {
            expr_has_closure(cond)
                || block_has_closure(then)
                || els.iter().any(|e| expr_has_closure(e))
        }
        Expr::Match {
            scrutinee, arms, ..
        } => {
            expr_has_closure(scrutinee)
                || arms.iter().any(|arm| {
                    arm.guard.as_ref().is_some_and(expr_has_closure) || expr_has_closure(&arm.body)
                })
        }
        Expr::Block(block) => block_has_closure(block),
        Expr::Tuple { items, .. } => items.iter().any(expr_has_closure),
        Expr::Array { elems, .. } => elems.iter().any(expr_has_closure),
        Expr::Dict { entries, .. } => entries
            .iter()
            .any(|(k, v)| expr_has_closure(k) || expr_has_closure(v)),
        Expr::Field { obj, .. } | Expr::Index { obj, .. } | Expr::Slice { obj, .. } => {
            expr_has_closure(obj)
        }
        Expr::Range { start, end, .. } => expr_has_closure(start) || expr_has_closure(end),
        Expr::IfLet {
            value, then, els, ..
        } => {
            expr_has_closure(value)
                || block_has_closure(then)
                || els.iter().any(|e| expr_has_closure(e))
        }
        Expr::Fmt { parts, .. } => parts.iter().any(
            |p| matches!(p, zz_frontend::ast::FmtPart::Expr(inner, _) if expr_has_closure(inner)),
        ),
        Expr::Variant { arg, .. } => arg.as_ref().is_some_and(|b| expr_has_closure(b)),
        Expr::Try { .. } | Expr::Is { .. } | Expr::StructInit { .. } => false,
        Expr::Int { .. }
        | Expr::Float { .. }
        | Expr::Str { .. }
        | Expr::Bool { .. }
        | Expr::Ident { .. }
        | Expr::Path { .. } => false,
        _ => false,
    }
}

/// Replace `Expr::Ident { name }` matching a formal parameter with the
/// corresponding argument expression (cloned). No further inlining is done
/// inside the substituted body (one-level pass).
fn substitute_expr(e: &Expr, subst: &HashMap<String, &Expr>) -> Expr {
    match e {
        Expr::Ident {
            name,
            span,
            node_id,
        } => {
            if let Some(arg) = subst.get(name) {
                return (*arg).clone();
            }
            Expr::Ident {
                name: name.clone(),
                span: *span,
                node_id: *node_id,
            }
        }
        Expr::Int {
            value,
            span,
            node_id,
        } => Expr::Int {
            value: *value,
            span: *span,
            node_id: *node_id,
        },
        Expr::Float {
            value,
            span,
            node_id,
        } => Expr::Float {
            value: *value,
            span: *span,
            node_id: *node_id,
        },
        Expr::Bool {
            value,
            span,
            node_id,
        } => Expr::Bool {
            value: *value,
            span: *span,
            node_id: *node_id,
        },
        Expr::Str {
            value,
            span,
            node_id,
        } => Expr::Str {
            value: value.clone(),
            span: *span,
            node_id: *node_id,
        },
        Expr::Path {
            parts,
            span,
            node_id,
        } => Expr::Path {
            parts: parts.clone(),
            span: *span,
            node_id: *node_id,
        },
        Expr::Paren {
            expr,
            span,
            node_id,
        } => Expr::Paren {
            expr: Box::new(substitute_expr(expr, subst)),
            span: *span,
            node_id: *node_id,
        },
        Expr::Unary {
            op,
            expr,
            span,
            node_id,
        } => Expr::Unary {
            op: *op,
            expr: Box::new(substitute_expr(expr, subst)),
            span: *span,
            node_id: *node_id,
        },
        Expr::Binary {
            op,
            left,
            right,
            span,
            node_id,
        } => Expr::Binary {
            op: *op,
            left: Box::new(substitute_expr(left, subst)),
            right: Box::new(substitute_expr(right, subst)),
            span: *span,
            node_id: *node_id,
        },
        Expr::Call {
            callee,
            args,
            named,
            span,
            node_id,
        } => Expr::Call {
            callee: Box::new(substitute_expr(callee, subst)),
            args: args.iter().map(|a| substitute_expr(a, subst)).collect(),
            named: named
                .iter()
                .map(|(i, a)| (i.clone(), substitute_expr(a, subst)))
                .collect(),
            span: *span,
            node_id: *node_id,
        },
        Expr::If {
            cond,
            then,
            els,
            span,
            node_id,
        } => {
            let mut then_clone = then.clone();
            for s in &mut then_clone.stmts {
                *s = substitute_stmt(s, subst);
            }
            Expr::If {
                cond: Box::new(substitute_expr(cond, subst)),
                then: then_clone,
                els: els.as_ref().map(|e| Box::new(substitute_expr(e, subst))),
                span: *span,
                node_id: *node_id,
            }
        }
        Expr::Block(block) => Expr::Block(Block {
            stmts: block
                .stmts
                .iter()
                .map(|s| substitute_stmt(s, subst))
                .collect(),
            ..block.clone()
        }),
        Expr::Match {
            scrutinee,
            arms,
            span,
            node_id,
        } => Expr::Match {
            scrutinee: Box::new(substitute_expr(scrutinee, subst)),
            arms: arms
                .iter()
                .map(|arm| MatchArm {
                    guard: arm.guard.as_ref().map(|g| substitute_expr(g, subst)),
                    body: substitute_expr(&arm.body, subst),
                    ..arm.clone()
                })
                .collect(),
            span: *span,
            node_id: *node_id,
        },
        Expr::Closure {
            params,
            ret_ty,
            body,
            span,
            node_id,
        } => Expr::Closure {
            params: params.clone(),
            ret_ty: ret_ty.clone(),
            body: Box::new(substitute_expr(body, subst)),
            span: *span,
            node_id: *node_id,
        },
        Expr::Tuple {
            items,
            span,
            node_id,
        } => Expr::Tuple {
            items: items.iter().map(|i| substitute_expr(i, subst)).collect(),
            span: *span,
            node_id: *node_id,
        },
        Expr::Array {
            elems,
            span,
            node_id,
        } => Expr::Array {
            elems: elems.iter().map(|e| substitute_expr(e, subst)).collect(),
            span: *span,
            node_id: *node_id,
        },
        Expr::Dict {
            entries,
            span,
            node_id,
        } => Expr::Dict {
            entries: entries
                .iter()
                .map(|(k, v)| (substitute_expr(k, subst), substitute_expr(v, subst)))
                .collect(),
            span: *span,
            node_id: *node_id,
        },
        Expr::Field {
            obj,
            name,
            span,
            node_id,
        } => Expr::Field {
            obj: Box::new(substitute_expr(obj, subst)),
            name: name.clone(),
            span: *span,
            node_id: *node_id,
        },
        Expr::Index {
            obj,
            index,
            span,
            node_id,
        } => Expr::Index {
            obj: Box::new(substitute_expr(obj, subst)),
            index: Box::new(substitute_expr(index, subst)),
            span: *span,
            node_id: *node_id,
        },
        Expr::Slice {
            obj,
            start,
            end,
            span,
            node_id,
        } => Expr::Slice {
            obj: Box::new(substitute_expr(obj, subst)),
            start: start.as_ref().map(|s| Box::new(substitute_expr(s, subst))),
            end: end.as_ref().map(|s| Box::new(substitute_expr(s, subst))),
            span: *span,
            node_id: *node_id,
        },
        Expr::Range {
            start,
            end,
            span,
            node_id,
        } => Expr::Range {
            start: Box::new(substitute_expr(start, subst)),
            end: Box::new(substitute_expr(end, subst)),
            span: *span,
            node_id: *node_id,
        },
        Expr::StructInit {
            name,
            fields,
            span,
            node_id,
        } => Expr::StructInit {
            name: name.clone(),
            fields: fields
                .iter()
                .map(|(n, v)| (n.clone(), substitute_expr(v, subst)))
                .collect(),
            span: *span,
            node_id: *node_id,
        },
        Expr::IfLet {
            pat,
            value,
            then,
            els,
            span,
            node_id,
        } => Expr::IfLet {
            pat: pat.clone(),
            value: Box::new(substitute_expr(value, subst)),
            then: Block {
                stmts: then
                    .stmts
                    .iter()
                    .map(|s| substitute_stmt(s, subst))
                    .collect(),
                ..then.clone()
            },
            els: els.as_ref().map(|e| Box::new(substitute_expr(e, subst))),
            span: *span,
            node_id: *node_id,
        },
        Expr::Is {
            expr,
            ty,
            span,
            node_id,
        } => Expr::Is {
            expr: Box::new(substitute_expr(expr, subst)),
            ty: ty.clone(),
            span: *span,
            node_id: *node_id,
        },
        Expr::Try {
            expr,
            span,
            node_id,
        } => Expr::Try {
            expr: Box::new(substitute_expr(expr, subst)),
            span: *span,
            node_id: *node_id,
        },
        Expr::Fmt {
            parts,
            span,
            node_id,
        } => Expr::Fmt {
            parts: parts
                .iter()
                .map(|p| match p {
                    zz_frontend::ast::FmtPart::Expr(inner, spec) => {
                        zz_frontend::ast::FmtPart::Expr(
                            Box::new(substitute_expr(inner, subst)),
                            spec.clone(),
                        )
                    }
                    other => other.clone(),
                })
                .collect(),
            span: *span,
            node_id: *node_id,
        },
        Expr::Variant {
            name,
            arg,
            span,
            node_id,
        } => Expr::Variant {
            name: name.clone(),
            arg: arg.as_ref().map(|a| Box::new(substitute_expr(a, subst))),
            span: *span,
            node_id: *node_id,
        },
        _ => e.clone(),
    }
}

fn substitute_stmt(stmt: &Stmt, subst: &HashMap<String, &Expr>) -> Stmt {
    match stmt {
        Stmt::Expr(e) => Stmt::Expr(substitute_expr(e, subst)),
        Stmt::Return {
            value,
            span,
            node_id,
        } => Stmt::Return {
            value: value.as_ref().map(|e| substitute_expr(e, subst)),
            span: *span,
            node_id: *node_id,
        },
        Stmt::Decl {
            ty,
            name,
            value,
            span,
            pub_,
            is_const,
            is_state,
            node_id,
        } => Stmt::Decl {
            ty: ty.clone(),
            name: name.clone(),
            value: substitute_expr(value, subst),
            span: *span,
            pub_: *pub_,
            is_const: *is_const,
            is_state: *is_state,
            node_id: *node_id,
        },
        _ => stmt.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_source;
    use std::collections::HashMap;

    fn src_tp(src: &str) -> crate::TypedProgram {
        let res = build_source(
            src,
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
        )
        .unwrap();
        assert!(
            res.diagnostics
                .iter()
                .all(|d| d.severity != zz_frontend::diag::Severity::Error),
            "unexpected errors: {:?}",
            res.diagnostics
        );
        res.program
    }

    #[test]
    fn disabled_optimizer_returns_unchanged() {
        let tp = src_tp("func main() { x := 1 }");
        let opt = optimize(&tp, false);
        assert_eq!(opt.program.stmts.len(), tp.program.stmts.len());
    }

    #[test]
    fn small_function_inlined() {
        let tp = src_tp("func inc(x: int) -> int { return x + 1 }\nfunc main() { y := inc(5) }");
        let opt = optimize(&tp, true);
        let mut saw_inc_call = false;
        let mut saw_add = false;
        crate::walk::walk_exprs(&opt, &mut |te| {
            match te.expr {
                zz_frontend::ast::Expr::Call { callee, .. } => {
                    if matches!(callee.as_ref(), zz_frontend::ast::Expr::Ident { name, .. } if name == "inc")
                    {
                        saw_inc_call = true;
                    }
                }
                zz_frontend::ast::Expr::Binary { op, .. }
                    if *op == zz_frontend::ast::BinOp::Add =>
                {
                    saw_add = true;
                }
                _ => {}
            }
            true
        });
        assert!(!saw_inc_call, "inc call should be inlined");
        assert!(saw_add, "inlined body should contain the add");
    }

    #[test]
    fn recursive_function_not_inlined() {
        let tp = src_tp(
            "func fib(n: int) -> int { return if n <= 1 { n } else { fib(n - 1) + fib(n - 2) } }\nfunc main() { x := fib(5) }",
        );
        let opt = optimize(&tp, true);
        let mut saw_fib_call = false;
        crate::walk::walk_exprs(&opt, &mut |te| {
            if let zz_frontend::ast::Expr::Call { callee, .. } = te.expr {
                if matches!(
                    callee.as_ref(),
                    zz_frontend::ast::Expr::Ident { name, .. } if name == "fib"
                ) {
                    saw_fib_call = true;
                }
            }
            true
        });
        assert!(saw_fib_call, "recursive fib call should NOT be inlined");
    }

    #[test]
    fn closure_function_not_inlined() {
        let tp = src_tp(
            "func maker() -> int { c := |x| x + 1; return c(5) }\nfunc main() { f := maker() }",
        );
        let opt = optimize(&tp, true);
        let mut saw_maker_call = false;
        crate::walk::walk_exprs(&opt, &mut |te| {
            if let zz_frontend::ast::Expr::Call { callee, .. } = te.expr {
                if matches!(
                    callee.as_ref(),
                    zz_frontend::ast::Expr::Ident { name, .. } if name == "maker"
                ) {
                    saw_maker_call = true;
                }
            }
            true
        });
        assert!(
            saw_maker_call,
            "closure-bearing maker call should NOT be inlined"
        );
    }
}
