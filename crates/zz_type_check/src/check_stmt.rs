//! Statement type-checking: free functions following the
//! `definite_assignment.rs` pattern. `Checker`'s fields are `pub`, so
//! free functions can read/write them directly.
#![allow(clippy::collapsible_match, clippy::single_match)]

use zz_checker_core::{is_unresolved_container, Checker, VarData};
use zz_diag_core::{DiagKind, FixIt, LevelSet};
use zz_infer::{contains_var, default_variant_vars, InferOps};
use zz_lints::http_lint::HttpLintOps;
use zz_scope::ScopeOps;
use zz_span_ast::ast::{BinOp, Decorator, Expr, ImportItem, Pattern, Stmt, Ty};
use zz_span_ast::span::Span;
use zz_types::Type;
use zz_unify::{UnifyError, VarOrigin};

use crate::TypeCheckOps as _;

/// Type-check one statement. Dispatches to per-statement helpers.
pub(crate) fn check_stmt(checker: &mut Checker, stmt: &Stmt) -> Type {
    checker.had_undefined_var = false;
    match stmt {
        Stmt::Decl {
            name,
            ty,
            value,
            span,
            pub_: _,
            is_const,
            is_state,
            ..
        } => check_stmt_decl(checker, name, ty, value, *span, *is_const, *is_state),
        Stmt::Import {
            path,
            alias,
            items,
            span,
            ..
        } => check_stmt_import(checker, path, alias, items, *span),
        Stmt::Func { span, .. } => check_stmt_func(checker, stmt, *span),
        Stmt::ExternBlock { .. } => Type::Unit,
        Stmt::Link { lib, span, .. } => check_stmt_link(checker, lib, *span),
        Stmt::Impl { name, methods, .. } => check_stmt_impl(checker, name, methods),
        Stmt::Return { value, span, .. } => check_stmt_return(checker, value, *span),
        Stmt::Expr(e) => check_stmt_expr(checker, e),
        Stmt::Struct {
            name, decorators, ..
        } => {
            process_lint_decorators_for_decl(checker, name, decorators);
            Type::Unit
        }
        Stmt::TypeAlias {
            name, decorators, ..
        } => {
            process_lint_decorators_for_decl(checker, name, decorators);
            Type::Unit
        }
        Stmt::Enum {
            name, decorators, ..
        } => {
            process_lint_decorators_for_decl(checker, name, decorators);
            Type::Unit
        }
        // Trait declarations are registered in an earlier pass; their
        // signatures carry no bodies to check.
        Stmt::Trait {
            name, decorators, ..
        } => {
            process_lint_decorators_for_decl(checker, name, decorators);
            Type::Unit
        }
        Stmt::For {
            vars,
            iter,
            body,
            span,
            ..
        } => check_stmt_for(checker, vars, iter, body, *span),
        Stmt::Break { span, .. } => check_stmt_break(checker, *span),
        Stmt::Continue { span, .. } => check_stmt_continue(checker, *span),
        Stmt::Defer { expr, span, .. } => check_stmt_defer(checker, expr, *span),
        Stmt::Destructure { pat, value, .. } => check_stmt_destructure(checker, pat, value),
        Stmt::Assign {
            target,
            value,
            span,
            ..
        } => check_stmt_assign(checker, target, value, *span),
        Stmt::CompoundAssign {
            target,
            op,
            value,
            span,
            ..
        } => check_stmt_compound_assign(checker, target, *op, value, *span),
        Stmt::Atomic { body, .. } => {
            // D3: entering an `atomic { }` block increments the depth
            // counter. Blocking natives are rejected inside.
            // Propagate the body's type so a `return`/`break`/`continue`
            // inside `atomic { }` counts as divergence (no spurious Z0006
            // fall-through when the only exit is inside the block).
            checker.atomic_depth += 1;
            let result = checker.check_block(body);
            checker.atomic_depth -= 1;
            result
        }
    }
}

// --- statement helpers -------------------------------------------------

fn check_stmt_decl(
    checker: &mut Checker,
    name: &zz_span_ast::ast::Ident,
    ty: &Option<Ty>,
    value: &Expr,
    decl_span: Span,
    is_const: bool,
    is_state: bool,
) -> Type {
    // Builtin function names are taken: shadowing one with a variable is an
    // error at the declaration, not just at a call site. Derived from the
    // seeded signature table; module-level declarations carry the module
    // namespace prefix (`mod.name`), so inspect the bare last component.
    // Import aliases are loader-generated bindings, not shadowing.
    let short = name.name.rsplit('.').next().unwrap_or(&name.name);
    let shadows_builtin = !short.starts_with("__zz_")
        && !checker.local_funcs.contains(short)
        && !checker.import_aliases.contains_key(short)
        && checker.funcs.contains_key(short);
    if shadows_builtin {
        let mut diag = DiagKind::DuplicateDefinition {
            name: short.to_string(),
            span: name.span,
            custom_message: Some(format!(
                "`{0}` is a builtin function and cannot be shadowed by a variable; declare `func {0}(...)` to override it or choose another name",
                short
            )),
        }
        .into_raw();
        diag.span = Some(name.span);
        checker.errors.push(diag);
    }
    // #518: `x := x + 1` inside a nested block declares a *new*
    // `x` scoped to that block — the outer binding never advances.
    // The initializer is checked before the new binding exists, so
    // a read of `name` below resolves to the shadowed binding.
    let probe = checker.begin_shadow_probe(name.name.clone(), name.span);
    // Track const declarations at module level for unused-const warnings.
    if is_const && checker.env.len() == 1 {
        checker.local_consts.insert(name.name.clone());
    }
    // Pre-bind closures so recursive references resolve.
    if matches!(value, Expr::Closure { .. }) {
        let fv = checker.unifier.fresh_var_at(name.span, "closure return");
        checker.define_var_at(&name.name, fv, name.span, is_const);
        if is_const && checker.env.len() == 1 {
            checker.local_consts.insert(name.name.clone());
        }
    }
    // Pre-bind state variables so self-references in the initializer don't
    // produce spurious "undefined variable" errors — Z0013 already catches
    // the semantic issue of reading state inside its own initializer.
    if is_state {
        let fv = checker.unifier.fresh_var_at(name.span, "state initializer");
        checker.define_var_at(&name.name, fv, name.span, is_const);
    }
    let errors_before = checker.errors.len();
    // If the initializer had a parse/lex error, mark the declaration as
    // poisoned so unused-variable and discarded-tail warnings are suppressed
    // for it — the declaration itself is already broken.
    let value_span = value.span();
    if checker.errors.len() > errors_before
        || checker.errors.iter().any(|e| {
            e.span
                .is_some_and(|s| s.start <= value_span.end && s.end >= value_span.start)
        })
    {
        checker.poisoned_decls.insert(name.name.clone());
    }
    // Z0013: read of `state` inside its own initializer.
    if is_state && expr_refers_to_name(checker, value, &name.name) {
        let mut diag = DiagKind::ReadOfStateBeforeInit {
            name: name.name.clone(),
            span: name.span,
            custom_message: Some(format!(
                "read of `state` `{}` inside its own initializer\
 hint: initialize `{}` without referencing itself",
                name.name, name.name
            )),
        }
        .into_raw();
        diag.span = Some(name.span);
        checker.errors.push(diag);
    }
    let mut vt;
    // D1: `state` is module-level only in v1. At top level the env stack
    // has exactly one entry (the module scope). Inside any function/block
    // it's deeper.
    if is_state && checker.env.len() != 1 {
        let mut diag = DiagKind::StateUsedOutsideModuleLevel {
            span: name.span,
            custom_message: Some(
                "`state` is only allowed at module level in v1\
 hint: move the declaration to the top level of the module"
                    .into(),
            ),
        }
        .into_raw();
        diag.span = Some(name.span);
        checker.errors.push(diag);
    }
    // Phase 2.2: inherit `std.http` route tables across server
    // builder chains (`s2 := s.route_get(...)`, `s2 := s`).
    checker.propagate_http_routes(&name.name, value);
    if let Some(ann) = ty {
        let gens = checker.current_generics.clone();
        let at = checker.ast_to_type(ann, &gens);
        // Integer literals become inference variables in numeric annotation
        // contexts (e.g. `x: float = 1` binds `1` to `float`), defaulting to
        // `int` at module end if still unresolved.
        let vt = if let Expr::Int { value: _, span, .. } = value {
            if matches!(at, Type::Int | Type::Float) {
                let Type::Var(id) = checker.unifier.fresh_var_at(*span, "integer literal") else {
                    unreachable!("fresh_var_at always returns Type::Var")
                };
                checker.infer_ctxt.vars.push(VarData {
                    origin: VarOrigin {
                        span: *span,
                        reason: "integer literal",
                    },
                    value: Type::Var(id),
                    default: Some(Type::Int),
                });
                let _ = checker.unifier.unify(&Type::Var(id), &at);
                Type::Var(id)
            } else {
                checker.check_expr_impl(value)
            }
        } else {
            checker.check_expr_impl(value)
        };
        // Re-resolve after unification may have bound vt.
        let vt = checker.unifier.resolve(&vt);
        // Record the span type so `type_of` can resolve it — needed e.g. by
        // `sqlz.query`'s `__struct:` row-mapping marker (recorded only for
        // annotated decls; unannotated decls use `check_expr` above which
        // already records span types).
        if checker.needs_span_types {
            let key = checker.scope_key(value.span());
            checker.span_types.insert(key, vt.clone());
        }
        // Warn about shadowing - value has been checked, probe should be marked
        checker.warn_if_shadowed_decl(probe, value, ty.is_some(), is_const);
        if let Err(mut e) = checker.unifier.unify(&vt, &at) {
            // Sherlock: point at the fix direction. Skip the
            // note while the value type is still uninferred
            // (`?0` helps nobody).
            let mut notes = Vec::new();
            let vt_r = checker.unifier.resolve(&vt);
            if !matches!(vt_r, Type::Var(_)) {
                notes.push(format!(
                    "to fix: change the annotation to `{vt_r}` or convert the value"
                ));
            }
            e.context = Some(format!("variable `{}`", name.name));
            // Secondary labels: point at the value ("found int here") and at
            // the declared annotation ("expected `float` here"), so both ends
            // of the mismatch are visible.
            e.left_span = Some(value.span());
            e.right_span = Some(ann.span);
            checker.report_mismatch_with_notes(e, ann.span, notes);
        } else {
            // Bind to the expected annotation type so downstream uses are
            // consistent with the declaration, then return early instead of
            // binding the inferred union type that doesn't fit.
            checker.define_var_at(&name.name, vt.clone(), name.span, is_const);
            if checker.env.len() == 1 {
                checker.new_bindings.insert(name.name.clone(), vt.clone());
            }
            return vt;
        }
        return vt;
    } else {
        // Unannotated declaration: infer freely without an expectation.
        vt = checker.check_expr(value);
        // Phase 6: an inferred heterogeneous literal must not bind a stored
        // `Type::Union` — reject it here, where there is no expected type to
        // validate against. Annotated and assigned-to-typed-target literals
        // are handled by unification + `find_union_violation` at the
        // expected-type site (they emit "type mismatch" against the
        // annotation/target instead).
        if let Some(kinds) = heterogeneous_container_kinds(&vt) {
            let mut diag = DiagKind::HeterogeneousLiteralElementTypes {
                span: value.span(),
                element_types: kinds,
                custom_message: None,
            }
            .into_raw();
            diag.span = Some(value.span());
            checker.errors.push(diag);
            vt = Type::Error;
        }
        // Warn about shadowing - value has been checked, probe should be marked
        checker.warn_if_shadowed_decl(probe, value, ty.is_some(), is_const);
    }
    // D6: a `state` may not hold a closure/function value (or any type
    // containing one), because closures capture by reference through
    // shared heap cells and would smuggle unsynchronized shared cells
    // across tasks.
    if is_state {
        let rt_d6 = checker.unifier.resolve_deep(&vt);
        if type_contains_func(rt_d6) {
            let mut diag = DiagKind::StateHoldsClosureFunctionType {
                span: name.span,
                custom_message: Some(format!(
                    "`state` cannot hold a closure or function value ({})\\n\\
                 hint: store the data the closure needs instead of the closure itself",
                    name.name
                )),
            }
            .into_raw();
            diag.span = Some(name.span);
            checker.errors.push(diag);
        }
        checker.state_names.insert(name.name.clone());
    }
    let rt = checker.unifier.resolve_deep(&vt); // Variant types (Option/Result/Enum) may carry unconstrained payload vars
                                                // that get resolved by later usage (e.g. `.unwrap_or(7)` on `.none`).
                                                // Defer those to span type resolution; other unconstrained vars still
                                                // error here (e.g. closure param types in `f := |x| x`).
    if matches!(rt, Type::Option(_) | Type::Result(_, _) | Type::Enum(_, _)) {
        checker.define_var_at(&name.name, rt.clone(), name.span, is_const);
        if checker.env.len() == 1 {
            checker.new_bindings.insert(name.name.clone(), rt.clone());
        }
        return rt;
    }
    if contains_var(&rt) {
        let mut d = rt.clone();
        default_variant_vars(&mut d);
        if contains_var(&d) {
            // Defer ALL types with unresolved vars: a bare name like
            // `n := task.join(h2)` gets a fresh var for the return type,
            // which may be constrained by later usages (e.g. `n + 1` binds
            // it to `int`). If nothing constrains it, the error is reported
            // at module end (see check_program_impl).
            checker.deferred_type_errors.push((
                name.name.clone(),
                decl_span,
                value_to_string(value),
            ));
            checker.define_var_at(&name.name, rt.clone(), name.span, is_const);
            if checker.env.len() == 1 {
                checker.new_bindings.insert(name.name.clone(), vt.clone());
            }
            return rt;
        }
    }
    if checker.env.len() == 1 {
        checker.new_bindings.insert(name.name.clone(), vt.clone());
    }
    checker.define_var_at(&name.name, rt.clone(), name.span, is_const);
    // Type inference hint: if the inferred type is still a variable,
    // suggest a type annotation based on the value expression.
    // Use deep resolution so nested vars (e.g. `Array(Option(Var))` where the
    // var was bound during merge) are resolved, avoiding false positives.
    if contains_var(&checker.unifier.resolve_deep(&vt))
        && !is_unresolved_container(&checker.unifier.resolve_deep(&vt))
    {
        // Context-informed suggestion: if the variable has been used in a
        // concrete way (arithmetic, index, string context, unified with a
        // type), suggest that type instead of a guess from the initializer.
        let suggested_type = checker.usage_context.get(&name.name).map_or_else(
            || suggest_type_for_expr(value),
            |ctx| {
                if ctx.used_arithmetic || ctx.used_as_index {
                    "int".to_string()
                } else if ctx.used_as_string {
                    "str".to_string()
                } else if let Some(ty) = &ctx.unified_with {
                    ty.to_string()
                } else {
                    suggest_type_for_expr(value)
                }
            },
        );
        let fixit_replacement = format!(
            "{}: {} = {}",
            name.name,
            suggested_type,
            value_to_string(value)
        );
        let mut diag = DiagKind::TypeInferenceFailed {
            name: name.name.clone(),
            span: name.span,
            custom_message: Some(format!("cannot infer type of `{}`", name.name)),
        }
        .into_raw();
        diag.span = Some(name.span);
        diag = diag
            .with_note(format!(
                "write `{} := {}` or add a type annotation",
                name.name, suggested_type
            ))
            .with_fixit(FixIt::safe(
                name.span,
                fixit_replacement,
                "add type annotation",
            ));
        checker.errors.push(diag);
    }
    if is_const && checker.env.len() == 1 {
        checker.local_consts.insert(name.name.clone());
    }
    rt
}

fn check_stmt_import(
    checker: &mut Checker,
    path: &[String],
    alias: &Option<String>,
    items: &[ImportItem],
    span: Span,
) -> Type {
    if items.is_empty() {
        // Full module import: track namespace for unused-import warnings.
        let ns = alias
            .as_ref()
            .cloned()
            .or_else(|| path.last().cloned())
            .unwrap_or_default();
        checker.imports.push((ns.clone(), span));
        // Remember the module behind an aliased head (`m` →
        // `std.math`) for const/call diagnostics.
        checker
            .module_aliases
            .entry(ns.clone())
            .or_insert_with(|| path.join("."));
        // Full-path uses (`std.chan.send` under
        // `import std.chan`) must count for unused-import
        // tracking too — see scope.rs.
        checker
            .import_aliases
            .entry(ns)
            .or_insert_with(|| path.join("."));
    } else {
        // Selective/wildcard import: track each imported name.
        // Record bare→qualified aliases for call-site fallback
        // (generic functions have no value binding to find).
        let eff_ns = alias
            .as_ref()
            .cloned()
            .or_else(|| path.last().cloned())
            .unwrap_or_default();
        // Canonical namespace (import path joined) — used so bare/wildcard
        // selective-import aliases point at the canonical key under which
        // the function was registered (canonical namespacing, #380 fix).
        let canon_ns = path.join(".");
        for item in items {
            let name = match item {
                ImportItem::Wildcard { .. } => {
                    // Wildcard: track the module namespace.
                    for k in checker.funcs.keys().cloned().collect::<Vec<_>>() {
                        if let Some(bare) = k.strip_prefix(&format!("{canon_ns}.")) {
                            if !bare.is_empty() && !bare.contains('.') {
                                checker.import_aliases.entry(bare.to_string()).or_insert(k);
                            }
                        }
                    }
                    eff_ns.clone()
                }
                ImportItem::Named {
                    name,
                    alias: item_alias,
                    ..
                } => {
                    let target = item_alias.clone().unwrap_or_else(|| name.clone());
                    checker
                        .import_aliases
                        .entry(target.clone())
                        .or_insert_with(|| format!("{canon_ns}.{name}"));
                    target
                }
            };
            checker.imports.push((name, span));
        }
    }
    Type::Unit
}

fn check_stmt_func(checker: &mut Checker, stmt: &Stmt, span: Span) -> Type {
    let fname = Checker::func_name(stmt);
    let sig = match zz_checker_core::lookup_std(&checker.funcs, &fname) {
        Some(s) => s.clone(),
        None => {
            let mut diag = DiagKind::NestedFunctionNotSupported {
                span,
                custom_message: Some(format!(
                    "nested function `{fname}` is not supported; use a closure (`|params| body`) instead"
                )),
            }
            .into_raw();
            diag.span = Some(span);
            checker.errors.push(diag);
            return Type::Unit;
        }
    };
    // Extern functions have no ZZ body — already registered in Pass 1d.
    if sig.is_extern {
        return Type::Unit;
    }
    // Scope span recording to this function: spans repeat
    // across modules, so the typed map keys (scope, span).
    checker.scope.push(std::sync::Arc::from(fname));
    checker.check_func_body(stmt, &sig);
    checker.scope.pop();
    Type::Unit
}

fn check_stmt_link(checker: &mut Checker, lib: &str, span: Span) -> Type {
    if lib.trim().is_empty() {
        let mut diag = DiagKind::LinkDirectiveError {
            span,
            custom_message: Some("`@link` requires a non-empty library name".into()),
        }
        .into_raw();
        diag.span = Some(span);
        checker.errors.push(diag);
    } else if !checker.link_libs.iter().any(|l| l == lib) {
        checker.link_libs.push(lib.to_string());
    }
    Type::Unit
}

fn check_stmt_impl(checker: &mut Checker, name: &[String], methods: &[Stmt]) -> Type {
    let type_name = name.join(".");
    for method in methods {
        if let Stmt::Func { .. } = method {
            let method_name = Checker::func_name(method);
            let full_name = format!("{}.{}", type_name, method_name);
            // Declaring a method is not using it; the method is marked used
            // only at a call site (check_call). Tracking declarations here
            // previously made every impl method look "used", suppressing the
            // unused-impl-method warning entirely.
            let sig = zz_checker_core::lookup_std(&checker.funcs, &full_name)
                .unwrap()
                .clone();
            checker.scope.push(std::sync::Arc::from(full_name));
            checker.check_func_body(method, &sig);
            checker.scope.pop();
        }
    }
    Type::Unit
}

fn check_stmt_return(checker: &mut Checker, value: &Option<Expr>, span: Span) -> Type {
    let ret = match checker.current_ret.clone() {
        Some(r) => r,
        None => {
            let mut diag = DiagKind::ControlFlowOutsideContext {
                keyword: "return".into(),
                span,
                custom_message: Some("`return` outside of a function".into()),
            }
            .into_raw();
            diag.span = Some(span);
            checker.errors.push(diag);
            return Type::Unit;
        }
    };
    match value {
        Some(v) => {
            // Check for Result/Option return hint first (e.g. returning
            // unwrapped `Result<T, E>` where `T` is expected). This needs
            // the value type resolved, so check_expr_impl once for the hint.
            let vt_hint = checker.check_expr_impl(v);
            let hint_handled = checker.report_result_return_hint(&vt_hint, &ret, v.span());
            // Propagate the declared return type as an expectation so integer
            // literals bind to it directly (e.g. `return 1` for `-> float`)
            // and secondary labels point at both the value and the ret type.
            // Skipped when the hint was already handled to avoid duplicate
            // diagnostics.
            let vt = if hint_handled {
                vt_hint
            } else {
                checker.check_expr_expect(
                    v,
                    &crate::Expectation::HasType(ret.clone()),
                    checker.current_ret_span,
                )
            };
            // Unification succeeded, but a heterogeneous literal may have
            // produced a union whose members don't all fit the return type.
            // Reject any inferred union member that does not fit.
            if !hint_handled {
                if let Some((member, expected)) = find_union_violation(checker, &vt, &ret) {
                    let vt_r = checker.unifier.resolve_deep(&vt);
                    let ret_r = checker.unifier.resolve_deep(&ret);
                    let mut notes = Vec::new();
                    notes.push(format!(
                        "returned element `{member}` does not fit expected type `{expected}`"
                    ));
                    notes.push(format!(
                        "to fix: convert `{member}` to `{expected}`, or change the return type to `{vt_r}`"
                    ));
                    let e = UnifyError {
                        message: "type mismatch".into(),
                        left: vt_r.to_string(),
                        right: ret_r.to_string(),
                        context: None,
                        left_span: None,
                        right_span: checker.current_ret_span,
                        left_ty: Box::new(vt_r),
                        right_ty: Box::new(ret_r),
                    };
                    checker.report_mismatch_with_notes(e, v.span(), notes);
                }
            }
            // A `return` diverges: it never yields a value to the
            // enclosing block. Its statement type is `Never`
            // (bottom): it vanishes from if/match joins without
            // constraining sibling arms, while the function's
            // fall-through type is still verified against its
            // signature in `check_func_body` — so divergent
            // arms can never mask a wrong-typed value path.
            Type::Never
        }
        None => {
            if let Err(mut e) = checker.unifier.unify(&Type::Unit, &ret) {
                e.right_span = checker.current_ret_span;
                checker.report_mismatch(e, span);
            }
            Type::Unit
        }
    }
}

fn check_stmt_expr(checker: &mut Checker, e: &Expr) -> Type {
    // A bare `match` statement discards the match value: tell
    // `check_match` so bare `Result`/`Option` arm bodies warn
    // (they never pass through this arm themselves). Tails
    // are values, not discards.
    let prev_discard = std::mem::replace(
        &mut checker.direct_discard,
        matches!(e, Expr::Match { .. }) && !checker.tail_is_value,
    );
    let t = checker.check_expr(e);
    checker.direct_discard = prev_discard;
    // Sherlock: a discarded `Result`/`Option` silently drops
    // errors — unless this tail is the block's value.
    if !checker.tail_is_value {
        checker.warn_if_discarded(e, &t);
    }
    // D2/D3: an `Expr` statement never assigns, so it can only READ
    // state (read-only state access). Outside `atomic { }` any call is
    // allowed — state reads are snapshotted atomically at lowering
    // time. Inside `atomic { }` blocking natives are still rejected (D3).
    if checker.atomic_depth > 0 {
        check_for_blocking_natives(checker, e, e.span());
    }
    t
}

fn check_stmt_break(checker: &mut Checker, span: Span) -> Type {
    if checker.loop_depth == 0 {
        let mut diag = DiagKind::ControlFlowOutsideContext {
            keyword: "break".into(),
            span,
            custom_message: Some("`break` outside of a loop".into()),
        }
        .into_raw();
        diag.span = Some(span);
        diag = diag.with_note("wrap in `loop`, `while`, or `for`");
        checker.errors.push(diag);
    }
    Type::Unit
}

fn check_stmt_continue(checker: &mut Checker, span: Span) -> Type {
    if checker.loop_depth == 0 {
        let mut diag = DiagKind::ControlFlowOutsideContext {
            keyword: "continue".into(),
            span,
            custom_message: Some("`continue` outside of a loop".into()),
        }
        .into_raw();
        diag.span = Some(span);
        diag = diag.with_note("wrap in `loop`, `while`, or `for`");
        checker.errors.push(diag);
    }
    Type::Unit
}

fn check_stmt_defer(checker: &mut Checker, expr: &Expr, span: Span) -> Type {
    if checker.current_ret.is_none() {
        let mut diag = DiagKind::ControlFlowOutsideContext {
            keyword: "defer".into(),
            span,
            custom_message: Some("`defer` outside of a function".into()),
        }
        .into_raw();
        diag.span = Some(span);
        checker.errors.push(diag);
    }
    let prev_discard = std::mem::replace(
        &mut checker.direct_discard,
        matches!(expr, Expr::Match { .. }),
    );
    let t = checker.check_expr(expr);
    checker.direct_discard = prev_discard;
    // Deferred results still vanish — same must-use rule.
    checker.warn_if_discarded(expr, &t);
    Type::Unit
}

fn check_stmt_destructure(checker: &mut Checker, pat: &Pattern, value: &Expr) -> Type {
    fn has_or(pat: &Pattern) -> bool {
        match pat {
            Pattern::Or { .. } => true,
            Pattern::Variant { arg: Some(a), .. } => has_or(a),
            Pattern::Tuple { pats, .. } => pats.iter().any(has_or),
            _ => false,
        }
    }
    if has_or(pat) {
        let mut diag = DiagKind::PatternDoesNotMatchScrutinee {
            pattern: "|".into(),
            ty: "match arm".into(),
            span: pat.span(),
            custom_message: Some("or-patterns (`|`) are only allowed in match arms".into()),
        }
        .into_raw();
        diag.span = Some(pat.span());
        checker.errors.push(diag);
    }
    // #518: `a, b := f(b)` re-declares the body-scoped `b` from
    // the untouched outer value every iteration, exactly like the
    // single-binding form above.
    let mark = checker.shadow_probes.len();
    for (bound, bound_span) in super::pattern_bindings(pat) {
        checker.begin_shadow_probe(bound, bound_span);
    }
    let vt = checker.check_expr(value);
    checker.warn_if_shadowed_destructure(mark);
    let vt = checker.unifier.resolve(&vt);
    checker.bind_pattern(pat, &vt);
    Type::Unit
}

fn check_stmt_assign(checker: &mut Checker, target: &Expr, value: &Expr, span: Span) -> Type {
    // `_ = expr` — evaluate `expr` for effect, drop the value.
    // `_` is never a real binding, so there is nothing to assign
    // to: type-check the RHS and return unit without const-checking
    // or unifying against a target type.
    if let Expr::Ident { name, .. } = target {
        if name == "_" {
            let _ = checker.check_expr(value);
            return Type::Unit;
        }
    }

    // Reject assignment to immutable (`const`) variables. The target is an
    // `Ident` in plain programs and a `Path` (e.g. `ns.x`) after
    // the loader namespaces top-level bindings.
    checker.reject_const_target(target);
    let errors_before = checker.errors.len();
    let tt = checker.check_assign_target(target);
    let vt = checker.check_expr(value);
    // Phase 2.2: `s = s.route_get(...)` keeps the same root, but
    // `t = s.route_get(...)` must inherit `s`'s table under `t`.
    match target {
        Expr::Ident { name, .. } => checker.propagate_http_routes(name, value),
        Expr::Path { parts, .. } => checker.propagate_http_routes(&parts.join("."), value),
        _ => {}
    }
    if checker.errors.len() == errors_before {
        // A target built from an empty literal (`n := []` → `Array(Var)`,
        // `m := {}` → `Dict(Var, Var)`) has a placeholder element var whose
        // real type is the subject of the Z0071 usage hint, not of an
        // assignment check: unifying `Array(Var)` with `Int` here would emit a
        // spurious Z0002 alongside it. Only those placeholder vars qualify —
        // a var that came from a generic call (`xs := empty()`) is a genuine
        // inference hole that the assignment must unify, so that later uses
        // like `xs = [Circle { r: 1 }]` pin the element type.
        let target_is_unresolved_container = {
            let tt_r = checker.unifier.resolve_deep(&tt);
            let is_empty_literal_var =
                |t: &Type| matches!(t, Type::Var(id) if checker.empty_container_vars.contains(id));
            match &tt_r {
                Type::Array(inner) => is_empty_literal_var(inner),
                Type::Dict(k, v) => is_empty_literal_var(k) && is_empty_literal_var(v),
                _ => false,
            }
        };
        if !target_is_unresolved_container {
            if let Err(mut e) = checker.unifier.unify(&vt, &tt) {
                // Point the caret at the assigned value (not the whole
                // statement) and name the target, so `p.x = "s"` reads
                // "expected `int` for `field `x``, found `str`".
                e.context = assignment_context(target);
                e.left_span = Some(value.span());
                e.right_span = Some(target.span());
                checker.report_mismatch(e, value.span());
            } else {
                // Unification succeeded, but a heterogeneous literal may have
                // produced a union whose members don't all fit the target type.
                // Reject any inferred union member that does not fit.
                if let Some((member, expected)) = find_union_violation(checker, &vt, &tt) {
                    let vt_r = checker.unifier.resolve_deep(&vt);
                    let tt_r = checker.unifier.resolve_deep(&tt);
                    let mut notes = Vec::new();
                    notes.push(format!(
                        "array element `{member}` does not fit expected element type `{expected}`"
                    ));
                    let e = UnifyError {
                        message: "type mismatch".into(),
                        left: vt_r.to_string(),
                        right: tt_r.to_string(),
                        context: assignment_context(target),
                        left_span: None,
                        right_span: Some(target.span()),
                        left_ty: Box::new(vt_r),
                        right_ty: Box::new(tt_r),
                    };
                    checker.report_mismatch_with_notes(e, value.span(), notes);
                }
            } // closes `else`
        } // closes `if !target_is_unresolved_container`
    }
    // D2/D3: if this assignment WRITES a state variable (target is state),
    // enforce auto-atomic safety on all expressions — a non-whitelisted call
    // in the value keeps Z0014 (check-then-act must be atomic). If the
    // target is local but the value merely READS state, that's read-only
    // state access: any call is allowed, state reads are snapshotted
    // atomically at lowering time.
    let writes_state = expr_references_state(checker, target);
    let reads_state = expr_references_state(checker, value);
    if writes_state {
        if checker.atomic_depth > 0 {
            check_for_blocking_natives(checker, target, span);
            check_for_blocking_natives(checker, value, span);
        } else {
            check_whitelist_only(checker, target, span);
            check_whitelist_only(checker, value, span);
        }
    } else if reads_state {
        // Read-only state access: nothing to enforce here.
    }
    Type::Unit
}

/// Report a struct-literal field whose inferred type is a union with a member
/// that does not fit the field's declared type. Unification's union rule is
/// "any member fits", so `Box { v: xs[1] }` where `xs: [int | str]` unifies
/// happily and then traps at runtime; reject the escaping member here. Does
/// nothing when the value fits.
pub(crate) fn report_field_union_violation(
    checker: &mut Checker,
    struct_name: &str,
    field: &str,
    value: &Type,
    expected: &Type,
    span: Span,
) {
    let Some((member, expected_member)) = find_union_violation(checker, value, expected) else {
        return;
    };
    let vt_r = checker.unifier.resolve_deep(value);
    let exp_r = checker.unifier.resolve_deep(expected);
    let e = UnifyError {
        message: "type mismatch".into(),
        left: vt_r.to_string(),
        right: exp_r.to_string(),
        context: Some(format!("field `{field}` of `{struct_name}`")),
        left_span: None,
        right_span: None,
        left_ty: Box::new(vt_r),
        right_ty: Box::new(exp_r),
    };
    checker.report_mismatch_with_notes(
        e,
        span,
        vec![format!(
            "field value `{member}` does not fit expected type `{expected_member}`"
        )],
    );
}

/// Human-readable name for an assignment target, used as the `context` of a
/// mismatch message (`expected `int` for `variable `x``, found `str``).
fn assignment_context(target: &Expr) -> Option<String> {
    match target {
        Expr::Ident { name, .. } => Some(format!("variable `{name}`")),
        Expr::Path { parts, .. } if !parts.is_empty() => {
            Some(format!("variable `{}`", parts.join(".")))
        }
        Expr::Field { name, .. } => Some(format!("field `{name}`")),
        Expr::Index { .. } => Some("array element".to_string()),
        _ => None,
    }
}

/// After `unify(inferred, expected)` has succeeded, walk both types and reject
/// any inferred `Union` member that does not fit the concrete expected type at
/// the same structural position.
///
/// Unification's union rule is "matches if any member fits" (loose direction),
/// so `[int | str]` unifies with `[int]` on the `int` member and `str` slips
/// through. This is the sound reverse: union-vs-concrete requires *all*
/// members to fit. Concrete-vs-union stays allowed (a value fits a union if
/// any member matches), and union-vs-union was already validated by unify.
///
/// Returns the first offending `(inferred_member, expected_type)` pair.
pub(crate) fn find_union_violation(
    checker: &mut Checker,
    inferred: &Type,
    expected: &Type,
) -> Option<(Type, Type)> {
    let inf = checker.unifier.resolve_deep(inferred);
    let exp = checker.unifier.resolve_deep(expected);
    match (&inf, &exp) {
        // Structural positions: recurse so nested unions inside arrays,
        // options, results, tuples, dicts are checked against their concrete
        // expected counterpart.
        (Type::Array(a), Type::Array(b)) => find_union_violation(checker, a, b),
        (Type::Option(a), Type::Option(b)) => find_union_violation(checker, a, b),
        (Type::Result(a, ea), Type::Result(b, eb)) => {
            find_union_violation(checker, a, b).or_else(|| find_union_violation(checker, ea, eb))
        }
        (Type::Tuple(a), Type::Tuple(b)) if a.len() == b.len() => a
            .iter()
            .zip(b)
            .find_map(|(x, y)| find_union_violation(checker, x, y)),
        (Type::Dict(ka, va), Type::Dict(kb, vb)) => {
            find_union_violation(checker, ka, kb).or_else(|| find_union_violation(checker, va, vb))
        }
        // Inferred union at a concrete expected position: every member must fit.
        (Type::Union(ms), _) if !matches!(exp, Type::Union(_)) => {
            for m in ms {
                if !member_fits(checker, m, &exp) {
                    return Some((m.clone(), exp.clone()));
                }
            }
            None
        }
        // Concrete inferred vs union expected: loose direction — unification
        // already validated it. Different constructors: already validated.
        _ => None,
    }
}

/// Does inferred member `m` fit concrete `expected`? A nested union member
/// must have all its sub-members fit; concrete members must be equal. An
/// unbound variable is compatible with anything (still undetermined).
pub(crate) fn member_fits(checker: &mut Checker, m: &Type, expected: &Type) -> bool {
    let mm = checker.unifier.resolve_deep(m);
    let ee = checker.unifier.resolve_deep(expected);
    match (&mm, &ee) {
        (Type::Var(_), _) | (_, Type::Var(_)) => true,
        (Type::Union(ms), _) if !matches!(ee, Type::Union(_)) => {
            ms.iter().all(|sub| member_fits(checker, sub, &ee))
        }
        (Type::Array(a), Type::Array(b)) => member_fits(checker, a, b),
        (Type::Option(a), Type::Option(b)) => member_fits(checker, a, b),
        (Type::Result(a, ea), Type::Result(b, eb)) => {
            member_fits(checker, a, b) && member_fits(checker, ea, eb)
        }
        (Type::Tuple(a), Type::Tuple(b)) if a.len() == b.len() => {
            a.iter().zip(b).all(|(x, y)| member_fits(checker, x, y))
        }
        (Type::Dict(ka, va), Type::Dict(kb, vb)) => {
            member_fits(checker, ka, kb) && member_fits(checker, va, vb)
        }
        _ => mm == ee,
    }
}

/// If `ty` is an array or dict whose element/value position is a
/// multi-member union (i.e. a heterogeneous inferred literal), return the
/// member type names. Returns `None` for homogeneous, single-type, or
/// annotated containers — those are validated at the expected-type site by
/// unification + [`find_union_violation`] instead.
fn heterogeneous_container_kinds(ty: &Type) -> Option<Vec<String>> {
    match ty {
        Type::Array(inner) => match &**inner {
            Type::Union(members) if members.len() > 1 => {
                Some(members.iter().map(|m| m.to_string()).collect())
            }
            _ => None,
        },
        Type::Dict(_k, v) => match &**v {
            Type::Union(members) if members.len() > 1 => {
                Some(members.iter().map(|m| m.to_string()).collect())
            }
            _ => None,
        },
        _ => None,
    }
}

fn check_stmt_compound_assign(
    checker: &mut Checker,
    target: &Expr,
    op: BinOp,
    value: &Expr,
    span: Span,
) -> Type {
    // `target OP= value` checks exactly like
    // `target = target OP value`: same const rule, same
    // target rules, same binary-op rules (check_binary
    // re-checks both sides, so float promotion, int-only
    // bitwise, and error messages are identical).
    checker.reject_const_target(target);
    let errors_before = checker.errors.len();
    let tt = checker.check_assign_target(target);
    let bt = checker.check_binary(op, target, value, span);
    // Phase 2.2: same route-table propagation as `=`.
    match target {
        Expr::Ident { name, .. } => checker.propagate_http_routes(name, value),
        Expr::Path { parts, .. } => checker.propagate_http_routes(&parts.join("."), value),
        _ => {}
    }
    if checker.errors.len() == errors_before {
        if let Err(e) = checker.unifier.unify(&bt, &tt) {
            checker.report_mismatch(e, span);
        }
    }
    // D2/D3: if this compound assignment WRITES a state variable (target is
    // state), enforce auto-atomic safety. If the target is local but the
    // value merely READS state, that's read-only state access: any call is
    // allowed, state reads are snapshotted atomically at lowering time.
    let writes_state = expr_references_state(checker, target);
    let reads_state = expr_references_state(checker, value);
    if writes_state {
        if checker.atomic_depth > 0 {
            check_for_blocking_natives(checker, target, span);
            check_for_blocking_natives(checker, value, span);
        } else {
            check_whitelist_only(checker, target, span);
            check_whitelist_only(checker, value, span);
        }
    } else if reads_state {
        // Read-only state access: nothing to enforce here.
    }
    Type::Unit
}

fn check_stmt_for(
    checker: &mut Checker,
    vars: &[zz_span_ast::ast::Ident],
    iter: &Expr,
    body: &zz_span_ast::ast::Block,
    span: Span,
) -> Type {
    let it = checker.check_expr(iter);
    let it = checker.unifier.resolve(&it);
    match vars.len() {
        0 => {
            let mut diag = DiagKind::EnumInitError {
                name: "for-loop".into(),
                span,
                custom_message: Some("internal: for-loop with no variables".into()),
            }
            .into_raw();
            diag.span = Some(span);
            checker.errors.push(diag);
        }
        1 => check_for_single(checker, vars, it, body, span),
        2 => check_for_pair(checker, vars, it, body, span),
        _ => {
            let mut diag = DiagKind::EnumInitError {
                name: "for-loop".into(),
                span,
                custom_message: Some(
                    "for loop supports at most 2 variables (e.g. `for k, v in dict` or `for i, x in xs.enumerate()`)".into(),
                ),
            }
            .into_raw();
            diag.span = Some(span);
            checker.errors.push(diag);
        }
    }
    Type::Unit
}

fn check_for_single(
    checker: &mut Checker,
    vars: &[zz_span_ast::ast::Ident],
    it: Type,
    body: &zz_span_ast::ast::Block,
    span: Span,
) {
    let elem = match it {
        Type::Array(elem) => *elem,
        Type::Bytes => Type::Int,
        Type::Range(elem) => *elem,
        Type::Dict(_k, _v) => {
            // for x in dict → iterates keys
            *_k
        }
        Type::Var(_) => {
            let mut diag = DiagKind::CannotIterateValue {
                ty: "<inferred>".into(),
                span,
                custom_message: Some(
                    "cannot iterate a value whose type could not be inferred".into(),
                ),
            }
            .into_raw();
            diag.span = Some(span);
            checker.errors.push(diag);
            Type::Unit
        }
        other => {
            let mut diag = DiagKind::CannotIterateValue {
                ty: format!("{other}"),
                span,
                custom_message: None,
            }
            .into_raw();
            diag.span = Some(span);
            checker.errors.push(diag);
            Type::Unit
        }
    };
    checker.push_scope();
    checker.define_binding_at(&vars[0].name, elem, vars[0].span, false);
    checker.loop_depth += 1;
    checker.check_block_discarded(body);
    checker.loop_depth -= 1;
    checker.pop_scope();
}

fn check_for_pair(
    checker: &mut Checker,
    vars: &[zz_span_ast::ast::Ident],
    it: Type,
    body: &zz_span_ast::ast::Block,
    span: Span,
) {
    match it {
        Type::Dict(k, v) => {
            checker.push_scope();
            checker.define_binding_at(&vars[0].name, *k, vars[0].span, false);
            checker.define_binding_at(&vars[1].name, *v, vars[1].span, false);
            checker.loop_depth += 1;
            checker.check_block_discarded(body);
            checker.loop_depth -= 1;
            checker.pop_scope();
        }
        Type::Array(elem) => {
            match checker.unifier.resolve(&elem) {
                Type::Tuple(pair) if pair.len() == 2 => {
                    checker.push_scope();
                    checker.define_binding_at(&vars[0].name, pair[0].clone(), vars[0].span, false);
                    checker.define_binding_at(&vars[1].name, pair[1].clone(), vars[1].span, false);
                    checker.loop_depth += 1;
                    checker.check_block_discarded(body);
                    checker.loop_depth -= 1;
                    checker.pop_scope();
                }
                Type::Var(_) => {
                    // Element type not yet inferred
                    // (e.g. generic): fresh vars; body
                    // usage constrains them later.
                    let k_var = checker.unifier.fresh_var_at(vars[0].span, "dict key");
                    let v_var = checker.unifier.fresh_var_at(vars[1].span, "dict value");
                    checker.push_scope();
                    checker.define_binding_at(&vars[0].name, k_var, vars[0].span, false);
                    checker.define_binding_at(&vars[1].name, v_var, vars[1].span, false);
                    checker.loop_depth += 1;
                    checker.check_block_discarded(body);
                    checker.loop_depth -= 1;
                    checker.pop_scope();
                }
                other => {
                    let mut diag = DiagKind::CannotIterateValue {
                        ty: format!("{other}"),
                        span,
                        custom_message: Some(format!(
                            "expected a dictionary or an array of tuples for `for k, v in ...`, got `{other}`"
                        )),
                    }
                    .into_raw();
                    diag.span = Some(span);
                    checker.errors.push(diag);
                    checker.push_scope();
                    checker.define_binding_at(&vars[0].name, Type::Unit, vars[0].span, false);
                    checker.define_binding_at(&vars[1].name, Type::Unit, vars[1].span, false);
                    checker.loop_depth += 1;
                    checker.check_block_discarded(body);
                    checker.loop_depth -= 1;
                    checker.pop_scope();
                }
            }
        }
        Type::Var(_) => {
            let mut diag = DiagKind::CannotIterateValue {
                ty: "<inferred>".into(),
                span,
                custom_message: Some(
                    "cannot iterate a value whose type could not be inferred".into(),
                ),
            }
            .into_raw();
            diag.span = Some(span);
            checker.errors.push(diag);
            checker.push_scope();
            checker.define_binding_at(&vars[0].name, Type::Unit, vars[0].span, false);
            checker.define_binding_at(&vars[1].name, Type::Unit, vars[1].span, false);
            checker.loop_depth += 1;
            checker.check_block_discarded(body);
            checker.loop_depth -= 1;
            checker.pop_scope();
        }
        other => {
            let mut diag = DiagKind::CannotIterateValue {
                ty: format!("{other}"),
                span,
                custom_message: Some(format!(
                    "expected a dictionary for `for k, v in ...`, got `{other}`"
                )),
            }
            .into_raw();
            diag.span = Some(span);
            checker.errors.push(diag);
            checker.push_scope();
            checker.define_binding_at(&vars[0].name, Type::Unit, vars[0].span, false);
            checker.define_binding_at(&vars[1].name, Type::Unit, vars[1].span, false);
            checker.loop_depth += 1;
            checker.check_block_discarded(body);
            checker.loop_depth -= 1;
            checker.pop_scope();
        }
    }
}

/// Returns true if `t` is or contains a closure/function type.
/// Used by D6: a `state` may not hold a function value.
fn type_contains_func(t: zz_types::Type) -> bool {
    use zz_types::Type;
    match t {
        Type::Func(_, _) => true,
        Type::Array(inner) => type_contains_func(inner.as_ref().clone()),
        Type::Dict(_, v) => type_contains_func(v.as_ref().clone()),
        Type::Tuple(items) => items.iter().any(|i| type_contains_func(i.clone())),
        Type::Option(inner) => type_contains_func(inner.as_ref().clone()),
        Type::Result(ok, err) => {
            type_contains_func(ok.as_ref().clone()) || type_contains_func(err.as_ref().clone())
        }
        Type::Struct(_, args) => args.iter().any(|t| type_contains_func(t.clone())),
        Type::Enum(_, variants) => variants.iter().any(|t| type_contains_func(t.clone())),
        Type::Union(items) => items.iter().any(|t| type_contains_func(t.clone())),
        _ => false,
    }
}

// --- D2/D3: auto-atomic statement safety --------------------------------

/// Returns true if `expr` reads or writes any module-level `state` variable
/// by referencing its name as an `Expr::Ident`.
fn expr_references_state(checker: &Checker, expr: &Expr) -> bool {
    match expr {
        Expr::Ident { name, .. } => checker.state_names.contains(name),
        Expr::Path { parts, .. } => parts.iter().any(|p| checker.state_names.contains(p)),
        Expr::Field { obj, name, .. } => {
            checker.state_names.contains(name) || expr_references_state(checker, obj)
        }
        Expr::Index { obj, index, .. } => {
            expr_references_state(checker, obj) || expr_references_state(checker, index)
        }
        Expr::Binary { left, right, .. } => {
            expr_references_state(checker, left) || expr_references_state(checker, right)
        }
        Expr::Unary { expr, .. } => expr_references_state(checker, expr),
        Expr::Try { expr, .. } => expr_references_state(checker, expr),
        Expr::Call {
            callee,
            args,
            named,
            ..
        } => {
            expr_references_state(checker, callee)
                || args.iter().any(|a| expr_references_state(checker, a))
                || named.iter().any(|(_, v)| expr_references_state(checker, v))
        }
        Expr::Closure { body, .. } => expr_references_state(checker, body),
        Expr::If {
            cond, then, els, ..
        } => {
            expr_references_state(checker, cond)
                || expr_references_state_block(checker, then)
                || els
                    .as_ref()
                    .is_some_and(|e| expr_references_state_expr(checker, e))
        }
        Expr::While { cond, body, .. } => {
            expr_references_state(checker, cond) || expr_references_state_block(checker, body)
        }
        Expr::Match {
            scrutinee, arms, ..
        } => {
            expr_references_state(checker, scrutinee)
                || arms.iter().any(|a| {
                    expr_references_state_pattern(checker, &a.pat)
                        || expr_references_state_expr(checker, &a.body)
                })
        }
        Expr::Block(b) => expr_references_state_block(checker, b),
        Expr::Fmt { parts, .. } => parts.iter().any(|p| match p {
            zz_span_ast::ast::FmtPart::Expr(e, _) => expr_references_state(checker, e),
            _ => false,
        }),
        Expr::Array { elems, .. } => elems.iter().any(|e| expr_references_state(checker, e)),
        Expr::Dict { entries, .. } => entries
            .iter()
            .any(|(k, v)| expr_references_state(checker, k) || expr_references_state(checker, v)),
        Expr::Paren { expr, .. } => expr_references_state(checker, expr),
        Expr::Tuple { items, .. } => items.iter().any(|e| expr_references_state(checker, e)),
        _ => false,
    }
}

/// Returns true if `expr` references a state variable (used in match arms
/// where the body is an `Expr`, not a `Block`).
fn expr_references_state_expr(checker: &Checker, expr: &Expr) -> bool {
    expr_references_state(checker, expr)
}

/// Returns true if any statement in `block` references a state variable.
fn expr_references_state_block(checker: &Checker, block: &zz_span_ast::ast::Block) -> bool {
    block
        .stmts
        .iter()
        .any(|s| expr_references_state_stmt(checker, s))
}

/// Returns true if `stmt` references a state variable.
fn expr_references_state_stmt(checker: &Checker, stmt: &Stmt) -> bool {
    match stmt {
        Stmt::Decl { value, .. } => expr_references_state(checker, value),
        Stmt::Assign { target, value, .. } => {
            expr_references_state(checker, target) || expr_references_state(checker, value)
        }
        Stmt::CompoundAssign { target, value, .. } => {
            expr_references_state(checker, target) || expr_references_state(checker, value)
        }
        Stmt::Expr(e) => expr_references_state(checker, e),
        Stmt::For { iter, body, .. } => {
            expr_references_state(checker, iter) || expr_references_state_block(checker, body)
        }
        Stmt::Return { value, .. } => value
            .as_ref()
            .is_some_and(|v| expr_references_state(checker, v)),
        Stmt::Defer { expr, .. } => expr_references_state(checker, expr),
        Stmt::Atomic { body, .. } => expr_references_state_block(checker, body),
        Stmt::Destructure { value, .. } => expr_references_state(checker, value),
        _ => false,
    }
}

/// Returns true if the pattern binds or references a state variable name.
fn expr_references_state_pattern(_checker: &Checker, _pat: &zz_span_ast::ast::Pattern) -> bool {
    // Patterns don't read state; they only bind names.
    false
}

/// Returns true if `name` is a stdlib native marked `state_safe` (pure,
/// non-blocking, never calls back into user code, no I/O) — these are
/// whitelisted for D2 auto-atomic statements.
///
/// This is separate from `FuncSig.readonly` (ARC retain elision). A native
/// can be readonly but not state_safe (e.g. one that allocates), or
/// state_safe but not readonly (rare). The two concepts are independent.
fn is_whitelisted_native(_checker: &Checker, name: &str) -> bool {
    let safe = zz_checker_core::state_safe_natives();
    safe.contains(name)
        || zz_checker_core::canonical_std_name(name).is_some_and(|c| safe.contains(&c))
}

/// Returns true if `name` is a known-blocking native — forbidden inside
/// `atomic { }` (D3).
fn is_blocking_native(name: &str) -> bool {
    matches!(
        name,
        "chan.recv"
            | "chan.send"
            | "chan.send_batch"
            | "chan.recv_batch"
            | "task.join"
            | "task.spawn"
            | "time.sleep"
            | "std.env.set_var"
            | "print"
            | "println"
    ) || name.starts_with("std.fs.")
        || name.starts_with("std.net.")
        || name.starts_with("std.http.")
        || name.starts_with("std.process.")
        || name.starts_with("sqlz.")
        || name.starts_with("io.")
}

/// Walk `expr` and report any call to a known-blocking native (D3).
fn check_for_blocking_natives(checker: &mut Checker, expr: &Expr, span: Span) {
    match expr {
        Expr::Call {
            callee,
            args,
            named,
            span: s,
            ..
        } => {
            if let Some(name) = callee_name(callee) {
                if is_blocking_native(&name) {
                    let mut diag = DiagKind::BlockingCallInsideAtomic {
                        name: name.clone(),
                        span: *s,
                        custom_message: Some(format!(
                            "`{name}` is a blocking call and cannot be used inside `atomic {{ }}`\n\
                             hint: move the blocking call outside the atomic block",
                            name = name
                        )),
                    }
                    .into_raw();
                    diag.span = Some(*s);
                    checker.errors.push(diag);
                }
            }
            // Recurse into args — a blocking call nested in an argument
            // still executes inside the atomic statement.
            for a in args {
                check_for_blocking_natives(checker, a, *s);
            }
            for (_, v) in named {
                check_for_blocking_natives(checker, v, *s);
            }
        }
        Expr::Binary { left, right, .. } => {
            check_for_blocking_natives(checker, left, span);
            check_for_blocking_natives(checker, right, span);
        }
        Expr::Unary { expr, .. } => check_for_blocking_natives(checker, expr, span),
        Expr::Try { expr, .. } => check_for_blocking_natives(checker, expr, span),
        Expr::Closure { body, .. } => {
            // User closures inside atomic are allowed (D3), but their
            // bodies might contain blocking calls.
            check_for_blocking_natives(checker, body, span);
        }
        Expr::If {
            cond, then, els, ..
        } => {
            check_for_blocking_natives(checker, cond, span);
            check_for_blocking_natives_block(checker, then, span);
            if let Some(e) = els {
                check_for_blocking_natives_expr(checker, e, span);
            }
        }
        Expr::While { cond, body, .. } => {
            check_for_blocking_natives(checker, cond, span);
            check_for_blocking_natives_block(checker, body, span);
        }
        Expr::Match {
            scrutinee, arms, ..
        } => {
            check_for_blocking_natives(checker, scrutinee, span);
            for a in arms {
                check_for_blocking_natives_expr(checker, &a.body, span);
            }
        }
        Expr::Block(b) => {
            for s in &b.stmts {
                check_for_blocking_natives_stmt(checker, s, span);
            }
        }
        Expr::Fmt { parts, .. } => {
            for p in parts {
                if let zz_span_ast::ast::FmtPart::Expr(e, _) = p {
                    check_for_blocking_natives(checker, e, span);
                }
            }
        }
        Expr::Array { elems, .. } => {
            for e in elems {
                check_for_blocking_natives(checker, e, span);
            }
        }
        Expr::Dict { entries, .. } => {
            for (k, v) in entries {
                check_for_blocking_natives(checker, k, span);
                check_for_blocking_natives(checker, v, span);
            }
        }
        Expr::Paren { expr, .. } => check_for_blocking_natives(checker, expr, span),
        Expr::Tuple { items, .. } => {
            for e in items {
                check_for_blocking_natives(checker, e, span);
            }
        }
        _ => {}
    }
}

fn check_for_blocking_natives_expr(checker: &mut Checker, expr: &Expr, span: Span) {
    check_for_blocking_natives(checker, expr, span);
}

fn check_for_blocking_natives_block(
    checker: &mut Checker,
    block: &zz_span_ast::ast::Block,
    span: Span,
) {
    for s in &block.stmts {
        check_for_blocking_natives_stmt(checker, s, span);
    }
}

fn check_for_blocking_natives_stmt(checker: &mut Checker, stmt: &Stmt, span: Span) {
    match stmt {
        Stmt::Decl { value, .. } => check_for_blocking_natives(checker, value, span),
        Stmt::Assign { target, value, .. } => {
            check_for_blocking_natives(checker, target, span);
            check_for_blocking_natives(checker, value, span);
        }
        Stmt::CompoundAssign { target, value, .. } => {
            check_for_blocking_natives(checker, target, span);
            check_for_blocking_natives(checker, value, span);
        }
        Stmt::Expr(e) => check_for_blocking_natives(checker, e, span),
        Stmt::For { iter, body, .. } => {
            check_for_blocking_natives(checker, iter, span);
            check_for_blocking_natives_block(checker, body, span);
        }
        Stmt::Return { value, .. } => value
            .as_ref()
            .map_or((), |v| check_for_blocking_natives(checker, v, span)),
        Stmt::Defer { expr, .. } => check_for_blocking_natives(checker, expr, span),
        Stmt::Atomic { body, .. } => {
            // Nested atomic: blocking check applies inside too, but
            // depth > 0 already so check_for_blocking_natives handles it.
            check_for_blocking_natives_block(checker, body, span);
        }
        Stmt::Destructure { value, .. } => check_for_blocking_natives(checker, value, span),
        _ => {}
    }
}

/// Extract the callee name from a call expression, if it's a direct
/// identifier or path reference.
fn callee_name(callee: &Expr) -> Option<String> {
    match callee {
        Expr::Ident { name, .. } => Some(name.clone()),
        Expr::Path { parts, .. } => Some(parts.join(".")),
        _ => None,
    }
}

/// Walk `expr` and report any call that is not a whitelisted readonly
/// stdlib native or a user-defined function/closure (D2).
fn check_whitelist_only(checker: &mut Checker, expr: &Expr, span: Span) {
    match expr {
        Expr::Call {
            callee,
            args,
            named,
            span: s,
            ..
        } => {
            if let Some(name) = callee_name(callee) {
                if !is_whitelisted_native(checker, &name) {
                    let mut diag = DiagKind::NonWhitelistedNativeInAutoAtomic {
                        name: name.clone(),
                        span: *s,
                        custom_message: Some(format!(
                            "`{name}` is a non-whitelisted native or user call in auto-atomic statement\n\
                             hint: wrap the statement in `atomic {{ }}` (reads of state are \
                             allowed without `atomic`)",
                            name = name
                        )),
                    }
                    .into_raw();
                    diag.span = Some(*s);
                    checker.errors.push(diag);
                }
            }
            // Recurse into arguments — they're part of the same atomic statement.
            for a in args {
                check_whitelist_only(checker, a, *s);
            }
            for (_, v) in named {
                check_whitelist_only(checker, v, *s);
            }
        }
        Expr::Closure { .. } => {
            // A closure literal inside a state-touching statement is a
            // user function value — not whitelisted.
            checker.errors.push(
                DiagKind::NonWhitelistedNativeInAutoAtomic {
                    name: "closure literal".into(),
                    span,
                    custom_message: Some(
                        "closure literal cannot appear in a statement that touches `state`\n\
                         hint: wrap the statement in `atomic { }`"
                            .into(),
                    ),
                }
                .into_raw(),
            );
        }
        Expr::Binary { left, right, .. } => {
            check_whitelist_only(checker, left, span);
            check_whitelist_only(checker, right, span);
        }
        Expr::Unary { expr, .. } => check_whitelist_only(checker, expr, span),
        Expr::Try { expr, .. } => check_whitelist_only(checker, expr, span),
        Expr::If {
            cond, then, els, ..
        } => {
            check_whitelist_only(checker, cond, span);
            check_whitelist_only_block(checker, then, span);
            if let Some(e) = els {
                check_whitelist_only_expr(checker, e, span);
            }
        }
        Expr::While { cond, body, .. } => {
            check_whitelist_only(checker, cond, span);
            check_whitelist_only_block(checker, body, span);
        }
        Expr::Match {
            scrutinee, arms, ..
        } => {
            check_whitelist_only(checker, scrutinee, span);
            for a in arms {
                check_whitelist_only_expr(checker, &a.body, span);
            }
        }
        Expr::Block(b) => {
            for s in &b.stmts {
                check_whitelist_only_stmt(checker, s, span);
            }
        }
        Expr::Fmt { parts, .. } => {
            for p in parts {
                if let zz_span_ast::ast::FmtPart::Expr(e, _) = p {
                    check_whitelist_only(checker, e, span);
                }
            }
        }
        Expr::Array { elems, .. } => {
            for e in elems {
                check_whitelist_only(checker, e, span);
            }
        }
        Expr::Dict { entries, .. } => {
            for (k, v) in entries {
                check_whitelist_only(checker, k, span);
                check_whitelist_only(checker, v, span);
            }
        }
        Expr::Paren { expr, .. } => check_whitelist_only(checker, expr, span),
        Expr::Tuple { items, .. } => {
            for e in items {
                check_whitelist_only(checker, e, span);
            }
        }
        // Literals, idents, field/index access: always allowed.
        _ => {}
    }
}

fn check_whitelist_only_expr(checker: &mut Checker, expr: &Expr, span: Span) {
    check_whitelist_only(checker, expr, span);
}

fn check_whitelist_only_block(checker: &mut Checker, block: &zz_span_ast::ast::Block, span: Span) {
    for s in &block.stmts {
        check_whitelist_only_stmt(checker, s, span);
    }
}

fn check_whitelist_only_stmt(checker: &mut Checker, stmt: &Stmt, span: Span) {
    match stmt {
        Stmt::Decl { value, .. } => check_whitelist_only(checker, value, span),
        Stmt::Assign { target, value, .. } => {
            check_whitelist_only(checker, target, span);
            check_whitelist_only(checker, value, span);
        }
        Stmt::CompoundAssign { target, value, .. } => {
            check_whitelist_only(checker, target, span);
            check_whitelist_only(checker, value, span);
        }
        Stmt::Expr(e) => check_whitelist_only(checker, e, span),
        Stmt::For { iter, body, .. } => {
            check_whitelist_only(checker, iter, span);
            check_whitelist_only_block(checker, body, span);
        }
        Stmt::Return { value, .. } => value
            .as_ref()
            .map_or((), |v| check_whitelist_only(checker, v, span)),
        Stmt::Defer { expr, .. } => check_whitelist_only(checker, expr, span),
        Stmt::Atomic { .. } => {
            // Inside an explicit atomic block, D2 doesn't apply (the user
            // opted in to manual locking). D3 blocking checks still apply,
            // but those are handled by check_for_blocking_natives.
        }
        Stmt::Destructure { value, .. } => check_whitelist_only(checker, value, span),
        _ => {}
    }
}

// --- D4: R1 check-then-act ----------------------------------------------

/// Within one function/closure body, outside any `atomic` block, if a `state`
/// S is read in one statement and written in a DIFFERENT statement, report R1
/// error. Conservative: uses statement order as reachability approximation.
/// Runs as a post-pass on each function/closure body after type checking.
pub(crate) fn check_r1_in_block(checker: &mut Checker, block: &zz_span_ast::ast::Block) {
    let mut reads: std::collections::HashMap<String, Vec<(usize, Span)>> =
        std::collections::HashMap::new();
    let mut writes: std::collections::HashMap<String, Vec<(usize, Span)>> =
        std::collections::HashMap::new();
    let mut stmt_idx: usize = 0;
    let mut in_atomic: bool = false;

    collect_state_rw(
        checker,
        block,
        &mut reads,
        &mut writes,
        &mut stmt_idx,
        &mut in_atomic,
    );

    for (name, read_entries) in &reads {
        if let Some(write_entries) = writes.get(name) {
            for &(ri, rspan) in read_entries {
                for &(wi, _) in write_entries {
                    if ri < wi {
                        let mut diag = DiagKind::CheckThenActOnState {
                            name: name.clone(),
                            span: rspan,
                            custom_message: Some(format!(
                                "check-then-act on `state` `{name}`:\n\
                                 read at statement {ri} can reach write at statement {wi}\n\
                                 hint: wrap both in `atomic {{ }}`",
                                name = name,
                                ri = ri,
                                wi = wi,
                            )),
                        }
                        .into_raw();
                        diag.span = Some(rspan);
                        diag = diag.with_note(format!(
                            "wrap the read at statement {ri} and write at statement {wi} in `atomic {{ }}`",
                            ri = ri,
                            wi = wi,
                        ));
                        checker.errors.push(diag);
                    }
                }
            }
        }
    }
}

/// Walk `block` recording state reads/writes per statement index and span.
fn collect_state_rw(
    checker: &Checker,
    block: &zz_span_ast::ast::Block,
    reads: &mut std::collections::HashMap<String, Vec<(usize, Span)>>,
    writes: &mut std::collections::HashMap<String, Vec<(usize, Span)>>,
    stmt_idx: &mut usize,
    in_atomic: &mut bool,
) {
    for stmt in &block.stmts {
        let span = stmt.span();
        // Inside `atomic { }` all state accesses are under the lock, so
        // check-then-act (R1) cannot occur. Skip recording but still
        // advance the statement index for correct numbering.
        if *in_atomic {
            *stmt_idx += 1;
            continue;
        }
        match stmt {
            Stmt::Atomic { body, .. } => {
                let prev = *in_atomic;
                *in_atomic = true;
                collect_state_rw(checker, body, reads, writes, stmt_idx, in_atomic);
                *in_atomic = prev;
                *stmt_idx += 1;
            }
            Stmt::Decl {
                value, is_state, ..
            } => {
                if *is_state {
                    collect_state_names_from_expr(checker, value, reads, *stmt_idx, span);
                }
                *stmt_idx += 1;
            }
            Stmt::Assign { target, value, .. } => {
                if is_state_target(checker, target) {
                    collect_state_names_from_expr(checker, target, reads, *stmt_idx, span);
                    collect_state_names_from_expr(checker, target, writes, *stmt_idx, span);
                }
                collect_state_names_from_expr(checker, value, reads, *stmt_idx, span);
                *stmt_idx += 1;
            }
            Stmt::CompoundAssign { target, value, .. } => {
                if is_state_target(checker, target) {
                    collect_state_names_from_expr(checker, target, reads, *stmt_idx, span);
                    collect_state_names_from_expr(checker, target, writes, *stmt_idx, span);
                }
                collect_state_names_from_expr(checker, value, reads, *stmt_idx, span);
                *stmt_idx += 1;
            }
            Stmt::Expr(e) => {
                if let Expr::If {
                    cond, then, els, ..
                } = e
                {
                    // R1: track reads/writes inside if/else blocks separately
                    collect_state_names_from_expr(checker, cond, reads, *stmt_idx, span);
                    collect_state_rw(checker, then, reads, writes, stmt_idx, in_atomic);
                    if let Some(else_expr) = els {
                        if let Expr::Block(b) = &**else_expr {
                            collect_state_rw(checker, b, reads, writes, stmt_idx, in_atomic);
                        } else {
                            collect_state_names_from_expr(
                                checker, else_expr, reads, *stmt_idx, span,
                            );
                        }
                    }
                    *stmt_idx += 1;
                } else {
                    collect_state_names_from_expr(checker, e, reads, *stmt_idx, span);
                    *stmt_idx += 1;
                }
            }
            Stmt::For { body, .. } => {
                collect_state_rw(checker, body, reads, writes, stmt_idx, in_atomic);
                *stmt_idx += 1;
            }
            Stmt::Return { value, .. } => {
                if let Some(v) = value {
                    collect_state_names_from_expr(checker, v, reads, *stmt_idx, span);
                }
                *stmt_idx += 1;
            }
            Stmt::Defer { expr, .. } => {
                collect_state_names_from_expr(checker, expr, reads, *stmt_idx, span);
                *stmt_idx += 1;
            }
            Stmt::Destructure { value, .. } => {
                collect_state_names_from_expr(checker, value, reads, *stmt_idx, span);
                *stmt_idx += 1;
            }
            _ => {
                *stmt_idx += 1;
            }
        }
    }
}

/// Collect state variable names referenced in `expr` into `map` at `stmt_idx`.
fn collect_state_names_from_expr(
    checker: &Checker,
    expr: &Expr,
    map: &mut std::collections::HashMap<String, Vec<(usize, Span)>>,
    stmt_idx: usize,
    span: Span,
) {
    match expr {
        Expr::Ident { name, .. } => {
            if checker.state_names.contains(name) {
                map.entry(name.clone()).or_default().push((stmt_idx, span));
            }
        }
        Expr::Path { parts, .. } => {
            for p in parts {
                if checker.state_names.contains(p) {
                    map.entry(p.clone()).or_default().push((stmt_idx, span));
                }
            }
        }
        Expr::Field { obj, name, .. } => {
            if checker.state_names.contains(name) {
                map.entry(name.clone()).or_default().push((stmt_idx, span));
            }
            collect_state_names_from_expr(checker, obj, map, stmt_idx, span);
        }
        Expr::Index { obj, index, .. } => {
            collect_state_names_from_expr(checker, obj, map, stmt_idx, span);
            collect_state_names_from_expr(checker, index, map, stmt_idx, span);
        }
        Expr::Binary { left, right, .. } => {
            collect_state_names_from_expr(checker, left, map, stmt_idx, span);
            collect_state_names_from_expr(checker, right, map, stmt_idx, span);
        }
        Expr::Unary { expr, .. } => {
            collect_state_names_from_expr(checker, expr, map, stmt_idx, span);
        }
        Expr::Try { expr, .. } => {
            collect_state_names_from_expr(checker, expr, map, stmt_idx, span);
        }
        Expr::Call {
            callee,
            args,
            named,
            ..
        } => {
            collect_state_names_from_expr(checker, callee, map, stmt_idx, span);
            for a in args {
                collect_state_names_from_expr(checker, a, map, stmt_idx, span);
            }
            for (_, v) in named {
                collect_state_names_from_expr(checker, v, map, stmt_idx, span);
            }
        }
        Expr::Closure { body, .. } => {
            collect_state_names_from_expr(checker, body, map, stmt_idx, span);
        }
        Expr::If {
            cond, then, els, ..
        } => {
            collect_state_names_from_expr(checker, cond, map, stmt_idx, span);
            collect_state_names_from_block(checker, then, map, stmt_idx, span);
            if let Some(e) = els {
                collect_state_names_from_expr(checker, e, map, stmt_idx, span);
            }
        }
        Expr::While { cond, body, .. } => {
            collect_state_names_from_expr(checker, cond, map, stmt_idx, span);
            collect_state_names_from_block(checker, body, map, stmt_idx, span);
        }
        Expr::Match {
            scrutinee, arms, ..
        } => {
            collect_state_names_from_expr(checker, scrutinee, map, stmt_idx, span);
            for a in arms {
                collect_state_names_from_expr(checker, &a.body, map, stmt_idx, span);
            }
        }
        Expr::Block(b) => {
            for s in &b.stmts {
                collect_state_names_from_stmt(checker, s, map, stmt_idx, span);
            }
        }
        Expr::Fmt { parts, .. } => {
            for p in parts {
                if let zz_span_ast::ast::FmtPart::Expr(e, _) = p {
                    collect_state_names_from_expr(checker, e, map, stmt_idx, span);
                }
            }
        }
        Expr::Array { elems, .. } => {
            for e in elems {
                collect_state_names_from_expr(checker, e, map, stmt_idx, span);
            }
        }
        Expr::Dict { entries, .. } => {
            for (k, v) in entries {
                collect_state_names_from_expr(checker, k, map, stmt_idx, span);
                collect_state_names_from_expr(checker, v, map, stmt_idx, span);
            }
        }
        Expr::Paren { expr, .. } => {
            collect_state_names_from_expr(checker, expr, map, stmt_idx, span);
        }
        Expr::Tuple { items, .. } => {
            for e in items {
                collect_state_names_from_expr(checker, e, map, stmt_idx, span);
            }
        }
        _ => {}
    }
}

/// Collect state names from all statements in a block.
fn collect_state_names_from_block(
    checker: &Checker,
    block: &zz_span_ast::ast::Block,
    map: &mut std::collections::HashMap<String, Vec<(usize, Span)>>,
    stmt_idx: usize,
    span: Span,
) {
    for s in &block.stmts {
        collect_state_names_from_stmt(checker, s, map, stmt_idx, span);
    }
}

/// Collect state names from a single statement (expression-level only).
fn collect_state_names_from_stmt(
    checker: &Checker,
    stmt: &Stmt,
    map: &mut std::collections::HashMap<String, Vec<(usize, Span)>>,
    stmt_idx: usize,
    span: Span,
) {
    match stmt {
        Stmt::Expr(e) => collect_state_names_from_expr(checker, e, map, stmt_idx, span),
        Stmt::Assign { target, value, .. } => {
            collect_state_names_from_expr(checker, target, map, stmt_idx, span);
            collect_state_names_from_expr(checker, value, map, stmt_idx, span);
        }
        Stmt::CompoundAssign { target, value, .. } => {
            collect_state_names_from_expr(checker, target, map, stmt_idx, span);
            collect_state_names_from_expr(checker, value, map, stmt_idx, span);
        }
        Stmt::Decl { value, .. } => {
            collect_state_names_from_expr(checker, value, map, stmt_idx, span);
        }
        Stmt::For { body, .. } => {
            collect_state_names_from_block(checker, body, map, stmt_idx, span);
        }
        Stmt::Return { value, .. } => {
            if let Some(v) = value {
                collect_state_names_from_expr(checker, v, map, stmt_idx, span);
            }
        }
        Stmt::Defer { expr, .. } => {
            collect_state_names_from_expr(checker, expr, map, stmt_idx, span);
        }
        Stmt::Destructure { value, .. } => {
            collect_state_names_from_expr(checker, value, map, stmt_idx, span);
        }
        _ => {}
    }
}

/// Check if `expr` is an identifier or path referencing a state variable.
fn is_state_target(checker: &Checker, expr: &Expr) -> bool {
    match expr {
        Expr::Ident { name, .. } => checker.state_names.contains(name),
        Expr::Path { parts, .. } => parts.iter().any(|p| checker.state_names.contains(p)),
        Expr::Field { name, .. } => checker.state_names.contains(name),
        _ => false,
    }
}

/// True when `expr` contains a bare identifier reference to `name`.
fn expr_refers_to_name(checker: &Checker, expr: &Expr, name: &str) -> bool {
    match expr {
        Expr::Ident { name: n, .. } if n == name => true,
        Expr::Path { parts, .. } => parts.iter().any(|p| p == name),
        Expr::Field { obj, name: n, .. } if n == name => true,
        Expr::Field { obj, .. } => expr_refers_to_name(checker, obj, name),
        Expr::Binary { left, right, .. } => {
            expr_refers_to_name(checker, left, name) || expr_refers_to_name(checker, right, name)
        }
        Expr::Unary { expr, .. } => expr_refers_to_name(checker, expr, name),
        Expr::Call {
            callee,
            args,
            named,
            ..
        } => {
            expr_refers_to_name(checker, callee, name)
                || args.iter().any(|a| expr_refers_to_name(checker, a, name))
                || named
                    .iter()
                    .any(|(_, v)| expr_refers_to_name(checker, v, name))
        }
        Expr::Closure { body, .. } => expr_refers_to_name(checker, body, name),
        Expr::If {
            cond, then, els, ..
        } => {
            expr_refers_to_name(checker, cond, name)
                || expr_refers_to_name_block(checker, then, name)
                || els
                    .as_ref()
                    .is_some_and(|e| expr_refers_to_name(checker, e, name))
        }
        Expr::While { cond, body, .. } => {
            expr_refers_to_name(checker, cond, name)
                || expr_refers_to_name_block(checker, body, name)
        }
        Expr::Block(b) => expr_refers_to_name_block(checker, b, name),
        Expr::Array { elems, .. } => elems.iter().any(|e| expr_refers_to_name(checker, e, name)),
        Expr::Dict { entries, .. } => entries.iter().any(|(k, v)| {
            expr_refers_to_name(checker, k, name) || expr_refers_to_name(checker, v, name)
        }),
        Expr::Paren { expr, .. } => expr_refers_to_name(checker, expr, name),
        Expr::Tuple { items, .. } => items.iter().any(|e| expr_refers_to_name(checker, e, name)),
        _ => false,
    }
}

fn expr_refers_to_name_block(checker: &Checker, b: &zz_span_ast::ast::Block, name: &str) -> bool {
    b.stmts.iter().any(|s| match s {
        Stmt::Decl { value, .. } => expr_refers_to_name(checker, value, name),
        Stmt::Assign { target, value, .. } => {
            expr_refers_to_name(checker, target, name) || expr_refers_to_name(checker, value, name)
        }
        Stmt::CompoundAssign { target, value, .. } => {
            expr_refers_to_name(checker, target, name) || expr_refers_to_name(checker, value, name)
        }
        Stmt::Expr(e) => expr_refers_to_name(checker, e, name),
        Stmt::Return { value, .. } => value
            .as_ref()
            .is_some_and(|v| expr_refers_to_name(checker, v, name)),
        Stmt::Defer { expr, .. } => expr_refers_to_name(checker, expr, name),
        Stmt::For { body, .. } => expr_refers_to_name_block(checker, body, name),
        Stmt::Atomic { body, .. } => expr_refers_to_name_block(checker, body, name),
        _ => false,
    })
}

// --- Z0019: state reads split across pure regions -----------------------

/// One statement's header expression is split into pure regions at every
/// call (R1/R2). If two different `state` bindings are read in two or more
/// regions, the statement can observe two different snapshots: reject it
/// unless the user wraps it in `atomic { }` or folds the reads into one
/// expression (R3).
///
/// Bodies (`if`/`while`/`for`/`match` arms) are separate statement units and
/// are checked independently. `atomic { }` bodies are skipped entirely: the
/// block already holds the lock (R4).
pub fn check_z0019_in_block(
    checker: &Checker,
    block: &zz_span_ast::ast::Block,
) -> Vec<zz_diag_core::RawDiag> {
    let mut errors = Vec::new();
    z0019_block(checker, block, &mut errors);
    errors
}

fn z0019_block(
    checker: &Checker,
    block: &zz_span_ast::ast::Block,
    errors: &mut Vec<zz_diag_core::RawDiag>,
) {
    for stmt in &block.stmts {
        z0019_stmt(checker, stmt, errors);
    }
}

fn z0019_stmt(checker: &Checker, stmt: &Stmt, errors: &mut Vec<zz_diag_core::RawDiag>) {
    match stmt {
        Stmt::Decl { value, .. } => z0019_exprs(checker, &[value], stmt.span(), errors),
        Stmt::Assign { target, value, .. } | Stmt::CompoundAssign { target, value, .. } => {
            z0019_exprs(checker, &[target, value], stmt.span(), errors)
        }
        Stmt::Destructure { value, .. } => z0019_exprs(checker, &[value], stmt.span(), errors),
        Stmt::Return {
            value: Some(value), ..
        } => z0019_exprs(checker, &[value], stmt.span(), errors),
        Stmt::Defer { expr, .. } => z0019_exprs(checker, &[expr], stmt.span(), errors),
        Stmt::For { iter, body, .. } => {
            z0019_exprs(checker, &[iter], stmt.span(), errors);
            z0019_block(checker, body, errors);
        }
        // The whole block holds one lock: no regions inside (R4).
        Stmt::Atomic { .. } => {}
        Stmt::Expr(e) => z0019_stmt_expr(checker, e, errors),
        Stmt::Func {
            name: _,
            params: _,
            body,
            ..
        } => {
            // Each function body is its own statement unit (closures are
            // checked at their own body sites).
            z0019_block(checker, body, errors);
        }
        Stmt::Impl { methods, .. } => {
            for m in methods {
                if let Stmt::Func {
                    name: _,
                    params: _,
                    body,
                    ..
                } = m
                {
                    z0019_block(checker, body, errors);
                }
            }
        }
        // Functions/impls are checked at their own body sites.
        _ => {}
    }
}

/// Check the region split of the given header expressions, then walk their
/// nested bodies as independent statement units.
fn z0019_exprs(
    checker: &Checker,
    exprs: &[&Expr],
    span: Span,
    errors: &mut Vec<zz_diag_core::RawDiag>,
) {
    let is_state = |n: &str| checker.state_names.contains(n);
    let mut regions: Vec<std::collections::BTreeSet<String>> = Vec::new();
    for e in exprs {
        regions.extend(zz_span_ast::ast::expr_regions(e, &is_state));
    }
    if regions.len() >= 2 {
        let mut distinct: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for r in &regions {
            distinct.extend(r.iter().cloned());
        }
        // Reads of a single state in several regions are allowed (R3).
        if distinct.len() >= 2 {
            let names = distinct.into_iter().collect::<Vec<_>>().join("`, `");
            let mut diag = DiagKind::StateReadsSeparatedByCall {
                span,
                custom_message: Some(format!(
                    "state reads in one statement are separated by a call and may \
                     observe different snapshots (`{names}`); wrap the statement in \
                     atomic {{ }} or read them in one expression",
                    names = names
                )),
            }
            .into_raw();
            diag.span = Some(span);
            errors.push(diag);
        }
    }
    for e in exprs {
        z0019_bodies(checker, e, errors);
    }
}

/// Walk nested bodies (blocks, if/while/match/if-let branches, closures are
/// their own function units) of an expression.
fn z0019_bodies(checker: &Checker, e: &Expr, errors: &mut Vec<zz_diag_core::RawDiag>) {
    match e {
        Expr::If { then, els, .. } => {
            z0019_block(checker, then, errors);
            if let Some(els) = els {
                z0019_stmt_expr(checker, els, errors);
            }
        }
        Expr::While { body, .. } => z0019_block(checker, body, errors),
        Expr::Match {
            scrutinee, arms, ..
        } => {
            z0019_bodies(checker, scrutinee, errors);
            for arm in arms {
                if let Some(guard) = &arm.guard {
                    z0019_exprs(checker, &[guard], guard.span(), errors);
                }
                z0019_stmt_expr(checker, &arm.body, errors);
            }
        }
        Expr::IfLet {
            value, then, els, ..
        } => {
            z0019_bodies(checker, value, errors);
            z0019_block(checker, then, errors);
            if let Some(els) = els {
                z0019_stmt_expr(checker, els, errors);
            }
        }
        Expr::Block(b) => z0019_block(checker, b, errors),
        Expr::Fmt { parts, .. } => {
            for p in parts {
                if let zz_span_ast::ast::FmtPart::Expr(e, _) = p {
                    z0019_bodies(checker, e, errors);
                }
            }
        }
        Expr::Paren { expr, .. }
        | Expr::Unary { expr, .. }
        | Expr::Field { obj: expr, .. }
        | Expr::Is { expr, .. }
        | Expr::Try { expr, .. } => z0019_bodies(checker, expr, errors),
        Expr::Tuple { items, .. } | Expr::Array { elems: items, .. } => {
            for e in items {
                z0019_bodies(checker, e, errors);
            }
        }
        Expr::Binary { left, right, .. }
        | Expr::Range {
            start: left,
            end: right,
            ..
        } => {
            z0019_bodies(checker, left, errors);
            z0019_bodies(checker, right, errors);
        }
        Expr::Dict { entries, .. } => {
            for (k, v) in entries {
                z0019_bodies(checker, k, errors);
                z0019_bodies(checker, v, errors);
            }
        }
        Expr::StructInit { fields, .. } => {
            for (_, v) in fields {
                z0019_bodies(checker, v, errors);
            }
        }
        Expr::Index { obj, index, .. } => {
            z0019_bodies(checker, obj, errors);
            z0019_bodies(checker, index, errors);
        }
        Expr::Slice {
            obj, start, end, ..
        } => {
            z0019_bodies(checker, obj, errors);
            if let Some(e) = start {
                z0019_bodies(checker, e, errors);
            }
            if let Some(e) = end {
                z0019_bodies(checker, e, errors);
            }
        }
        Expr::Variant { arg, .. } => {
            if let Some(e) = arg {
                z0019_bodies(checker, e, errors);
            }
        }
        Expr::Call {
            callee,
            args,
            named,
            ..
        } => {
            z0019_bodies(checker, callee, errors);
            for a in args {
                z0019_bodies(checker, a, errors);
            }
            for (_, v) in named {
                z0019_bodies(checker, v, errors);
            }
        }
        Expr::ListComp {
            body, iter, filter, ..
        } => {
            z0019_bodies(checker, iter, errors);
            z0019_bodies(checker, body, errors);
            if let Some(f) = filter {
                z0019_bodies(checker, f, errors);
            }
        }
        Expr::Closure { body, .. } => match body.as_ref() {
            Expr::Block(b) => z0019_block(checker, b, errors),
            e => z0019_stmt_expr(checker, e, errors),
        },
        Expr::Int { .. }
        | Expr::Float { .. }
        | Expr::Str { .. }
        | Expr::Bool { .. }
        | Expr::Ident { .. }
        | Expr::Path { .. }
        | Expr::Break { .. }
        | Expr::Continue { .. } => {}
    }
}

/// Statement-position expression: its own header is one statement unit; its
/// bodies are separate units.
fn z0019_stmt_expr(checker: &Checker, e: &Expr, errors: &mut Vec<zz_diag_core::RawDiag>) {
    match e {
        Expr::If {
            cond, then, els, ..
        } => {
            z0019_exprs(checker, &[cond], cond.span(), errors);
            z0019_block(checker, then, errors);
            if let Some(els) = els {
                z0019_stmt_expr(checker, els, errors);
            }
        }
        Expr::While { cond, body, .. } => {
            z0019_exprs(checker, &[cond], cond.span(), errors);
            z0019_block(checker, body, errors);
        }
        Expr::Match {
            scrutinee, arms, ..
        } => {
            z0019_exprs(checker, &[scrutinee], scrutinee.span(), errors);
            for arm in arms {
                if let Some(guard) = &arm.guard {
                    z0019_exprs(checker, &[guard], guard.span(), errors);
                }
                z0019_stmt_expr(checker, &arm.body, errors);
            }
        }
        Expr::IfLet {
            value, then, els, ..
        } => {
            z0019_exprs(checker, &[value], value.span(), errors);
            z0019_block(checker, then, errors);
            if let Some(els) = els {
                z0019_stmt_expr(checker, els, errors);
            }
        }
        Expr::Block(b) => z0019_block(checker, b, errors),
        _ => z0019_exprs(checker, &[e], e.span(), errors),
    }
}

/// Suggest a type annotation for an expression whose type could not be inferred.
/// Returns a type annotation string like `int`, `[int]`, or `func(...) -> ...`.
fn suggest_type_for_expr(expr: &Expr) -> String {
    match expr {
        Expr::Array { .. } => "[int]".to_string(),
        Expr::Dict { .. } => "{}: {}".to_string(),
        Expr::Closure { .. } => "func(...) -> ...".to_string(),
        Expr::Int { .. } => "int".to_string(),
        Expr::Float { .. } => "float".to_string(),
        Expr::Str { .. } => "str".to_string(),
        Expr::Bool { .. } => "bool".to_string(),
        _ => "int".to_string(),
    }
}

/// Convert an expression to a string representation for use in diagnostics.
fn value_to_string(expr: &Expr) -> String {
    match expr {
        Expr::Int { value, .. } => value.to_string(),
        Expr::Float { value, .. } => value.to_string(),
        Expr::Str { value, .. } => format!("\"{}\"", value),
        Expr::Bool { value, .. } => value.to_string(),
        Expr::Array { .. } => "[]".to_string(),
        Expr::Dict { .. } => "{}".to_string(),
        Expr::Closure { .. } => "func() { ... }".to_string(),
        Expr::Ident { name, .. } => name.clone(),
        Expr::Path { parts, .. } => parts.join("."),
        _ => "expr".to_string(),
    }
}

/// Process `@lint` decorators on non-function declarations (struct, enum,
/// trait, alias) and store the merged levels in `decl_lint_levels` so the
/// post-check loop can consult them when emitting declaration-level warnings
/// (unused struct, unused enum, unused trait, unused type alias).
fn process_lint_decorators_for_decl(
    checker: &mut Checker,
    name: &[String],
    decorators: &[Decorator],
) {
    let (overrides, decor_errors) = checker.parse_lint_decorators(decorators);
    checker.errors.extend(decor_errors);
    if overrides.is_empty() {
        return;
    }
    let decl_name = name.join(".");
    let mut decl_levels = LevelSet::default();
    for (group, level, _span) in &overrides {
        decl_levels.set(*group, *level);
    }
    checker.decl_lint_levels.insert(decl_name, decl_levels);
}
