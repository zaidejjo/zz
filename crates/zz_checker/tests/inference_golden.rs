//! Deterministic, in-process inference tests.
//!
//! Pins the checker's inference results (programs check cleanly and top-level
//! bindings resolve to the expected inferred types) for a small corpus, so
//! inference-engine changes are reviewable. This runs in-process via
//! `check_program`, avoiding the cwd- and module-cache-sensitive
//! `zz check --explain-inference` CLI output, which only fires on cache-miss
//! and depends on the working directory.
use std::collections::HashMap;
use zz_checker::{check_program, CheckResult, Type};
use zz_diag_core::Severity;
use zz_frontend::parse;

fn check(src: &str) -> CheckResult {
    let parsed = parse(src);
    assert!(
        parsed.errors.is_empty(),
        "parse errors in {:?}: {:?}",
        src,
        parsed.errors
    );
    check_program(
        &parsed.program,
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        HashMap::new(),
        &[],
    )
}

fn assert_clean(result: &CheckResult, src: &str) {
    let hard: Vec<_> = result
        .errors
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .collect();
    assert!(
        hard.is_empty(),
        "expected clean check for {:?}, got hard errors:\n{:#?}",
        src,
        hard
    );
}

#[test]
fn unresolved_container_binding_is_not_recorded() {
    // `xs := []` leaves an unresolved container element type. The checker
    // reports a suggestion rather than a hard error and does not record a
    // concrete type for the binding.
    let result = check("xs := []\n");
    assert_clean(&result, "xs := []");
    assert!(
        !result.bindings.contains_key("xs"),
        "unresolved container binding should not be recorded concretely: {:?}",
        result.bindings
    );
}

#[test]
fn generic_call_infers_concrete_type() {
    // Generic instantiation at a call site must pin `T` to `int`.
    let src = "func pair<T>(a: T, b: T) -> T { return a }\nans := pair(1, 2)\n";
    let result = check(src);
    assert_clean(&result, src);
    assert_eq!(
        result.bindings.get("ans"),
        Some(&Type::Int),
        "pair(1, 2) should infer ans: int, got {:?}",
        result.bindings.get("ans")
    );
}

#[test]
fn top_level_if_else_joins_to_common_type() {
    // Both arms are `int`, so the join yields `int`.
    let src = "x := if 1 > 0 { 1 } else { 2 }\n";
    let result = check(src);
    assert_clean(&result, src);
    assert_eq!(
        result.bindings.get("x"),
        Some(&Type::Int),
        "if/else join should infer x: int, got {:?}",
        result.bindings.get("x")
    );
}
