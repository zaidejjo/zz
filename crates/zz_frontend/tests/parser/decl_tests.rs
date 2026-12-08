//! Parser declaration/type tests.

use zz_frontend::ast::{Expr as E, TyKind};
use zz_frontend::tests::common::parse_ok;

#[test]
fn parses_struct() {
    let p = parse_ok("struct Point { x: int, y: int }");
    match &p.stmts[0] {
        zz_frontend::ast::Stmt::Struct { name, fields, .. } => {
            assert_eq!(name, &vec!["Point".to_string()]);
            assert_eq!(fields.len(), 2);
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn parses_struct_with_embedded_field() {
    let p = parse_ok("struct User { Base, age: int }");
    match &p.stmts[0] {
        zz_frontend::ast::Stmt::Struct { name, fields, .. } => {
            assert_eq!(name, &vec!["User".to_string()]);
            assert_eq!(fields.len(), 2);
            // Embedded field defaults its name to the type name.
            assert_eq!(fields[0].0.name, "Base");
            assert!(matches!(fields[0].1.kind, TyKind::Named(ref n, _) if n == "Base"));
            assert_eq!(fields[1].0.name, "age");
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn parses_struct_init_shorthand_for_embedded() {
    // `User{Base{id: 1}, age: 2}` == `User{Base: Base{id: 1}, age: 2}`.
    let p = parse_ok("u := User{ Base{id: 1}, age: 2 }");
    match &p.stmts[0] {
        zz_frontend::ast::Stmt::Decl { value, .. } => match value {
            E::StructInit { name, fields, .. } => {
                assert_eq!(name, "User");
                assert_eq!(fields.len(), 2);
                assert_eq!(fields[0].0, "Base");
                assert!(matches!(fields[0].1, E::StructInit { .. }));
            }
            other => panic!("unexpected value: {other:?}"),
        },
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn parses_for() {
    let p = parse_ok("for x in xs { y := 1 }");
    match &p.stmts[0] {
        zz_frontend::ast::Stmt::For {
            vars, iter, body, ..
        } => {
            assert_eq!(vars.len(), 1);
            assert_eq!(vars[0].name, "x");
            assert!(matches!(iter.as_ref(), E::Ident { name, .. } if name == "xs"));
            assert_eq!(body.stmts.len(), 1);
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn parses_for_with_two_vars() {
    let p = parse_ok("for k, v in d { println(k) }");
    match &p.stmts[0] {
        zz_frontend::ast::Stmt::For {
            vars, iter, body, ..
        } => {
            assert_eq!(vars.len(), 2);
            assert_eq!(vars[0].name, "k");
            assert_eq!(vars[1].name, "v");
            assert!(matches!(iter.as_ref(), E::Ident { name, .. } if name == "d"));
            assert_eq!(body.stmts.len(), 1);
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn parses_break_continue() {
    let p = parse_ok("break\ncontinue");
    assert_eq!(p.stmts.len(), 2);
    assert!(matches!(p.stmts[0], zz_frontend::ast::Stmt::Break { .. }));
    assert!(matches!(
        p.stmts[1],
        zz_frontend::ast::Stmt::Continue { .. }
    ));
}

#[test]
fn parses_defer() {
    let p = parse_ok("defer f()");
    match &p.stmts[0] {
        zz_frontend::ast::Stmt::Defer { expr, .. } => {
            assert!(matches!(expr.as_ref(), E::Call { .. }));
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn parses_assign() {
    let p = parse_ok("x = 5");
    match &p.stmts[0] {
        zz_frontend::ast::Stmt::Assign { target, value, .. } => {
            assert!(matches!(target, E::Ident { name, .. } if name == "x"));
            assert!(matches!(value, E::Int { value: 5, .. }));
        }
        other => panic!("unexpected: {other:?}"),
    }
}

// --- Function type tests ---

#[test]
fn parses_func_type_keyword() {
    let p = parse_ok("f: func(int) -> int = x");
    match &p.stmts[0] {
        zz_frontend::ast::Stmt::Decl { ty, .. } => {
            let ty = ty.as_ref().expect("expected type annotation");
            match &ty.kind {
                TyKind::Func(params, ret) => {
                    assert_eq!(params.len(), 1);
                    assert!(matches!(params[0].kind, TyKind::Int));
                    assert!(matches!(ret.kind, TyKind::Int));
                }
                other => panic!("expected Func, got {other:?}"),
            }
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn parses_func_type_multi_params() {
    let p = parse_ok("f: func(int, str) -> bool = x");
    match &p.stmts[0] {
        zz_frontend::ast::Stmt::Decl { ty, .. } => {
            let ty = ty.as_ref().expect("expected type annotation");
            match &ty.kind {
                TyKind::Func(params, ret) => {
                    assert_eq!(params.len(), 2);
                    assert!(matches!(params[0].kind, TyKind::Int));
                    assert!(matches!(params[1].kind, TyKind::Str));
                    assert!(matches!(ret.kind, TyKind::Bool));
                }
                other => panic!("expected Func, got {other:?}"),
            }
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn parses_func_type_no_params() {
    let p = parse_ok("f: func() -> int = x");
    match &p.stmts[0] {
        zz_frontend::ast::Stmt::Decl { ty, .. } => {
            let ty = ty.as_ref().expect("expected type annotation");
            match &ty.kind {
                TyKind::Func(params, ret) => {
                    assert_eq!(params.len(), 0);
                    assert!(matches!(ret.kind, TyKind::Int));
                }
                other => panic!("expected Func, got {other:?}"),
            }
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn parses_func_type_shorthand() {
    let p = parse_ok("f: (int) -> int = x");
    match &p.stmts[0] {
        zz_frontend::ast::Stmt::Decl { ty, .. } => {
            let ty = ty.as_ref().expect("expected type annotation");
            match &ty.kind {
                TyKind::Func(params, ret) => {
                    assert_eq!(params.len(), 1);
                    assert!(matches!(params[0].kind, TyKind::Int));
                    assert!(matches!(ret.kind, TyKind::Int));
                }
                other => panic!("expected Func, got {other:?}"),
            }
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn parses_func_type_shorthand_multi() {
    let p = parse_ok("f: (int, str) -> bool = x");
    match &p.stmts[0] {
        zz_frontend::ast::Stmt::Decl { ty, .. } => {
            let ty = ty.as_ref().expect("expected type annotation");
            match &ty.kind {
                TyKind::Func(params, ret) => {
                    assert_eq!(params.len(), 2);
                    assert!(matches!(params[0].kind, TyKind::Int));
                    assert!(matches!(params[1].kind, TyKind::Str));
                    assert!(matches!(ret.kind, TyKind::Bool));
                }
                other => panic!("expected Func, got {other:?}"),
            }
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn parses_func_type_returning_func() {
    let p = parse_ok("f: func(int) -> func(int) -> int = x");
    match &p.stmts[0] {
        zz_frontend::ast::Stmt::Decl { ty, .. } => {
            let ty = ty.as_ref().expect("expected type annotation");
            match &ty.kind {
                TyKind::Func(params, ret) => {
                    assert_eq!(params.len(), 1);
                    assert!(matches!(params[0].kind, TyKind::Int));
                    match &ret.kind {
                        TyKind::Func(inner_params, inner_ret) => {
                            assert_eq!(inner_params.len(), 1);
                            assert!(matches!(inner_params[0].kind, TyKind::Int));
                            assert!(matches!(inner_ret.kind, TyKind::Int));
                        }
                        other => panic!("expected inner Func, got {other:?}"),
                    }
                }
                other => panic!("expected Func, got {other:?}"),
            }
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn parses_func_type_in_func_param() {
    let p = parse_ok("func apply(f: func(int) -> int, x: int) -> int { f(x) }");
    match &p.stmts[0] {
        zz_frontend::ast::Stmt::Func { params, ret, .. } => {
            assert_eq!(params.len(), 2);
            match &params[0].ty.as_ref().unwrap().kind {
                TyKind::Func(ps, r) => {
                    assert_eq!(ps.len(), 1);
                    assert!(matches!(ps[0].kind, TyKind::Int));
                    assert!(matches!(r.kind, TyKind::Int));
                }
                other => panic!("expected Func param type, got {other:?}"),
            }
            assert!(matches!(ret.as_ref().unwrap().kind, TyKind::Int));
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn paren_type_still_parses_as_tuple() {
    let p = parse_ok("x: (int, str) = y");
    match &p.stmts[0] {
        zz_frontend::ast::Stmt::Decl { ty, .. } => {
            let ty = ty.as_ref().expect("expected type annotation");
            match &ty.kind {
                TyKind::Tuple(ts) => {
                    assert_eq!(ts.len(), 2);
                    assert!(matches!(ts[0].kind, TyKind::Int));
                    assert!(matches!(ts[1].kind, TyKind::Str));
                }
                other => panic!("expected Tuple, got {other:?}"),
            }
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn paren_type_still_parses_as_grouped() {
    let p = parse_ok("x: (int) = y");
    match &p.stmts[0] {
        zz_frontend::ast::Stmt::Decl { ty, .. } => {
            let ty = ty.as_ref().expect("expected type annotation");
            assert!(matches!(ty.kind, TyKind::Int));
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn parses_generic_struct() {
    let p = parse_ok("struct Box<T> { v: T }");
    match &p.stmts[0] {
        zz_frontend::ast::Stmt::Struct {
            name,
            generics,
            fields,
            ..
        } => {
            assert_eq!(name, &vec!["Box".to_string()]);
            assert_eq!(
                generics.iter().map(|g| g.name.clone()).collect::<Vec<_>>(),
                vec!["T".to_string()]
            );
            assert_eq!(fields.len(), 1);
            assert!(matches!(&fields[0].1.kind, TyKind::Named(n, a) if n == "T" && a.is_empty()));
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn parses_generic_struct_multi_param() {
    let p = parse_ok("struct Pair<A, B> { a: A, b: B }");
    match &p.stmts[0] {
        zz_frontend::ast::Stmt::Struct { generics, .. } => {
            assert_eq!(generics.len(), 2);
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn parses_generic_impl() {
    let p = parse_ok("impl Box<T> { func get(self) -> T { self.v } }");
    match &p.stmts[0] {
        zz_frontend::ast::Stmt::Impl {
            name,
            generics,
            methods,
            ..
        } => {
            assert_eq!(name, &vec!["Box".to_string()]);
            assert_eq!(generics.len(), 1);
            assert_eq!(methods.len(), 1);
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn struct_bounds_are_an_error() {
    let parsed = zz_frontend::parse("struct Box<T: Num> { v: T }");
    assert!(
        parsed.errors.iter().any(|e| e.message.contains("bounds")),
        "expected bounds error, got {:?}",
        parsed.errors
    );
}

#[test]
fn plain_struct_has_no_generics() {
    let p = parse_ok("struct Point { x: int }");
    match &p.stmts[0] {
        zz_frontend::ast::Stmt::Struct { generics, .. } => assert!(generics.is_empty()),
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn parses_type_alias() {
    let p = parse_ok("type Tokens = [Token]");
    match &p.stmts[0] {
        zz_frontend::ast::Stmt::TypeAlias {
            name,
            generics,
            target,
            ..
        } => {
            assert_eq!(name, &vec!["Tokens".to_string()]);
            assert!(generics.is_empty());
            assert!(
                matches!(&target.kind, TyKind::Array(t) if matches!(&t.kind, TyKind::Named(n, a) if n == "Token" && a.is_empty()))
            );
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn parses_generic_type_alias() {
    let p = parse_ok("type Pair<T> = (T, T)");
    match &p.stmts[0] {
        zz_frontend::ast::Stmt::TypeAlias {
            name,
            generics,
            target,
            ..
        } => {
            assert_eq!(name, &vec!["Pair".to_string()]);
            assert_eq!(
                generics.iter().map(|g| g.name.clone()).collect::<Vec<_>>(),
                vec!["T".to_string()]
            );
            assert!(matches!(&target.kind, TyKind::Tuple(_)));
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn type_alias_needs_equals() {
    let parsed = zz_frontend::parse("type Tokens [Token]");
    assert!(
        parsed
            .errors
            .iter()
            .any(|e| e.message.contains("expected `=`")),
        "expected `=` error, got {:?}",
        parsed.errors
    );
}

#[test]
fn type_stays_identifier_elsewhere() {
    // `type` is contextual: field access, calls, and plain variables
    // named `type` keep parsing as identifiers.
    let p = parse_ok("x := json.type(j)\ntype := 1\nprintln(type)");
    assert_eq!(p.stmts.len(), 3);
}

#[test]
fn parses_enum() {
    let p = parse_ok("enum Token { Eof, IntLit(int) }");
    match &p.stmts[0] {
        zz_frontend::ast::Stmt::Enum { name, variants, .. } => {
            assert_eq!(name, &vec!["Token".to_string()]);
            assert_eq!(variants.len(), 2);
            assert_eq!(variants[0].0.name, "Eof");
            assert!(variants[0].1.is_none());
            assert_eq!(variants[1].0.name, "IntLit");
            assert!(variants[1].1.is_some());
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn parses_multiline_enum() {
    let p = parse_ok("enum Color {\n    Red,\n    Green,\n    Custom(str),\n}");
    match &p.stmts[0] {
        zz_frontend::ast::Stmt::Enum { variants, .. } => {
            assert_eq!(variants.len(), 3);
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn duplicate_enum_variant_errors() {
    let parsed = zz_frontend::parse("enum Token { Eof, Eof }");
    assert!(
        parsed
            .errors
            .iter()
            .any(|e| e.message.contains("duplicate variant")),
        "expected duplicate variant error, got {:?}",
        parsed.errors
    );
}

#[test]
fn empty_enum_errors() {
    let parsed = zz_frontend::parse("enum Token { }");
    assert!(
        parsed
            .errors
            .iter()
            .any(|e| e.message.contains("at least one variant")),
        "expected empty-enum error, got {:?}",
        parsed.errors
    );
}

#[test]
fn parses_generic_enum() {
    let p = parse_ok("enum Box<T> { V(T), E }");
    match &p.stmts[0] {
        zz_frontend::ast::Stmt::Enum {
            name,
            generics,
            variants,
            ..
        } => {
            assert_eq!(name, &vec!["Box".to_string()]);
            assert_eq!(
                generics.iter().map(|g| g.name.clone()).collect::<Vec<_>>(),
                vec!["T".to_string()]
            );
            assert_eq!(variants.len(), 2);
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn parses_variable_mode_enum() {
    let p = parse_ok("enum Shape.. { Circle(int), Square(int, int), Nil }");
    match &p.stmts[0] {
        zz_frontend::ast::Stmt::Enum {
            variable, variants, ..
        } => {
            assert!(*variable, "expected variable mode to be recorded");
            assert_eq!(variants.len(), 3);
        }
        other => panic!("unexpected: {other:?}"),
    }

    // Fixed mode remains the default (`variable == false`).
    let p = parse_ok("enum Shape { Circle(int), Nil }");
    match &p.stmts[0] {
        zz_frontend::ast::Stmt::Enum { variable, .. } => {
            assert!(!variable, "expected fixed mode by default");
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn enum_stays_identifier_elsewhere() {
    // `enum` is contextual: plain variables named `enum` keep working.
    let p = parse_ok("enum := 1\nprintln(enum)");
    assert_eq!(p.stmts.len(), 2);
}
