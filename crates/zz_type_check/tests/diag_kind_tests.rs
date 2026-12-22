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

/// `@lint(allow = match)` suppresses redundant-arm warnings inside the
/// decorated body only; a plain function immediately after still warns.
#[test]
fn lint_allow_suppresses_redundant_arm_inside_body_only() {
    let src = r#"
@lint(allow = "match")
func a(x: int) -> int {
    match x {
        1 => 1,
        1 => 2,
        _ => 3,
    }
}

func b(x: int) -> int {
    match x {
        1 => 1,
        1 => 2,
        _ => 3,
    }
}
"#;
    let r = check_src(src);
    // decorated `a` suppresses the redundant-arm warning; plain `b` still warns
    let count = r
        .errors
        .iter()
        .filter(|e| e.message.contains("unreachable match arm"))
        .count();
    assert_eq!(
        count, 1,
        "only the plain function warns about redundant arm, got {count}"
    );
}

/// `@lint(deny = match)` upgrades a redundant match arm to a hard error.
#[test]
fn lint_deny_upgrades_redundant_arm_to_error() {
    let src = r#"
@lint(deny = "match")
func f(x: int) -> int {
    match x {
        1 => 1,
        1 => 2,
        _ => 3,
    }
}
"#;
    let r = check_src(src);
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("unreachable match arm")),
        "redundant arm should be an error under @lint(deny = match), got: {r:?}"
    );
}

/// `@lint` levels do not leak between declarations: `deny` on the first
/// function does not change the default `Warn` of the second.
#[test]
fn lint_levels_do_not_leak_between_declarations() {
    let src = r#"
@lint(deny = "match")
func a(x: int) -> int {
    match x {
        1 => 1,
        1 => 2,
        _ => 3,
    }
}

func b(x: int) -> int {
    match x {
        1 => 1,
        1 => 2,
        _ => 3,
    }
}
"#;
    let r = check_src(src);
    // `a`: redundant arm is an error (Deny)
    let error_count = r
        .errors
        .iter()
        .filter(|e| {
            e.message.contains("unreachable match arm")
                && e.severity == zz_diag_core::Severity::Error
        })
        .count();
    assert_eq!(
        error_count, 1,
        "only the @lint(deny=match) function errors, got {error_count}"
    );
    // `b`: redundant arm is only a warning (default Warn)
    let warning_count = r
        .errors
        .iter()
        .filter(|e| {
            e.message.contains("unreachable match arm")
                && e.severity == zz_diag_core::Severity::Warning
        })
        .count();
    assert_eq!(
        warning_count, 1,
        "plain function still warns, got {warning_count}"
    );
}

/// `@lint(allow = unused)` suppresses unused-variable warnings inside the
/// decorated body only; a plain function immediately after still warns.
#[test]
fn lint_allow_unused_suppresses_unused_var_inside_body_only() {
    let src = r#"
@lint(allow = unused)
func a() -> int {
    x := 1
    return 0
}

func b() -> int {
    y := 2
    return 0
}
"#;
    let r = check_src(src);
    let count = r
        .errors
        .iter()
        .filter(|e| e.message.contains("unused variable"))
        .count();
    assert_eq!(
        count, 1,
        "only the plain function warns about unused var, got {count}"
    );
}

/// `@lint(deny = unused)` upgrades an unused variable to a hard error.
#[test]
fn lint_deny_unused_upgrades_to_error() {
    let src = r#"
@lint(deny = unused)
func f() -> int {
    x := 1
    return 0
}
"#;
    let r = check_src(src);
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("unused variable")
                && e.severity == zz_diag_core::Severity::Error),
        "unused variable should be an error under @lint(deny = unused), got: {r:?}"
    );
}

/// `@lint(allow = unused)` levels do not leak between declarations.
#[test]
fn lint_unused_levels_do_not_leak_between_declarations() {
    let src = r#"
@lint(deny = unused)
func a() -> int {
    x := 1
    return 0
}

func b() -> int {
    y := 2
    return 0
}
"#;
    let r = check_src(src);
    // `a`: unused var is an error (Deny)
    let error_count = r
        .errors
        .iter()
        .filter(|e| {
            e.message.contains("unused variable") && e.severity == zz_diag_core::Severity::Error
        })
        .count();
    assert_eq!(
        error_count, 1,
        "only the @lint(deny=unused) function errors, got {error_count}"
    );
    // `b`: unused var is only a warning (default Warn)
    let warning_count = r
        .errors
        .iter()
        .filter(|e| {
            e.message.contains("unused variable") && e.severity == zz_diag_core::Severity::Warning
        })
        .count();
    assert_eq!(
        warning_count, 1,
        "plain function still warns, got {warning_count}"
    );
}

/// Unused imports are suppressed when `Style` is `Allow` (e.g. `@lint(allow =
/// style)` or CLI `--allow style`), consistent with the `LevelSet` doc
/// listing "import hygiene" under `Style` (`crates/zz_diag_core/src/level.rs:16`).
#[test]
fn unused_import_suppressed_when_style_allow() {
    use zz_checker::check_program_with_module_ns;
    use zz_diag_core::{LevelSet, LintGroup, LintLevel};

    let src = "import std.fs
func main() -> int { return 0 }
";
    let parsed = zz_frontend::parse(src);
    assert!(
        parsed.errors.is_empty(),
        "parse errors: {:?}",
        parsed.errors
    );

    // Default: Style = Warn → unused import warns.
    let mut levels = LevelSet::default();
    let (r, _) = zz_checker::check_program_with_module_ns_typed(
        &parsed.program,
        Default::default(),
        Default::default(),
        Default::default(),
        Default::default(),
        Default::default(),
        Default::default(),
        Default::default(),
        "",
        &[],
        levels.clone(),
        Default::default(),
    );
    assert!(
        r.errors.iter().any(|e| e.message.contains("unused import")),
        "default should warn about unused import, got: {r:?}"
    );

    // Style = Allow → unused import suppressed.
    levels.set(LintGroup::Style, LintLevel::Allow);
    let (r, _) = zz_checker::check_program_with_module_ns_typed(
        &parsed.program,
        Default::default(),
        Default::default(),
        Default::default(),
        Default::default(),
        Default::default(),
        Default::default(),
        Default::default(),
        "",
        &[],
        levels,
        Default::default(),
    );
    assert!(
        !r.errors.iter().any(|e| e.message.contains("unused import")),
        "Style=Allow should suppress unused import, got: {r:?}"
    );
}
