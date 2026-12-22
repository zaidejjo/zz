//! Call-argument checking helpers extracted from `check_args_against`.
//! Free functions following the `definite_assignment.rs` pattern.

use zz_checker_core::{Checker, Coercion, Resolution, VarData};
use zz_diag_core::{error_at, DiagKind, ErrorCode, FixIt};
use zz_infer::InferOps;
use zz_span_ast::ast::{Expr, Ident};
use zz_span_ast::span::Span;
use zz_suggest::suggest_top3;
use zz_types::Type;
use zz_unify::{UnifyError, VarOrigin};

use crate::check_stmt::find_union_violation;
use crate::TypeCheckOps as _;

/// Validate that the number of provided arguments falls within the
/// `[allowed_min, total_params]` range. Reports an error and returns `true`
/// (caller should return early) when out of range.
#[allow(clippy::too_many_arguments)]
pub(crate) fn check_arg_count(
    checker: &mut Checker,
    callee: Option<&str>,
    param_names: &[String],
    ps: &[Type],
    has_default: &[bool],
    args: &[Expr],
    named: &[(Ident, Expr)],
    span: Span,
) -> bool {
    let total_provided = args.len() + named.len();
    let total_params = ps.len();
    let allowed_min = total_params - has_default.iter().filter(|&&d| d).count();

    if total_provided < allowed_min || total_provided > total_params {
        let sig = param_names
            .iter()
            .zip(ps.iter())
            .map(|(n, t)| format!("{n}: {t}"))
            .collect::<Vec<_>>()
            .join(", ");
        let count = if allowed_min == total_params {
            if total_params == 1 {
                "takes 1 argument".to_string()
            } else {
                format!("takes {total_params} arguments")
            }
        } else {
            format!("takes {allowed_min} to {total_params} arguments")
        };
        let head = match callee.filter(|c| !c.is_empty()) {
            Some(name) => format!("`{name}` {count}"),
            None => count,
        };
        let mut diag = DiagKind::CallArity {
            expected: total_params,
            found: total_provided,
            span,
            custom_message: Some(format!("{head} ({sig}), found {total_provided}")),
        }
        .into_raw();
        diag.span = Some(span);
        let missing: Vec<String> = param_names
            .iter()
            .zip(ps.iter())
            .enumerate()
            .filter(|(i, (n, _))| *i >= args.len() && !named.iter().any(|(an, _)| an.name == **n))
            .map(|(_, (n, t))| format!("{n}: {t}"))
            .collect();
        if let Some(first) = missing.first() {
            diag = diag.with_note(format!("missing argument for `{first}`"));
        }
        checker.errors.push(diag);
        return true;
    }
    false
}

/// Assign positional arguments to slots. Reports an error and returns `true`
/// (caller should return early) when a positional arg exceeds the parameter
/// count or conflicts with an already-filled slot.
pub(crate) fn assign_positional_slots<'a>(
    checker: &mut Checker,
    total_params: usize,
    args: &'a [Expr],
    slots: &mut [Option<&'a Expr>],
) -> bool {
    for (i, arg) in args.iter().enumerate() {
        if i >= total_params {
            let mut diag = DiagKind::CallArity {
                expected: total_params,
                found: total_params + 1,
                span: arg.span(),
                custom_message: Some(format!(
                    "too many positional arguments (max {})",
                    total_params
                )),
            }
            .into_raw();
            diag.span = Some(arg.span());
            checker.errors.push(diag);
            return true;
        }
        if slots[i].is_some() {
            let mut diag = DiagKind::UnknownParameter {
                name: i.to_string(),
                span: arg.span(),
                custom_message: Some(format!(
                    "positional argument `{}` conflicts with named argument",
                    i
                )),
            }
            .into_raw();
            diag.span = Some(arg.span());
            checker.errors.push(diag);
            return true;
        }
        slots[i] = Some(arg);
    }
    false
}

/// Check named arguments, filling slots or reporting unknown-parameter
/// errors with typo suggestions and fix-its. Returns `true` (caller should
/// return early) when an error occurs.
pub(crate) fn check_named_args<'a>(
    checker: &mut Checker,
    param_names: &[String],
    named: &'a [(Ident, Expr)],
    slots: &mut [Option<&'a Expr>],
) -> bool {
    for (name, val) in named {
        let pos = param_names.iter().position(|pn| pn == &name.name);
        match pos {
            Some(i) => {
                if slots[i].is_some() {
                    let mut diag = DiagKind::UnknownParameter {
                        name: name.name.clone(),
                        span: val.span(),
                        custom_message: Some(format!(
                            "argument `{}` already provided positionally",
                            name.name
                        )),
                    }
                    .into_raw();
                    diag.span = Some(val.span());
                    checker.errors.push(diag);
                    return true;
                }
                slots[i] = Some(val);
            }
            None => {
                let mut diag = DiagKind::UnknownParameter {
                    name: name.name.clone(),
                    span: name.span,
                    custom_message: None,
                }
                .into_raw();
                diag.span = Some(name.span);
                let refs: Vec<&str> = param_names.iter().map(|s| s.as_str()).collect();
                let top = suggest_top3(&name.name, &refs);
                if top.len() == 1 {
                    diag = diag
                        .with_note(format!("did you mean `{}`?", top[0]))
                        .with_fixit(FixIt::safe(
                            name.span,
                            top[0].to_string(),
                            "replace parameter",
                        ));
                } else if !top.is_empty() {
                    let names: Vec<String> = top.iter().map(|s| s.to_string()).collect();
                    diag = diag
                        .with_note(format!("did you mean `{}`?", names.join("`, `")))
                        .with_fixit(FixIt::ambiguous(
                            name.span,
                            top[0].to_string(),
                            "replace parameter",
                            names,
                        ));
                }
                checker.errors.push(diag);
                return true;
            }
        }
    }
    false
}

/// Type-check each filled slot, propagating expected parameter types into
/// closures and expanding named-function values where needed.
pub(crate) fn check_filled_slots(
    checker: &mut Checker,
    param_names: &[String],
    ps: &[Type],
    slots: &[Option<&Expr>],
) {
    for (i, slot) in slots.iter().enumerate() {
        if let Some(arg) = slot {
            // When passing a closure to a function with a known
            // signature, propagate expected param types so the body
            // can resolve method calls on known types (e.g. `tx.exec`
            // when `tx: Db`).  Without this, unannotated params get
            // fresh vars and method dispatch fails on `?0`.
            if let Expr::Closure {
                params,
                ret_ty,
                body,
                span,
                node_id: _,
            } = arg
            {
                let expected = checker.unifier.resolve(&ps[i]);
                let ep = if let Type::Func(ep, _) = &expected {
                    Some(ep.as_slice())
                } else {
                    None
                };
                let at = checker.check_closure(params, ret_ty.as_ref(), body, *span, ep);
                if let Err(mut e) = checker.unifier.unify(&at, &ps[i]) {
                    if let Some(name) = param_names.get(i) {
                        e.context = Some(name.clone());
                    }
                    checker.report_mismatch_with_notes(
                        e,
                        arg.span(),
                        Checker::param_mismatch_notes(param_names, ps, i),
                    );
                } else if let Some((member, expected)) = find_union_violation(checker, &at, &ps[i])
                {
                    let at_r = checker.unifier.resolve_deep(&at);
                    let pt_r = checker.unifier.resolve_deep(&ps[i]);
                    let mut notes = Vec::new();
                    notes.push(format!(
                        "argument element `{member}` does not fit expected type `{expected}`"
                    ));
                    notes.push(format!(
                        "to fix: convert `{member}` to `{expected}`, or change the parameter type to `{at_r}`"
                    ));
                    let e = UnifyError {
                        message: "type mismatch".into(),
                        left: at_r.to_string(),
                        right: pt_r.to_string(),
                        context: None,
                        left_span: None,
                        right_span: None,
                        left_ty: Box::new(at_r),
                        right_ty: Box::new(pt_r),
                    };
                    checker.report_mismatch_with_notes(e, arg.span(), notes);
                }
            } else {
                let at = checker.check_expr(arg);
                let at = checker.unifier.resolve(&at);
                let expected = checker.unifier.resolve(&ps[i]);
                // Integer literals become inference vars in numeric contexts
                // (e.g. `add(2.1, 3)` binds `3` to `float`), defaulting to
                // `int` at module end if unresolved.
                let orig_at = at.clone();
                let at = if matches!(expected, Type::Int | Type::Float) {
                    if let Expr::Int { value: _, span, .. } = arg {
                        if !matches!(at, Type::Int) {
                            at
                        } else {
                            let Type::Var(id) =
                                checker.unifier.fresh_var_at(*span, "integer literal")
                            else {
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
                            let _ = checker.unifier.unify(&Type::Var(id), &expected);
                            Type::Var(id)
                        }
                    } else {
                        at
                    }
                } else {
                    at
                };
                // A named function passed where a `func(...)` value is
                // expected (e.g. decorator application `dec(target)` or
                // HOFs like `map(xs, double)`): expand the signature so
                // structural unification applies instead of failing on
                // `Named` vs `Func`.
                let at = match (&at, &expected) {
                    (Type::Named(n), Type::Func(_, _)) => {
                        match zz_checker_core::lookup_std(&checker.funcs, n).cloned() {
                            Some(sig) => {
                                let (sps, sret, _) = checker.instantiate(&sig);
                                Type::Func(sps, Box::new(sret))
                            }
                            None => at,
                        }
                    }
                    _ => at,
                };
                // Snapshot before speculative unification: a failed unify may
                // have bound inference variables that must be undone so later
                // arguments or call sites see a clean state.
                let snap = checker.unifier.snapshot();
                if let Err(mut e) = checker.unifier.unify(&at, &expected) {
                    checker.unifier.rollback(snap);
                    // Secondary label: point at the argument ("found int here").
                    e.left_span = Some(arg.span());
                    // Int→Float coercion: allow passing an Int literal/value
                    // to a Float param; codegen inserts a `(double)` cast at
                    // monomorphized call sites. `expected` is already
                    // resolved (see above), so this also covers a generic
                    // `T` that has been unified to `Float` by an earlier
                    // argument — e.g. `add(2.1, 3)` for
                    // `func add<T: Num>(x: T, y: T)` coerces `3` to `3.0`
                    // with `T = Float`. Do NOT coerce Float→Int.
                    let allow_coerce = matches!(expected, Type::Float)
                        && matches!((&orig_at, &expected), (Type::Int, Type::Float));
                    if allow_coerce {
                        // Int→Float coercion: codegen inserts a `(double)` cast
                        // at the call site. Record it so downstream passes can
                        // emit the cast without re-deriving it.
                        checker.record_resolution(
                            arg.node_id(),
                            Resolution::Coercion {
                                arg_span: arg.span(),
                                param: param_names
                                    .get(i)
                                    .cloned()
                                    .unwrap_or_else(|| format!("arg[{i}]")),
                            },
                        );
                        checker.coercions.push(Coercion::IntToFloat {
                            arg_span: arg.span(),
                            param: param_names
                                .get(i)
                                .cloned()
                                .unwrap_or_else(|| format!("arg[{i}]")),
                        });
                    } else if let Some(name) = param_names.get(i) {
                        e.context = Some(name.clone());
                        checker.report_mismatch_with_notes(
                            e,
                            arg.span(),
                            Checker::param_mismatch_notes(param_names, ps, i),
                        );
                    } else {
                        checker.report_mismatch_with_notes(
                            e,
                            arg.span(),
                            Checker::param_mismatch_notes(param_names, ps, i),
                        );
                    }
                } else {
                    checker.unifier.commit(snap);
                    // Coercion: if original was Int and expected is Float, record
                    // coercion for codegen even though unification succeeded via
                    // var binding.
                    if matches!(expected, Type::Float) && matches!(&orig_at, Type::Int) {
                        checker.record_resolution(
                            arg.node_id(),
                            Resolution::Coercion {
                                arg_span: arg.span(),
                                param: param_names
                                    .get(i)
                                    .cloned()
                                    .unwrap_or_else(|| format!("arg[{i}]")),
                            },
                        );
                        checker.coercions.push(Coercion::IntToFloat {
                            arg_span: arg.span(),
                            param: param_names
                                .get(i)
                                .cloned()
                                .unwrap_or_else(|| format!("arg[{i}]")),
                        });
                    }
                    if let Some((member, expected)) = find_union_violation(checker, &at, &expected)
                    {
                        let at_r = checker.unifier.resolve_deep(&at);
                        let pt_r = checker.unifier.resolve_deep(&expected);
                        let mut notes = Vec::new();
                        notes.push(format!(
                            "argument element `{member}` does not fit expected type `{expected}`"
                        ));
                        notes.push(format!(
                            "to fix: convert `{member}` to `{expected}`, or change the parameter type to `{at_r}`"
                        ));
                        let e = UnifyError {
                            message: "type mismatch".into(),
                            left: at_r.to_string(),
                            right: pt_r.to_string(),
                            context: None,
                            left_span: None,
                            right_span: None,
                            left_ty: Box::new(at_r),
                            right_ty: Box::new(pt_r),
                        };
                        checker.report_mismatch_with_notes(e, arg.span(), notes);
                    }
                }
            }
        }
    }
}
