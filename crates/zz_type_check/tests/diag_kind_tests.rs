//! DiagKind migration tests for zz_type_check (Phase 5, Task 2).
//!
//! Verifies that TypeMismatch emission sites route through DiagKind and
//! produce secondary spans for expected/found types.

use zz_checker::check_program;
use zz_diag_core::ErrorCode;
use zz_frontend::parse;

fn check_src(src: &str) -> zz_checker_core::CheckResult {
    let parsed = parse(src);
    assert!(
        parsed.errors.is_empty(),
        "parse errors: {:?}",
        parsed.errors
    );
    check_program(
        &parsed.program,
        std::collections::HashMap::new(),
        std::collections::HashMap::new(),
        std::collections::HashMap::new(),
        std::collections::HashMap::new(),
        std::collections::HashMap::new(),
        &[],
    )
}

#[test]
fn type_mismatch_has_expected_and_found_secondary() {
    let r = check_src("x:int = \"hello\"\n");
    let diag = r
        .errors
        .iter()
        .find(|e| e.code == Some(ErrorCode(2)))
        .unwrap();
    assert!(
        diag.secondary
            .iter()
            .any(|s| s.message.contains("expected `int`")),
        "expected secondary label for expected type, got: {diag:?}"
    );
    assert!(
        diag.secondary
            .iter()
            .any(|s| s.message.contains("found `str`")),
        "expected secondary label for found type, got: {diag:?}"
    );
}

#[test]
fn undefined_var_has_code_1() {
    let r = check_src("dont_exist()\n");
    assert!(
        r.errors.iter().any(|e| e.code == Some(ErrorCode(1))),
        "expected ErrorCode(1) for undefined var, got: {:?}",
        r.errors
    );
}
