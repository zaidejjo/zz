//! Maranget-style match exhaustiveness / redundancy checking.
//!
//! Pure core: given a scrutinee type and its constructor space, decides
//! which constructors are not covered by a list of patterns (with named
//! witnesses) and which arms are unreachable. Guards are the caller's
//! responsibility — this module only sees unguarded patterns.
//!
//! No `Checker` state is consulted here, so the core is unit-testable in
//! isolation.
//!
//! `#[allow(dead_code)]`: the public items below are consumed by
//! `check_exhaustive` in the next task; they are unit-tested here.

#![allow(dead_code)]

use zz_span_ast::ast::{Lit, MatchArm, Pattern};
use zz_span_ast::span::Span;
use zz_types::Type;

/// One constructor in a type's value space (the `Finite` case).
#[derive(Debug, Clone, PartialEq)]
pub enum Constructor {
    Enum { ename: String, variant: String },
    Literal(Lit),
    Tuple { arity: usize },
    Wildcard,
}

/// The value space of a type.
#[derive(Debug, Clone, PartialEq)]
pub enum Space {
    /// Exactly these constructors inhabit the type.
    Finite(Vec<Constructor>),
    /// Open domain (int / float / str): only a wildcard covers everything;
    /// literal patterns cover a single point and leave the rest missing.
    Open,
}

/// What the head of a pattern commits to.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Head {
    Wildcard,
    Literal(Lit),
    Variant(String),
    Tuple(usize),
}

#[derive(Debug, Clone, PartialEq)]
pub struct MatchAnalysis {
    pub exhaustive: bool,
    /// Witness patterns for constructors not covered by any arm.
    pub missing: Vec<Pattern>,
    /// Indices into `arms` of unreachable (redundant) unguarded arms.
    pub redundant: Vec<usize>,
}

/// Value space of a type. `enum_variants` is the scrutinee enum's
/// `(name, payload)` list — consulted only for `Type::Enum`.
pub fn space_of(ty: &Type, enum_variants: &[(String, Option<Type>)]) -> Space {
    match ty {
        Type::Enum(ename, _) => Space::Finite(
            enum_variants
                .iter()
                .map(|(v, _)| Constructor::Enum {
                    ename: ename.clone(),
                    variant: v.clone(),
                })
                .collect(),
        ),
        Type::Option(_) => Space::Finite(vec![
            Constructor::Enum {
                ename: "Option".into(),
                variant: "some".into(),
            },
            Constructor::Enum {
                ename: "Option".into(),
                variant: "none".into(),
            },
        ]),
        Type::Result(_, _) => Space::Finite(vec![
            Constructor::Enum {
                ename: "Result".into(),
                variant: "ok".into(),
            },
            Constructor::Enum {
                ename: "Result".into(),
                variant: "err".into(),
            },
        ]),
        Type::Bool => Space::Finite(vec![
            Constructor::Literal(Lit::Bool(true)),
            Constructor::Literal(Lit::Bool(false)),
        ]),
        Type::Int | Type::Float | Type::Str => Space::Open,
        Type::Tuple(ts) => Space::Finite(vec![Constructor::Tuple { arity: ts.len() }]),
        // Unit, Var, Named, Never, Error, etc.: either a single inhabitant
        // covered by a catch-all, or an uninferred/opaque type we can't
        // analyze — conservatively assume covered (no constructors to check).
        _ => Space::Finite(Vec::new()),
    }
}

/// Top-level constructor a pattern commits to, or `None` for `or`-patterns
/// (callers flatten them first).
pub fn head_of(pat: &Pattern) -> Option<Head> {
    match pat {
        Pattern::Wildcard { .. } | Pattern::Binding { .. } => Some(Head::Wildcard),
        Pattern::Literal { value, .. } => Some(Head::Literal(value.clone())),
        Pattern::Variant { name, .. } => Some(Head::Variant(name.clone())),
        Pattern::Tuple { pats, .. } => Some(Head::Tuple(pats.len())),
        Pattern::Or { .. } => None,
    }
}

/// True when `pat` matches every value (catch-all): wildcard, binding, or
/// an `or`-pattern containing one.
pub fn is_catch_all(pat: &Pattern) -> bool {
    match pat {
        Pattern::Wildcard { .. } | Pattern::Binding { .. } => true,
        Pattern::Or { pats, .. } => pats.iter().any(is_catch_all),
        _ => false,
    }
}

/// Does `pat` cover constructor `ctor` at the top level?
fn pat_covers_ctor(pat: &Pattern, ctor: &Constructor) -> bool {
    match (pat, ctor) {
        (Pattern::Wildcard { .. } | Pattern::Binding { .. }, _) => true,
        (Pattern::Literal { value, .. }, Constructor::Literal(l)) => value == l,
        (Pattern::Variant { name, .. }, Constructor::Enum { variant, .. }) => name == variant,
        (Pattern::Tuple { pats, .. }, Constructor::Tuple { arity }) => pats.len() == *arity,
        (Pattern::Or { pats, .. }, ctor) => pats.iter().any(|p| pat_covers_ctor(p, ctor)),
        _ => false,
    }
}

/// Does head `h` match space constructor `ctor`? Variant names are matched
/// by name only — the enum name is implied by the space being that enum's.
fn head_matches(h: &Head, ctor: &Constructor) -> bool {
    match (h, ctor) {
        (Head::Wildcard, _) => true,
        (Head::Literal(l), Constructor::Literal(c)) => l == c,
        (Head::Variant(name), Constructor::Enum { variant, .. }) => name == variant,
        (Head::Tuple(arity), Constructor::Tuple { arity: c }) => arity == c,
        _ => false,
    }
}

/// Payload type carried by a constructor, if any: `Option.some`/`Result.ok`/
/// `Result.err` carry their inner type; a user enum variant carries its
/// registered payload (or `None` for unit variants). Literal/tuple/wildcard
/// constructors carry nothing here (tuples are treated as covered once a
/// tuple pattern appears).
fn ctor_payload_ty(
    ctor: &Constructor,
    ty: &Type,
    enum_variants: &[(String, Option<Type>)],
) -> Option<Type> {
    match (ctor, ty) {
        (Constructor::Enum { variant, .. }, Type::Option(inner)) if variant == "some" => {
            Some((**inner).clone())
        }
        (Constructor::Enum { variant, .. }, Type::Result(ok, _err)) if variant == "ok" => {
            Some((**ok).clone())
        }
        (Constructor::Enum { variant, .. }, Type::Result(_ok, err)) if variant == "err" => {
            Some((**err).clone())
        }
        (Constructor::Enum { variant, .. }, Type::Enum(_, _)) => enum_variants
            .iter()
            .find(|(v, _)| v == variant)
            .and_then(|(_, p)| p.clone()),
        _ => None,
    }
}

/// Argument patterns of the arms covering `ctor`, or a wildcard when a
/// covering arm omits the payload.
fn covering_args(ctor: &Constructor, pats: &[Pattern]) -> Vec<Pattern> {
    pats.iter()
        .filter(|p| pat_covers_ctor(p, ctor))
        .map(arg_of)
        .collect()
}

/// Argument pattern of a variant/tuple pattern, or a wildcard if none.
fn arg_of(pat: &Pattern) -> Pattern {
    match pat {
        Pattern::Variant { arg: Some(a), .. } => (**a).clone(),
        Pattern::Tuple { pats, .. } if !pats.is_empty() => pats[0].clone(),
        _ => Pattern::Wildcard {
            span: Span::new(0, 0),
            node_id: Default::default(),
        },
    }
}

/// Build a witness pattern for a constructor that is not covered.
fn witness_for(ctor: &Constructor, arg: Option<Pattern>) -> Pattern {
    match ctor {
        Constructor::Enum { variant, .. } => Pattern::Variant {
            name: variant.clone(),
            arg: arg.map(Box::new),
            span: Span::new(0, 0),
            node_id: Default::default(),
        },
        Constructor::Literal(l) => Pattern::Literal {
            value: l.clone(),
            span: Span::new(0, 0),
            node_id: Default::default(),
        },
        Constructor::Tuple { arity } => Pattern::Tuple {
            pats: (0..*arity)
                .map(|_| Pattern::Wildcard {
                    span: Span::new(0, 0),
                    node_id: Default::default(),
                })
                .collect(),
            span: Span::new(0, 0),
            node_id: Default::default(),
        },
        Constructor::Wildcard => Pattern::Wildcard {
            span: Span::new(0, 0),
            node_id: Default::default(),
        },
    }
}

/// Wrap a payload witness `w` inside constructor `ctor`.
fn wrap_in(ctor: &Constructor, w: Pattern) -> Pattern {
    match ctor {
        Constructor::Enum { variant, .. } => Pattern::Variant {
            name: variant.clone(),
            arg: Some(Box::new(w)),
            span: Span::new(0, 0),
            node_id: Default::default(),
        },
        Constructor::Tuple { .. } => Pattern::Tuple {
            pats: vec![w],
            span: Span::new(0, 0),
            node_id: Default::default(),
        },
        _ => w,
    }
}

/// Render a pattern as a short source snippet for diagnostics / fixits.
pub fn pat_snippet(pat: &Pattern) -> String {
    match pat {
        Pattern::Wildcard { .. } => "_".into(),
        Pattern::Binding { name, .. } => name.name.clone(),
        Pattern::Literal { value, .. } => match value {
            Lit::Bool(b) => b.to_string(),
            Lit::Int(i) => i.to_string(),
            Lit::Float(f) => f.to_string(),
            Lit::Str(s) => format!("\"{s}\""),
        },
        Pattern::Variant {
            name, arg: None, ..
        } => format!(".{name}"),
        Pattern::Variant {
            name,
            arg: Some(arg),
            ..
        } => format!(".{}({})", name, pat_snippet(arg)),
        Pattern::Tuple { .. } => "(_, ...)".into(),
        Pattern::Or { pats, .. } => pats.iter().map(pat_snippet).collect::<Vec<_>>().join(" | "),
    }
}

/// Constructors of `space` not covered by `pats`, as witness patterns.
fn missing_patterns(
    ty: &Type,
    pats: &[Pattern],
    space: &Space,
    enum_variants: &[(String, Option<Type>)],
) -> Vec<Pattern> {
    if pats.iter().any(is_catch_all) {
        return Vec::new();
    }
    match space {
        Space::Open => {
            // A scalar domain can only be covered by a catch-all; literal
            // patterns cover single points. When every arm is a non-literal
            // (e.g. a variant that will already be reported as a mismatch),
            // skip the exhaustiveness noise and let the mismatch errors lead
            // (#246).
            if pats.iter().any(is_catch_all) {
                Vec::new()
            } else if pats.iter().any(|p| matches!(p, Pattern::Literal { .. })) {
                vec![witness_for(&Constructor::Wildcard, None)]
            } else {
                Vec::new()
            }
        }
        Space::Finite(ctors) => {
            let mut missing = Vec::new();
            for ctor in ctors {
                if !pats.iter().any(|p| pat_covers_ctor(p, ctor)) {
                    missing.push(witness_for(ctor, None));
                    continue;
                }
                // Covered at top level: recurse into the payload if any.
                if let Some(payload_ty) = ctor_payload_ty(ctor, ty, enum_variants) {
                    let sub_pats = covering_args(ctor, pats);
                    let sub_missing = missing_patterns(
                        &payload_ty,
                        &sub_pats,
                        &space_of(&payload_ty, enum_variants),
                        enum_variants,
                    );
                    for w in sub_missing {
                        missing.push(wrap_in(ctor, w));
                    }
                }
            }
            missing
        }
    }
}

/// Does pattern `a` (earlier) subsume pattern `b` (later)? If so `b` is
/// redundant given `a`. `ty` is the scrutinee type (used for payload types).
/// `space` is only forwarded into recursive calls (tuple elements keep the
/// enclosing space), hence the allow.
#[allow(clippy::only_used_in_recursion)]
fn covers(
    a: &Pattern,
    b: &Pattern,
    ty: &Type,
    space: &Space,
    enum_variants: &[(String, Option<Type>)],
) -> bool {
    if is_catch_all(a) {
        return true;
    }
    if is_catch_all(b) {
        return false;
    }
    let ha = match head_of(a) {
        Some(h) => h,
        None => return false,
    };
    let hb = match head_of(b) {
        Some(h) => h,
        None => return false,
    };
    // Find a space constructor both heads commit to.
    let ctor = match (&ha, &hb) {
        (Head::Literal(la), Head::Literal(lb)) if la == lb => Constructor::Literal(la.clone()),
        (Head::Variant(na), Head::Variant(nb)) if na == nb => Constructor::Enum {
            ename: String::new(),
            variant: na.clone(),
        },
        (Head::Tuple(ia), Head::Tuple(ib)) if ia == ib => Constructor::Tuple { arity: *ia },
        _ => return false,
    };
    if !head_matches(&ha, &ctor) || !head_matches(&hb, &ctor) {
        return false;
    }
    // Heads match: for payload constructors, recurse into the payload.
    match (&ctor, a, b) {
        (
            Constructor::Enum { .. },
            Pattern::Variant { arg: aa, .. },
            Pattern::Variant { arg: bb, .. },
        ) => {
            let Some(payload_ty) = ctor_payload_ty(&ctor, ty, enum_variants) else {
                return true; // unit variant: matching head is enough
            };
            let none_pat = Pattern::Wildcard {
                span: Span::new(0, 0),
                node_id: Default::default(),
            };
            let pa = aa.as_deref().unwrap_or(&none_pat);
            let pb = bb.as_deref().unwrap_or(&none_pat);
            covers(
                pa,
                pb,
                &payload_ty,
                &space_of(&payload_ty, enum_variants),
                enum_variants,
            )
        }
        (
            Constructor::Tuple { .. },
            Pattern::Tuple { pats: aa, .. },
            Pattern::Tuple { pats: bb, .. },
        ) => {
            if aa.len() != bb.len() {
                return false;
            }
            aa.iter()
                .zip(bb.iter())
                .all(|(xa, xb)| covers(xa, xb, ty, space, enum_variants))
        }
        _ => true,
    }
}

/// Indices of rows made redundant by an earlier row.
fn redundant_rows(
    matrix: &[Vec<Pattern>],
    ty: &Type,
    space: &Space,
    enum_variants: &[(String, Option<Type>)],
) -> Vec<usize> {
    let mut redundant = Vec::new();
    for i in 0..matrix.len() {
        for j in 0..i {
            if covers(&matrix[j][0], &matrix[i][0], ty, space, enum_variants) {
                redundant.push(i);
                break;
            }
        }
    }
    redundant
}

/// Analyze a match: which constructors are missing (witnesses) and which
/// unguarded arms are unreachable. `arms` are the original arms (guards
/// are excluded from the matrix and can never be redundant).
pub fn analyze_match(
    arms: &[MatchArm],
    ty: &Type,
    enum_variants: &[(String, Option<Type>)],
) -> MatchAnalysis {
    let unguarded: Vec<(usize, &Pattern)> = arms
        .iter()
        .enumerate()
        .filter(|(_, a)| a.guard.is_none())
        .map(|(i, a)| (i, &a.pat))
        .collect();
    let space = space_of(ty, enum_variants);
    let pats: Vec<Pattern> = unguarded.iter().map(|(_, p)| (*p).clone()).collect();
    let missing = missing_patterns(ty, &pats, &space, enum_variants);
    let matrix: Vec<Vec<Pattern>> = pats.iter().map(|p| vec![p.clone()]).collect();
    let redundant_positions = redundant_rows(&matrix, ty, &space, enum_variants);
    let redundant = redundant_positions
        .iter()
        .map(|pos| unguarded[*pos].0)
        .collect();
    MatchAnalysis {
        exhaustive: missing.is_empty(),
        missing,
        redundant,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use zz_span_ast::ast::{Expr, Ident};
    use zz_span_ast::span::Span;

    fn wc() -> Pattern {
        Pattern::Wildcard {
            span: Span::new(0, 0),
            node_id: Default::default(),
        }
    }
    fn bind(name: &str) -> Pattern {
        Pattern::Binding {
            name: Ident {
                name: name.to_string(),
                span: Span::new(0, 0),
            },
            node_id: Default::default(),
        }
    }
    fn lit(b: bool) -> Pattern {
        Pattern::Literal {
            value: Lit::Bool(b),
            span: Span::new(0, 0),
            node_id: Default::default(),
        }
    }
    fn var(name: &str) -> Pattern {
        Pattern::Variant {
            name: name.to_string(),
            arg: None,
            span: Span::new(0, 0),
            node_id: Default::default(),
        }
    }
    fn var_with_arg(name: &str, arg: Pattern) -> Pattern {
        Pattern::Variant {
            name: name.to_string(),
            arg: Some(Box::new(arg)),
            span: Span::new(0, 0),
            node_id: Default::default(),
        }
    }
    fn arm(pat: Pattern, guarded: bool) -> MatchArm {
        let body = Expr::Bool {
            value: true,
            span: Span::new(0, 0),
            node_id: Default::default(),
        };
        MatchArm {
            pat,
            guard: if guarded {
                Some(Expr::Bool {
                    value: true,
                    span: Span::new(0, 0),
                    node_id: Default::default(),
                })
            } else {
                None
            },
            body,
            span: Span::new(0, 0),
            node_id: Default::default(),
        }
    }
    fn empty_variants() -> Vec<(String, Option<Type>)> {
        Vec::new()
    }

    #[test]
    fn space_of_bool_is_finite_true_false() {
        assert_eq!(
            space_of(&Type::Bool, &empty_variants()),
            Space::Finite(vec![
                Constructor::Literal(Lit::Bool(true)),
                Constructor::Literal(Lit::Bool(false)),
            ])
        );
    }

    #[test]
    fn space_of_option_is_some_none() {
        let s = space_of(&Type::Option(Box::new(Type::Int)), &empty_variants());
        assert!(matches!(s, Space::Finite(ctors) if ctors.len() == 2));
    }

    #[test]
    fn space_of_int_is_open() {
        assert_eq!(space_of(&Type::Int, &empty_variants()), Space::Open);
    }

    #[test]
    fn head_of_literal_and_variant() {
        assert_eq!(head_of(&lit(true)), Some(Head::Literal(Lit::Bool(true))));
        assert_eq!(head_of(&var("some")), Some(Head::Variant("some".into())));
        assert_eq!(head_of(&wc()), Some(Head::Wildcard));
    }

    #[test]
    fn bool_exhaustive_true_false() {
        let arms = [arm(lit(true), false), arm(lit(false), false)];
        let a = analyze_match(&arms, &Type::Bool, &empty_variants());
        assert!(a.exhaustive);
        assert!(a.missing.is_empty());
        assert!(a.redundant.is_empty());
    }

    #[test]
    fn bool_missing_false_witness() {
        let arms = [arm(lit(true), false)];
        let a = analyze_match(&arms, &Type::Bool, &empty_variants());
        assert!(!a.exhaustive);
        assert_eq!(a.missing.len(), 1);
        assert!(matches!(
            &a.missing[0],
            Pattern::Literal {
                value: Lit::Bool(false),
                ..
            }
        ));
    }

    #[test]
    fn option_exhaustive_some_none() {
        let arms = [
            arm(var_with_arg("some", wc()), false),
            arm(var("none"), false),
        ];
        let a = analyze_match(&arms, &Type::Option(Box::new(Type::Int)), &empty_variants());
        assert!(a.exhaustive);
        assert!(a.missing.is_empty());
    }

    #[test]
    fn option_missing_none_witness() {
        let arms = [arm(var_with_arg("some", wc()), false)];
        let a = analyze_match(&arms, &Type::Option(Box::new(Type::Int)), &empty_variants());
        assert!(!a.exhaustive);
        assert_eq!(a.missing.len(), 1);
        assert!(matches!(&a.missing[0], Pattern::Variant { name, .. } if name == "none"));
    }

    #[test]
    fn option_nested_missing_some_none_witness() {
        // Option<Option<Int>>: .some(.some(v)) + .none leaves .some(.none) uncovered.
        let arms = [
            arm(var_with_arg("some", var_with_arg("some", bind("v"))), false),
            arm(var("none"), false),
        ];
        let a = analyze_match(
            &arms,
            &Type::Option(Box::new(Type::Option(Box::new(Type::Int)))),
            &empty_variants(),
        );
        assert!(!a.exhaustive);
        assert_eq!(a.missing.len(), 1);
        match &a.missing[0] {
            Pattern::Variant { name, arg, .. } if name == "some" => {
                assert!(
                    matches!(arg.as_deref(), Some(Pattern::Variant { name, .. }) if name == "none")
                );
            }
            other => panic!("expected `.some(.none)` witness, got {other:?}"),
        }
    }

    #[test]
    fn int_missing_wildcard() {
        let arms = [arm(
            Pattern::Literal {
                value: Lit::Int(1),
                span: Span::new(0, 0),
                node_id: Default::default(),
            },
            false,
        )];
        let a = analyze_match(&arms, &Type::Int, &empty_variants());
        assert!(!a.exhaustive);
        assert_eq!(a.missing.len(), 1);
        assert!(matches!(&a.missing[0], Pattern::Wildcard { .. }));
    }

    #[test]
    fn redundant_duplicate_literal() {
        let arms = [
            arm(lit(true), false),
            arm(lit(true), false),
            arm(lit(false), false),
        ];
        let a = analyze_match(&arms, &Type::Bool, &empty_variants());
        assert!(a.exhaustive);
        assert_eq!(a.redundant, vec![1]);
    }

    #[test]
    fn redundant_after_catch_all() {
        let arms = [arm(wc(), false), arm(lit(true), false)];
        let a = analyze_match(&arms, &Type::Bool, &empty_variants());
        assert!(a.exhaustive);
        assert_eq!(a.redundant, vec![1]);
    }

    #[test]
    fn guarded_arm_excluded_from_matrix() {
        // A guarded `.some` arm does not cover `some`; `.none` alone leaves
        // `.some` missing.
        let arms = [
            arm(var_with_arg("some", wc()), true),
            arm(var("none"), false),
        ];
        let a = analyze_match(&arms, &Type::Option(Box::new(Type::Int)), &empty_variants());
        assert!(!a.exhaustive);
        assert_eq!(a.missing.len(), 1);
        assert!(matches!(&a.missing[0], Pattern::Variant { name, .. } if name == "some"));
    }

    #[test]
    fn user_enum_missing_variant() {
        let variants = vec![("Eof".into(), None), ("IntLit".into(), Some(Type::Int))];
        let arms = [arm(var("Eof"), false)];
        let a = analyze_match(&arms, &Type::Enum("Token".into(), vec![]), &variants);
        assert!(!a.exhaustive);
        assert_eq!(a.missing.len(), 1);
        assert!(matches!(&a.missing[0], Pattern::Variant { name, .. } if name == "IntLit"));
    }

    #[test]
    fn pat_snippet_renders_nested_payload() {
        // A witness that carries a nested payload must render the full
        // constructor path (.some(.none)), not collapse to .some(_).
        let pat = var_with_arg("some", var("none"));
        assert_eq!(pat_snippet(&pat), ".some(.none)");
    }
}
