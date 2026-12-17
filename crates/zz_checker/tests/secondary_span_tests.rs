//! Secondary-span tests (Phase 5, Task 2).
//!
//! Every mismatch diagnostic carries both an "expected … here" label (the
//! annotation/declaration span) and a "found … here" label (the value span).

use zz_checker::check_program;
use zz_frontend::diag::ErrorCode;
use zz_frontend::parse;

fn check_src(src: &str) -> zz_checker::CheckResult {
    let parsed = parse(src);
    assert!(
        parsed.errors.is_empty(),
        "parse errors: {:?}",
        parsed.errors
    );
    check_program(
        &parsed.program,
        Default::default(),
        Default::default(),
        Default::default(),
        Default::default(),
        Default::default(),
        &[],
    )
}

fn find_mismatch(r: &zz_checker::CheckResult) -> &zz_diag_core::RawDiag {
    r.errors
        .iter()
        .find(|e| e.code == Some(ErrorCode(2)))
        .expect("expected a type-mismatch diagnostic (Z0002)")
}

#[test]
fn assignment_mismatch_has_found_and_expected_secondary() {
    // probe 7: p.x = "s" where p.x: int
    let r = check_src("struct P { x: int }\nfunc main() { p: P = P { x: 1 }; p.x = \"s\"\n}\n");
    let diag = find_mismatch(&r);
    assert!(
        diag.secondary
            .iter()
            .any(|s| s.message.contains("found `str`")),
        "missing found-span secondary: {diag:?}"
    );
    assert!(
        diag.secondary
            .iter()
            .any(|s| s.message.contains("expected `int`")),
        "missing expected-span secondary: {diag:?}"
    );
}

#[test]
fn return_mismatch_has_found_and_expected_secondary() {
    let r = check_src("func f() -> int { return \"s\" }\n");
    let diag = find_mismatch(&r);
    assert!(
        diag.secondary
            .iter()
            .any(|s| s.message.contains("found `str`")),
        "missing found-span secondary: {diag:?}"
    );
    assert!(
        diag.secondary
            .iter()
            .any(|s| s.message.contains("expected `int`")),
        "missing expected-span secondary: {diag:?}"
    );
}
