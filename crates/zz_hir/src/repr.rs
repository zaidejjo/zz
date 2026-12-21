//! Scalar representation analysis.
//!
//! Decides, per function, whether its parameters and return can be passed
//! and returned as raw C scalars (`int64_t`/`double`/`bool`) instead of
//! boxed `zz_value`s. This is the single source of truth for the `_u`
//! unboxed twin, replacing the ad-hoc scan previously in
//! `zz_lower` (`compute_specialized`).
//!
//! A function is `Unboxed` when its signature and body are closed over
//! plain scalars:
//! - program-defined (has a ZZ body; seeded stdlib signatures have none),
//! - non-`extern`, non-generic, no default parameters,
//! - not an `impl` method,
//! - every parameter and the return type are `int`/`float`/`bool`,
//! - no parameter is captured by a nested closure (captured params live in
//!   heap cells and cannot be raw scalar locals).
//!   Everything else is `Boxed`.
//!
//! Recursion is intentionally allowed: `fib`/`tak` are the canonical scalar
//! examples and their `_u` variants carry their own recursion guard in
//! codegen. The analysis is conservative (bias to `Boxed`): a false
//! negative only keeps a function boxed; a false positive would emit an
//! invalid raw-scalar signature, so every criterion above must hold.

use std::collections::{HashMap, HashSet};

use zz_checker::Type;

use crate::{captured_in_block, FuncSig, Stmt, TypedProgram};

/// Representation decision for a single function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Representation {
    /// Lower to raw C scalar params/return (`int64_t`/`double`/`bool`).
    Unboxed,
    /// Keep the boxed `zz_value(args, argc)` convention.
    Boxed,
}

/// Analyze every program-defined function in `tp`.
///
/// Returns the representation for each function that has a ZZ body.
/// Seeded stdlib signatures (no body) are absent from the map: they keep
/// the boxed path and resolve from `libzz_stdlib.a` at link time.
pub fn analyze(tp: &TypedProgram) -> HashMap<String, Representation> {
    let global_set: HashSet<String> = tp.bindings.keys().cloned().collect();
    let mut out = HashMap::new();
    for (fname, sig) in &tp.funcs {
        // Seeded stdlib signatures and declarations without a ZZ body keep
        // the boxed path: there is no body to turn into a `_u` variant.
        let Some((params, body)) = find_body(tp, fname) else {
            continue;
        };
        out.insert(
            fname.clone(),
            if representation_for(sig, params, fname, body, &global_set) {
                Representation::Unboxed
            } else {
                Representation::Boxed
            },
        );
    }
    out
}

/// Whether `fname` qualifies for the raw-scalar (`Unboxed`) representation.
fn representation_for(
    sig: &FuncSig,
    params: &[zz_frontend::ast::Param],
    fname: &str,
    body: &zz_frontend::ast::Block,
    global_set: &HashSet<String>,
) -> bool {
    if sig.is_extern || !sig.generics.is_empty() {
        return false;
    }
    if sig.has_default.iter().any(|d| *d) {
        return false;
    }
    if is_impl_method_like(sig, fname) {
        return false;
    }
    // Every parameter and the return must be a plain scalar.
    if !sig.params.iter().all(|(_, t)| is_scalar(t)) || !is_scalar(&sig.ret) {
        return false;
    }
    // Captured params need heap cells: boxed path only.
    let param_names: Vec<String> = params.iter().map(|p| p.name.name.clone()).collect();
    let caps = captured_in_block(&param_names, body, global_set);
    !caps.iter().any(|c| param_names.contains(c))
}

/// Whether a type is a plain scalar representable as a raw C scalar.
fn is_scalar(ty: &Type) -> bool {
    matches!(ty, Type::Int | Type::Float | Type::Bool)
}

/// Find a top-level function body by ZZ name (impl methods live under
/// `Impl` items and are never unboxed, so only `Func` items count).
fn find_body<'a>(
    tp: &'a TypedProgram,
    fname: &str,
) -> Option<(&'a [zz_frontend::ast::Param], &'a zz_frontend::ast::Block)> {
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

/// Whether `fname` looks like an `impl` method: its first parameter is the
/// receiver (`self`) of struct/primitive type and the name is
/// `{Type}.{method}`. Such methods always use the boxed convention so a
/// trait dispatcher can forward `&args[0]`.
pub(crate) fn is_impl_method_like(sig: &FuncSig, fname: &str) -> bool {
    let Some(first) = sig.params.first().map(|(_, t)| t.clone()) else {
        return false;
    };
    let type_key = match first {
        zz_checker::Type::Struct(sname, _) => sname.clone(),
        zz_checker::Type::Str => "str".to_string(),
        zz_checker::Type::Int => "int".to_string(),
        zz_checker::Type::Float => "float".to_string(),
        zz_checker::Type::Bool => "bool".to_string(),
        _ => return false,
    };
    let method = fname.rsplit('.').next().unwrap_or(fname);
    fname == format!("{type_key}.{method}")
}

#[cfg(test)]
mod tests {
    use super::{analyze, representation_for, Representation};
    use std::collections::{HashMap, HashSet};

    use zz_checker::{FuncSig, Type};
    use zz_frontend::ast::{Block, Ident, Param};
    use zz_span_ast::ast::id::NodeId;
    use zz_span_ast::span::Span;

    fn empty_block() -> Block {
        Block {
            stmts: Vec::new(),
            span: Span::new(0, 0),
            node_id: NodeId(0),
        }
    }

    fn param(name: &str) -> Param {
        Param {
            name: Ident {
                name: name.into(),
                span: Span::new(0, 0),
            },
            ty: None,
            default: None,
            span: Span::new(0, 0),
        }
    }

    fn sig(ret: Type) -> FuncSig {
        FuncSig {
            generics: Vec::new(),
            bounds: Vec::new(),
            params: Vec::new(),
            has_default: Vec::new(),
            ret,
            is_extern: false,
            readonly: false,
            extern_c_symbol: None,
        }
    }

    fn global_set() -> HashSet<String> {
        HashSet::new()
    }

    #[test]
    fn all_int_function_is_unboxed() {
        let fs = sig(Type::Int);
        let params = vec![param("n")];
        assert!(representation_for(
            &fs,
            &params,
            "fib",
            &empty_block(),
            &global_set()
        ));
    }

    #[test]
    fn float_and_bool_functions_are_unboxed() {
        for (name, ret) in [("f", Type::Float), ("b", Type::Bool)] {
            assert!(
                representation_for(&sig(ret), &[], name, &empty_block(), &global_set()),
                "{name} should be unboxed"
            );
        }
    }

    #[test]
    fn non_scalar_signature_is_boxed() {
        assert!(!representation_for(
            &sig(Type::Str),
            &[],
            "foo",
            &empty_block(),
            &global_set()
        ));
    }

    #[test]
    fn extern_and_generic_functions_are_boxed() {
        let mut ext = sig(Type::Int);
        ext.is_extern = true;
        let mut gen = sig(Type::Int);
        gen.generics = vec!["T".into()];
        assert!(!representation_for(
            &ext,
            &[],
            "ext",
            &empty_block(),
            &global_set()
        ));
        assert!(!representation_for(
            &gen,
            &[],
            "gen",
            &empty_block(),
            &global_set()
        ));
    }

    #[test]
    fn default_params_and_impl_methods_are_boxed() {
        let mut def = sig(Type::Int);
        def.has_default = vec![true];
        assert!(!representation_for(
            &def,
            &[],
            "def",
            &empty_block(),
            &global_set()
        ));
        let mut meth = sig(Type::Int);
        meth.params = vec![("self".into(), Type::Int)];
        assert!(!representation_for(
            &meth,
            &[param("self")],
            "int.inc",
            &empty_block(),
            &global_set()
        ));
    }

    #[test]
    fn end_to_end_scalar_functions_are_unboxed() {
        // Real typed programs: `fib`/`tak`-style scalar functions are
        // `Unboxed`; a string-returning function stays `Boxed`.
        let src = "
func fib(n: int) -> int { return n }
func f(x: float) -> float { return x }
func foo(s: str) -> str { return s }
func main() { x := fib(5); }
";
        let res = crate::build_source(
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
        let rep = analyze(&res.program);
        assert_eq!(rep.get("fib"), Some(&Representation::Unboxed));
        assert_eq!(rep.get("f"), Some(&Representation::Unboxed));
        assert_eq!(rep.get("foo"), Some(&Representation::Boxed));
        // `main` returns `Unit`, not a plain scalar -> Boxed.
        assert_eq!(rep.get("main"), Some(&Representation::Boxed));
    }
}
