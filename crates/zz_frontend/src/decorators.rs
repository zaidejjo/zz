//! Explicit, compile-time function decorators.
//!
//! A decorator is zero-magic syntactic sugar resolved entirely before type
//! checking. `@dec func foo(params) -> ret { body }` lowers to:
//!
//! ```text
//! func foo__inner(params) -> ret { body }
//! func foo(params) -> ret { return dec(foo__inner)(params...); }
//! ```
//!
//! With arguments, the target is passed explicitly first: `@route("/p")`
//! becomes `route(foo__inner, "/p")`, so decorators stay ordinary functions
//! like `func route(f: func(str) -> str, path: str)`. (A factory returning a
//! decorator also works via a binding: `login := route("/p")`, then
//! `@login func ...`.)
//! Multiple decorators apply bottom-up (`@a` over `@b` becomes `a(b(f))`).
//! The wrapper keeps the original name, signature, and visibility, so call
//! sites, recursion, named arguments, and the C backend (which sees two
//! ordinary functions plus ordinary calls) work unchanged. Type checking
//! happens on the expanded calls, which enforces decorator/target
//! compatibility with standard mismatch diagnostics.
//!
//! Test decorators (`@test`, `@setup`, `@teardown`) are *exempt* from
//! lowering: they are preserved on the `Func` node and validated by
//! [`crate::test_attr`] instead. Mixing them with ordinary decorators on the
//! same function is diagnosed as an error.

use std::collections::HashSet;

use crate::ast::{Block, Decorator, Expr, FmtPart, NodeId, Program, Stmt};
use crate::bench_attr as bench_attr_mod;
use crate::span::Span;
use crate::test_attr as test_attr_mod;
use zz_diag::{error_at, RawDiag};
/// True when any function definition carries decorators — top-level, methods,
/// or nested in blocks. Callers use this to skip [`expand_program`] on the
/// common decorator-free path (expansion would only deep-clone).
///
/// Over-approximates: any doubt returns `true` (a wasted clone, never a
/// missed expansion). Matches are exhaustive with no wildcard arm, so a new
/// AST variant fails compile here and forces the scanner to stay sound.
pub fn has_any_decorators(program: &Program) -> bool {
    program.stmts.iter().any(stmt_has_decorators)
}

fn block_has_decorators(block: &Block) -> bool {
    block.stmts.iter().any(stmt_has_decorators)
}

fn stmt_has_decorators(stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Func {
            decorators, body, ..
        } => !decorators.is_empty() || block_has_decorators(body),
        Stmt::Impl { methods, .. } => methods.iter().any(stmt_has_decorators),
        // Trait declarations carry signatures only — nothing to expand.
        Stmt::Trait { .. } => false,
        Stmt::Decl { value, .. } => expr_has_decorators(value),
        Stmt::Return { value, .. } => value.as_ref().is_some_and(expr_has_decorators),
        Stmt::For { iter, body, .. } => expr_has_decorators(iter) || block_has_decorators(body),
        Stmt::Defer { expr, .. } => expr_has_decorators(expr),
        Stmt::Atomic { body, .. } => block_has_decorators(body),
        Stmt::Assign { target, value, .. } => {
            expr_has_decorators(target) || expr_has_decorators(value)
        }
        Stmt::CompoundAssign { target, value, .. } => {
            expr_has_decorators(target) || expr_has_decorators(value)
        }
        Stmt::Destructure { value, .. } => expr_has_decorators(value),
        Stmt::Expr(expr) => expr_has_decorators(expr),
        Stmt::Import { .. }
        | Stmt::Struct { .. }
        | Stmt::TypeAlias { .. }
        | Stmt::Enum { .. }
        | Stmt::Break { .. }
        | Stmt::Continue { .. }
        | Stmt::ExternBlock { .. }
        | Stmt::Link { .. } => false,
    }
}

fn expr_has_decorators(expr: &Expr) -> bool {
    match expr {
        Expr::Int { .. }
        | Expr::Float { .. }
        | Expr::Str { .. }
        | Expr::Bool { .. }
        | Expr::Ident { .. }
        | Expr::Path { .. }
        | Expr::Break { .. }
        | Expr::Continue { .. } => false,
        Expr::Fmt { parts, .. } => parts.iter().any(|p| match p {
            FmtPart::Text(_) => false,
            FmtPart::Expr(e, _) => expr_has_decorators(e),
        }),
        Expr::Paren { expr, .. }
        | Expr::Unary { expr, .. }
        | Expr::Try { expr, .. }
        | Expr::Closure { body: expr, .. }
        | Expr::Field { obj: expr, .. }
        | Expr::Is { expr, .. } => expr_has_decorators(expr),
        Expr::Tuple { items, .. } | Expr::Array { elems: items, .. } => {
            items.iter().any(expr_has_decorators)
        }
        Expr::Binary { left, right, .. }
        | Expr::Range {
            start: left,
            end: right,
            ..
        } => expr_has_decorators(left) || expr_has_decorators(right),
        Expr::Call {
            callee,
            args,
            named,
            ..
        } => {
            expr_has_decorators(callee)
                || args.iter().any(expr_has_decorators)
                || named.iter().any(|(_, e)| expr_has_decorators(e))
        }
        Expr::If {
            cond, then, els, ..
        } => {
            expr_has_decorators(cond)
                || block_has_decorators(then)
                || els.as_ref().is_some_and(|e| expr_has_decorators(e))
        }
        Expr::IfLet {
            value, then, els, ..
        } => {
            expr_has_decorators(value)
                || block_has_decorators(then)
                || els.as_ref().is_some_and(|e| expr_has_decorators(e))
        }
        Expr::While { cond, body, .. } => expr_has_decorators(cond) || block_has_decorators(body),
        Expr::Match {
            scrutinee, arms, ..
        } => {
            expr_has_decorators(scrutinee)
                || arms.iter().any(|a| {
                    a.guard.as_ref().is_some_and(expr_has_decorators)
                        || expr_has_decorators(&a.body)
                })
        }
        Expr::Block(block) => block_has_decorators(block),
        Expr::Variant { arg, .. } => arg.as_ref().is_some_and(|e| expr_has_decorators(e)),
        Expr::Dict { entries, .. } => entries
            .iter()
            .any(|(k, v)| expr_has_decorators(k) || expr_has_decorators(v)),
        Expr::StructInit { fields, .. } => fields.iter().any(|(_, e)| expr_has_decorators(e)),
        Expr::Index { obj, index, .. } => expr_has_decorators(obj) || expr_has_decorators(index),
        Expr::Slice {
            obj, start, end, ..
        } => {
            expr_has_decorators(obj)
                || start.as_ref().is_some_and(|e| expr_has_decorators(e))
                || end.as_ref().is_some_and(|e| expr_has_decorators(e))
        }
        Expr::ListComp {
            body, iter, filter, ..
        } => {
            expr_has_decorators(body)
                || expr_has_decorators(iter)
                || filter.as_ref().is_some_and(|e| expr_has_decorators(e))
        }
    }
}

/// Expand all decorated functions in `program`.
///
/// Idempotent: output functions carry empty `decorators`, so re-running is a
/// no-op. Returns the expanded program plus any expansion diagnostics
/// (e.g. decorators on generic functions, which are rejected).
pub fn expand_program(program: &Program) -> (Program, Vec<RawDiag>) {
    let mut taken = HashSet::new();
    for stmt in &program.stmts {
        match stmt {
            Stmt::Func { name, .. } => {
                taken.insert(name.join("."));
            }
            Stmt::Impl { name, methods, .. } => {
                let t = name.join(".");
                for m in methods {
                    if let Stmt::Func { name: mn, .. } = m {
                        taken.insert(format!("{t}.{}", mn.join(".")));
                    }
                }
            }
            _ => {}
        }
    }
    let mut errors = Vec::new();
    let stmts = expand_stmts(&program.stmts, &mut taken, &mut errors);
    (
        Program {
            stmts,
            span: program.span,
        },
        errors,
    )
}

fn expand_stmts(
    stmts: &[Stmt],
    taken: &mut HashSet<String>,
    errors: &mut Vec<RawDiag>,
) -> Vec<Stmt> {
    let mut out = Vec::with_capacity(stmts.len());
    for stmt in stmts {
        match stmt {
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
            } => {
                if decorators.is_empty() {
                    out.push(Stmt::Func {
                        name: name.clone(),
                        generics: generics.clone(),
                        params: params.clone(),
                        ret: ret.clone(),
                        body: expand_block(body, taken, errors),
                        span: *span,
                        pub_: *pub_,
                        decorators: Vec::new(),
                        node_id: *node_id,
                    });
                    continue;
                }
                // Test-like decorators are preserved verbatim and validated
                // separately — they never lower to `__inner` wrappers.
                if decorators.iter().any(test_attr_mod::is_test_like) {
                    // Validate + emit diagnostics (unknown args, mixing, etc.).
                    test_attr_mod::validate_test_decorator_list(
                        decorators,
                        *span,
                        generics.is_empty(),
                        errors,
                    );
                    taken.insert(name.join("."));
                    out.push(Stmt::Func {
                        name: name.clone(),
                        generics: generics.clone(),
                        params: params.clone(),
                        ret: ret.clone(),
                        body: expand_block(body, taken, errors),
                        span: *span,
                        pub_: *pub_,
                        decorators: decorators.clone(),
                        node_id: *node_id,
                    });
                    continue;
                }
                // Bench decorators behave like test-like ones (preserved for
                // `zz bench` discovery, validated by `bench_attr`).
                if decorators.iter().any(bench_attr_mod::is_bench_like) {
                    bench_attr_mod::validate_bench_decorator_list(
                        decorators,
                        *span,
                        generics.is_empty(),
                        params.is_empty(),
                        errors,
                    );
                    taken.insert(name.join("."));
                    out.push(Stmt::Func {
                        name: name.clone(),
                        generics: generics.clone(),
                        params: params.clone(),
                        ret: ret.clone(),
                        body: expand_block(body, taken, errors),
                        span: *span,
                        pub_: *pub_,
                        decorators: decorators.clone(),
                        node_id: *node_id,
                    });
                    continue;
                }
                // `@readonly` marks a function as not retaining its arguments
                // — arguments stay arena-allocated instead of being forced
                // to ARC heap. No validation needed (takes no arguments).
                if decorators.iter().any(is_readonly_decorator) {
                    taken.insert(name.join("."));
                    out.push(Stmt::Func {
                        name: name.clone(),
                        generics: generics.clone(),
                        params: params.clone(),
                        ret: ret.clone(),
                        body: expand_block(body, taken, errors),
                        span: *span,
                        pub_: *pub_,
                        decorators: decorators.clone(),
                        node_id: *node_id,
                    });
                    continue;
                }
                // `@lint` decorators are preserved on the `Func` node and
                // consumed by the checker to merge per-declaration lint
                // levels; they never lower to `__inner` wrappers.
                if decorators.iter().all(is_lint_decorator) {
                    taken.insert(name.join("."));
                    out.push(Stmt::Func {
                        name: name.clone(),
                        generics: generics.clone(),
                        params: params.clone(),
                        ret: ret.clone(),
                        body: expand_block(body, taken, errors),
                        span: *span,
                        pub_: *pub_,
                        decorators: decorators.clone(),
                        node_id: *node_id,
                    });
                    continue;
                }
                if name.is_empty() || name.iter().all(String::is_empty) {
                    // Recovery stub from parse errors; leave for later passes.
                    out.push(stmt.clone());
                    continue;
                }
                if !generics.is_empty() {
                    errors.push(error_at(
                        "decorators cannot be applied to generic functions \
                         (decorate a concrete wrapper instead)",
                        *span,
                    ));
                    // Keep the original (still decorated) so the checker can
                    // emit a matching error instead of silently unwrapping.
                    out.push(stmt.clone());
                    continue;
                }
                let full = name.join(".");
                let inner_name = unique_inner(taken, &full);
                taken.insert(inner_name.clone());
                let inner_parts: Vec<String> = inner_name.split('.').map(str::to_string).collect();
                let expanded_body = expand_block(body, taken, errors);
                out.push(Stmt::Func {
                    name: inner_parts,
                    generics: Vec::new(),
                    params: params.clone(),
                    ret: ret.clone(),
                    body: expanded_body,
                    span: *span,
                    pub_: false,
                    decorators: Vec::new(),
                    node_id: *node_id,
                });
                out.push(wrapper_func(
                    name.clone(),
                    params,
                    ret,
                    decorators,
                    &inner_name,
                    *span,
                    *pub_,
                ));
            }
            Stmt::Impl {
                name,
                generics,
                methods,
                span,
                pub_,
                trait_name,
                node_id,
            } => {
                let tname = name.join(".");
                let mut sibling: HashSet<String> = methods
                    .iter()
                    .filter_map(|m| match m {
                        Stmt::Func { name: mn, .. } => Some(mn.join(".")),
                        _ => None,
                    })
                    .collect();
                let mut expanded_methods = Vec::with_capacity(methods.len());
                for m in methods {
                    match m {
                        Stmt::Func {
                            name: mn,
                            generics,
                            params,
                            ret,
                            body,
                            span: mspan,
                            pub_: mpub,
                            decorators,
                            node_id: mnode_id,
                        } => {
                            if decorators.is_empty() {
                                expanded_methods.push(Stmt::Func {
                                    name: mn.clone(),
                                    generics: generics.clone(),
                                    params: params.clone(),
                                    ret: ret.clone(),
                                    body: expand_block(body, taken, errors),
                                    span: *mspan,
                                    pub_: *mpub,
                                    decorators: Vec::new(),
                                    node_id: *mnode_id,
                                });
                                continue;
                            }
                            // Preserve test-like impl methods without lowering.
                            if decorators.iter().any(test_attr_mod::is_test_like) {
                                test_attr_mod::validate_test_decorator_list(
                                    decorators,
                                    *mspan,
                                    generics.is_empty(),
                                    errors,
                                );
                                sibling.insert(mn.join("."));
                                taken.insert(format!("{tname}.{}", mn.join(".")));
                                expanded_methods.push(Stmt::Func {
                                    name: mn.clone(),
                                    generics: generics.clone(),
                                    params: params.clone(),
                                    ret: ret.clone(),
                                    body: expand_block(body, taken, errors),
                                    span: *mspan,
                                    pub_: *mpub,
                                    decorators: decorators.clone(),
                                    node_id: *mnode_id,
                                });
                                continue;
                            }
                            // Preserve bench impl methods the same way.
                            if decorators.iter().any(bench_attr_mod::is_bench_like) {
                                bench_attr_mod::validate_bench_decorator_list(
                                    decorators,
                                    *mspan,
                                    generics.is_empty(),
                                    params.is_empty(),
                                    errors,
                                );
                                sibling.insert(mn.join("."));
                                taken.insert(format!("{tname}.{}", mn.join(".")));
                                expanded_methods.push(Stmt::Func {
                                    name: mn.clone(),
                                    generics: generics.clone(),
                                    params: params.clone(),
                                    ret: ret.clone(),
                                    body: expand_block(body, taken, errors),
                                    span: *mspan,
                                    pub_: *mpub,
                                    decorators: decorators.clone(),
                                    node_id: *mnode_id,
                                });
                                continue;
                            }
                            if !generics.is_empty() {
                                errors.push(error_at(
                                    "decorators cannot be applied to generic functions \
                                     (decorate a concrete wrapper instead)",
                                    *mspan,
                                ));
                                expanded_methods.push(m.clone());
                                continue;
                            }
                            let short = mn.join(".");
                            let mut inner_short = format!("{short}__inner");
                            let mut n = 2;
                            while sibling.contains(&inner_short) {
                                inner_short = format!("{short}__inner{n}");
                                n += 1;
                            }
                            sibling.insert(inner_short.clone());
                            taken.insert(format!("{tname}.{inner_short}"));
                            expanded_methods.push(Stmt::Func {
                                name: vec![inner_short.clone()],
                                generics: Vec::new(),
                                params: params.clone(),
                                ret: ret.clone(),
                                body: expand_block(body, taken, errors),
                                span: *mspan,
                                pub_: false,
                                decorators: Vec::new(),
                                node_id: *mnode_id,
                            });
                            // Inside `impl`, methods live under `Type.method`,
                            // so the wrapper references the inner method by
                            // its qualified path (`Point.label__inner`).
                            let qualified = format!("{tname}.{inner_short}");
                            expanded_methods.push(wrapper_func(
                                mn.clone(),
                                params,
                                ret,
                                decorators,
                                &qualified,
                                *mspan,
                                *mpub,
                            ));
                        }
                        other => expanded_methods.push(other.clone()),
                    }
                }
                out.push(Stmt::Impl {
                    name: name.clone(),
                    generics: generics.clone(),
                    methods: expanded_methods,
                    span: *span,
                    pub_: *pub_,
                    trait_name: trait_name.clone(),
                    node_id: *node_id,
                });
            }
            Stmt::For {
                vars,
                iter,
                body,
                span,
                node_id,
            } => out.push(Stmt::For {
                vars: vars.clone(),
                iter: Box::new(expand_expr(iter, taken, errors)),
                body: expand_block(body, taken, errors),
                span: *span,
                node_id: *node_id,
            }),
            Stmt::Decl {
                ty,
                name,
                value,
                span,
                pub_,
                is_const,
                is_state,
                node_id,
            } => out.push(Stmt::Decl {
                ty: ty.clone(),
                name: name.clone(),
                value: expand_expr(value, taken, errors),
                span: *span,
                pub_: *pub_,
                is_const: *is_const,
                is_state: *is_state,
                node_id: *node_id,
            }),
            Stmt::Assign {
                target,
                value,
                span,
                node_id,
            } => out.push(Stmt::Assign {
                target: expand_expr(target, taken, errors),
                value: expand_expr(value, taken, errors),
                span: *span,
                node_id: *node_id,
            }),
            Stmt::CompoundAssign {
                target,
                op,
                value,
                span,
                node_id,
            } => out.push(Stmt::CompoundAssign {
                target: expand_expr(target, taken, errors),
                op: *op,
                value: expand_expr(value, taken, errors),
                span: *span,
                node_id: *node_id,
            }),
            Stmt::Destructure {
                pat,
                value,
                span,
                node_id,
            } => out.push(Stmt::Destructure {
                pat: pat.clone(),
                value: expand_expr(value, taken, errors),
                span: *span,
                node_id: *node_id,
            }),
            Stmt::Return {
                value,
                span,
                node_id,
            } => out.push(Stmt::Return {
                value: value.as_ref().map(|v| expand_expr(v, taken, errors)),
                span: *span,
                node_id: *node_id,
            }),
            Stmt::Defer {
                expr,
                span,
                node_id,
            } => out.push(Stmt::Defer {
                expr: Box::new(expand_expr(expr, taken, errors)),
                span: *span,
                node_id: *node_id,
            }),
            Stmt::Expr(e) => out.push(Stmt::Expr(expand_expr(e, taken, errors))),
            other => out.push(other.clone()),
        }
    }
    out
}

fn expand_block(block: &Block, taken: &mut HashSet<String>, errors: &mut Vec<RawDiag>) -> Block {
    Block {
        stmts: expand_stmts(&block.stmts, taken, errors),
        span: block.span,
        node_id: block.node_id,
    }
}

/// Build the wrapper `func <name>(params) -> ret { return <chain>(params...); }`.
fn wrapper_func(
    name: Vec<String>,
    params: &[crate::ast::Param],
    ret: &Option<crate::ast::Ty>,
    decorators: &[Decorator],
    inner_name: &str,
    span: Span,
    pub_: bool,
) -> Stmt {
    let mut ids = crate::ast::NodeIdGen;
    let mut chain = path_expr(inner_name, span);
    // Bottom-up: the decorator closest to `func` applies first.
    for dec in decorators.iter().rev() {
        let base = path_expr(&dec.path.join("."), dec.span);
        // Explicit target-first convention: `@d(a, b)` is `d(target, a, b)`.
        // This keeps decorators ordinary typed functions — no factory
        // closures with unparseable nested `func` annotations required.
        let mut call_args = vec![chain];
        call_args.extend(dec.args.iter().cloned());
        let join = dec
            .span
            .join(call_args.last().map(|e| e.span()).unwrap_or(dec.span));
        chain = Expr::Call {
            callee: Box::new(base),
            args: call_args,
            named: dec.named.clone(),
            span: join,
            node_id: NodeId::default(),
        };
    }
    let forward: Vec<Expr> = params
        .iter()
        .map(|p| Expr::Ident {
            name: p.name.name.clone(),
            span: p.name.span,
            node_id: NodeId::default(),
        })
        .collect();
    let call_span = chain.span().join(span);
    // Workaround: `return <closure_call>(args)` returns empty in AOT codegen.
    // Assign the closure to a temp variable first, then call it.
    let tmp_name = format!("__wrapped_{}", name.join("_"));
    let assign = Stmt::Decl {
        ty: None,
        name: crate::ast::Ident {
            name: tmp_name.clone(),
            span: call_span,
        },
        value: chain,
        span: call_span,
        pub_: false,
        is_const: false,
        is_state: false,
        node_id: ids.next_id(),
    };
    let call = Expr::Call {
        callee: Box::new(Expr::Ident {
            name: tmp_name,
            span: call_span,
            node_id: NodeId::default(),
        }),
        args: forward,
        named: Vec::new(),
        span: call_span,
        node_id: NodeId::default(),
    };
    let body = Block {
        stmts: vec![
            assign,
            Stmt::Return {
                value: Some(call),
                span: call_span,
                node_id: ids.next_id(),
            },
        ],
        span: call_span,
        node_id: NodeId::default(),
    };
    Stmt::Func {
        name,
        generics: Vec::new(),
        params: params.to_vec(),
        ret: ret.clone(),
        body,
        span,
        pub_,
        decorators: Vec::new(),
        node_id: ids.next_id(),
    }
}

fn path_expr(dotted: &str, span: Span) -> Expr {
    let parts: Vec<String> = dotted.split('.').map(str::to_string).collect();
    if parts.len() == 1 {
        Expr::Ident {
            name: parts.into_iter().next().unwrap_or_default(),
            span,
            node_id: NodeId::default(),
        }
    } else {
        Expr::Path {
            parts,
            span,
            node_id: NodeId::default(),
        }
    }
}

fn unique_inner(taken: &HashSet<String>, full: &str) -> String {
    let mut candidate = format!("{full}__inner");
    let mut n = 2;
    while taken.contains(&candidate) {
        candidate = format!("{full}__inner{n}");
        n += 1;
    }
    candidate
}

#[allow(clippy::only_used_in_recursion)]
fn expand_expr(expr: &Expr, taken: &mut HashSet<String>, errors: &mut Vec<RawDiag>) -> Expr {
    match expr {
        Expr::Block(b) => Expr::Block(expand_block(b, taken, errors)),
        Expr::Paren {
            expr: inner,
            span,
            node_id,
        } => Expr::Paren {
            expr: Box::new(expand_expr(inner, taken, errors)),
            span: *span,
            node_id: *node_id,
        },
        Expr::Unary {
            op,
            expr: inner,
            span,
            node_id,
        } => Expr::Unary {
            op: *op,
            expr: Box::new(expand_expr(inner, taken, errors)),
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
            left: Box::new(expand_expr(left, taken, errors)),
            right: Box::new(expand_expr(right, taken, errors)),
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
            callee: Box::new(expand_expr(callee, taken, errors)),
            args: args.iter().map(|a| expand_expr(a, taken, errors)).collect(),
            named: named
                .iter()
                .map(|(n, v)| (n.clone(), expand_expr(v, taken, errors)))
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
            body: Box::new(expand_expr(body, taken, errors)),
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
            cond: Box::new(expand_expr(cond, taken, errors)),
            then: expand_block(then, taken, errors),
            els: els
                .as_ref()
                .map(|e| Box::new(expand_expr(e, taken, errors))),
            span: *span,
            node_id: *node_id,
        },
        Expr::While {
            cond,
            body,
            span,
            node_id,
        } => Expr::While {
            cond: Box::new(expand_expr(cond, taken, errors)),
            body: expand_block(body, taken, errors),
            span: *span,
            node_id: *node_id,
        },
        Expr::Match {
            scrutinee,
            arms,
            span,
            node_id,
        } => Expr::Match {
            scrutinee: Box::new(expand_expr(scrutinee, taken, errors)),
            arms: arms
                .iter()
                .map(|a| crate::ast::MatchArm {
                    pat: a.pat.clone(),
                    guard: a.guard.as_ref().map(|g| expand_expr(g, taken, errors)),
                    body: expand_expr(&a.body, taken, errors),
                    span: a.span,
                    node_id: a.node_id,
                })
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
            value: Box::new(expand_expr(value, taken, errors)),
            then: expand_block(then, taken, errors),
            els: els
                .as_ref()
                .map(|e| Box::new(expand_expr(e, taken, errors))),
            span: *span,
            node_id: *node_id,
        },
        Expr::Try {
            expr: inner,
            span,
            node_id,
        } => Expr::Try {
            expr: Box::new(expand_expr(inner, taken, errors)),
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
                .map(|i| expand_expr(i, taken, errors))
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
                .map(|e| expand_expr(e, taken, errors))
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
                .map(|(k, v)| (expand_expr(k, taken, errors), expand_expr(v, taken, errors)))
                .collect(),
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
                    crate::ast::FmtPart::Text(t) => crate::ast::FmtPart::Text(t.clone()),
                    crate::ast::FmtPart::Expr(e, s) => crate::ast::FmtPart::Expr(
                        Box::new(expand_expr(e, taken, errors)),
                        s.clone(),
                    ),
                })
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
            obj: Box::new(expand_expr(obj, taken, errors)),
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
            obj: Box::new(expand_expr(obj, taken, errors)),
            index: Box::new(expand_expr(index, taken, errors)),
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
            obj: Box::new(expand_expr(obj, taken, errors)),
            start: start
                .as_ref()
                .map(|s| Box::new(expand_expr(s, taken, errors))),
            end: end
                .as_ref()
                .map(|e| Box::new(expand_expr(e, taken, errors))),
            span: *span,
            node_id: *node_id,
        },
        Expr::Range {
            start,
            end,
            span,
            node_id,
        } => Expr::Range {
            start: Box::new(expand_expr(start, taken, errors)),
            end: Box::new(expand_expr(end, taken, errors)),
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
                .map(|(n, v)| (n.clone(), expand_expr(v, taken, errors)))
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
                .map(|a| Box::new(expand_expr(a, taken, errors))),
            span: *span,
            node_id: *node_id,
        },
        Expr::ListComp {
            body,
            var,
            iter,
            filter,
            span,
            node_id,
        } => Expr::ListComp {
            body: Box::new(expand_expr(body, taken, errors)),
            var: var.clone(),
            iter: Box::new(expand_expr(iter, taken, errors)),
            filter: filter
                .as_ref()
                .map(|f| Box::new(expand_expr(f, taken, errors))),
            span: *span,
            node_id: *node_id,
        },
        other => other.clone(),
    }
}

/// Returns `true` if `d` is `@readonly` (path `["readonly"]`, no args).
///
/// `@readonly` marks a function as not retaining its arguments — arguments
/// passed to a readonly call do not escape through the callee, so they can
/// stay arena-allocated instead of being forced to ARC heap.
pub(crate) fn is_readonly_decorator(d: &Decorator) -> bool {
    d.path == ["readonly"] && d.args.is_empty() && d.named.is_empty()
}

/// Returns `true` if `d` is `@lint` (path `["lint"]`).
///
/// `@lint` decorators are preserved on the `Func` node and consumed by the
/// checker to merge per-declaration lint levels; they never lower to
/// `__inner` wrappers.
pub(crate) fn is_lint_decorator(d: &Decorator) -> bool {
    d.path == ["lint"]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::Ident;

    #[test]
    fn is_lint_decorator_matches_lint_only() {
        let lint = Decorator {
            path: vec!["lint".into()],
            args: vec![],
            named: vec![(
                Ident {
                    name: "allow".into(),
                    span: Span::new(0, 0),
                },
                Expr::Ident {
                    name: "unused".into(),
                    span: Span::new(0, 0),
                    node_id: NodeId::default(),
                },
            )],
            span: Span::new(0, 0),
        };
        assert!(is_lint_decorator(&lint));
        assert!(!is_lint_decorator(&Decorator {
            path: vec!["readonly".into()],
            args: vec![],
            named: vec![],
            span: Span::new(0, 0),
        }));
        assert!(!is_lint_decorator(&Decorator {
            path: vec!["test".into()],
            args: vec![],
            named: vec![],
            span: Span::new(0, 0),
        }));
    }
}
