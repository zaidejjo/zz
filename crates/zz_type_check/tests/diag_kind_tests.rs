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

/// `@lint(allow = naming)` compiles without errors on a function using shadowing.
/// (Naming group has no emission sites in v1, so this just verifies the decorator
/// is accepted and does not crash.)
#[test]
fn lint_allow_naming_on_shadowing_function() {
    let src = r#"
@lint(allow = naming)
func f(x: int) -> int {
    x = x + 1
    return x
}

func main() -> int {
    return f(1)
}
"#;
    let r = check_src(src);
    assert!(
        r.errors.is_empty(),
        "should have no errors with @lint(allow = naming), got: {r:?}"
    );
}

/// Multiple actions on one decorator: `@lint(allow = unused, deny = naming)`.
/// Verifies both keys are accepted and each action's level is applied.
#[test]
fn lint_multiple_keys_on_one_decorator() {
    let src = r#"
@lint(allow = unused, deny = naming)
func f(x: int) -> int {
    y := 0
    return 0
}

func main() -> int {
    return f(1)
}
"#;
    let r = check_src(src);
    // unused var y is suppressed by allow → no warning
    let has_unused_warning = r
        .errors
        .iter()
        .any(|e| e.message.contains("unused variable"));
    assert!(
        !has_unused_warning,
        "unused var should be suppressed by allow, got: {r:?}"
    );
    // No naming emission sites in v1, so deny = naming produces no error
    let has_naming_error = r.errors.iter().any(|e| e.code == Some(ErrorCode(81)));
    assert!(
        !has_naming_error,
        "no naming error expected (naming has no emission sites in v1), got: {r:?}"
    );
}

/// Duplicate key `@lint(allow = unused, allow = unused)` → Z0082.
#[test]
fn lint_duplicate_key_z0082() {
    let src = r#"
@lint(allow = unused, allow = unused)
func main() -> int { return 0 }
"#;
    let r = check_src(src);
    assert!(
        r.errors.iter().any(|e| e.code == Some(ErrorCode(82))),
        "should have Z0082 duplicate key error, got: {r:?}"
    );
}

/// Unknown action key `@lint(bogus = unused)` → Z0080.
#[test]
fn lint_unknown_action_z0080() {
    let src = r#"
@lint(bogus = unused)
func main() -> int { return 0 }
"#;
    let r = check_src(src);
    assert!(
        r.errors.iter().any(|e| e.code == Some(ErrorCode(80))),
        "should have Z0080 unknown action error, got: {r:?}"
    );
}

/// Unknown target group `@lint(allow = bogus)` → Z0081.
#[test]
fn lint_unknown_target_z0081() {
    let src = r#"
@lint(allow = bogus)
func main() -> int { return 0 }
"#;
    let r = check_src(src);
    assert!(
        r.errors.iter().any(|e| e.code == Some(ErrorCode(81))),
        "should have Z0081 invalid target error, got: {r:?}"
    );
}

/// Dead suppression for each of the four groups with warn_dead_suppression.
/// Uses string-literal target syntax for `match` (a ZZ keyword).
#[test]
fn dead_suppression_all_groups() {
    use zz_checker::check_program_with_module_ns_typed;
    use zz_checker_core::CheckerConfig;
    use zz_diag_core::{LevelSet, LintGroup, LintLevel};

    let cases: &[(&str, LintGroup)] = &[
        (
            "@lint(allow = unused)
func f() -> int { return 0 }
",
            LintGroup::Unused,
        ),
        (
            r#"@lint(allow = "match")
func f() -> int { return 0 }
"#,
            LintGroup::Match,
        ),
        (
            "@lint(allow = naming)
func f() -> int { return 0 }
",
            LintGroup::Naming,
        ),
        (
            "@lint(allow = style)
func f() -> int { return 0 }
",
            LintGroup::Style,
        ),
    ];

    for (src, group) in cases {
        let parsed = zz_frontend::parse(src);
        assert!(
            parsed.errors.is_empty(),
            "parse errors for {src:?}: {:?}",
            parsed.errors
        );
        let mut levels = LevelSet::default();
        // Set the group to Warn at base so that "allow" actually suppresses something.
        levels.set(*group, LintLevel::Warn);
        let config = CheckerConfig {
            warn_dead_suppression: true,
            needs_span_types: false,
        };
        let (r, _) = check_program_with_module_ns_typed(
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
            config,
        );
        let has_z0083 = r.errors.iter().any(|e| e.code == Some(ErrorCode(83)));
        assert!(
            has_z0083,
            "dead suppression should fire Z0083 for group {:?} in {src:?}, got: {r:?}",
            group
        );
    }
}

/// `@lint(allow = unused)` suppresses the "unused struct" warning.
#[test]
fn lint_allow_unused_suppresses_unused_struct() {
    let src = r#"
@lint(allow = unused)
struct Point { x: int, y: int }
func main() -> int { return 0 }
"#;
    let r = check_src(src);
    assert!(
        !r.errors.iter().any(|e| e.message.contains("unused struct")),
        "@lint(allow = unused) should suppress unused struct warning, got: {r:?}"
    );
}

/// `@lint(deny = unused)` upgrades unused struct to an error.
#[test]
fn lint_deny_unused_upgrades_unused_struct_to_error() {
    let src = r#"
@lint(deny = unused)
struct Point { x: int, y: int }
func main() -> int { return 0 }
"#;
    let r = check_src(src);
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("unused struct")
                && e.severity == zz_diag_core::Severity::Error),
        "@lint(deny = unused) should upgrade unused struct to error, got: {r:?}"
    );
}

/// `@lint(allow = unused)` suppresses unused struct field warnings.
#[test]
fn lint_allow_unused_suppresses_unused_struct_field() {
    let src = r#"
@lint(allow = unused)
struct Point { x: int, y: int }
func main() -> int { return 0 }
"#;
    let r = check_src(src);
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused struct field")),
        "@lint(allow = unused) should suppress unused struct field warnings, got: {r:?}"
    );
}

/// `@lint(allow = unused)` suppresses unused enum warning.
#[test]
fn lint_allow_unused_suppresses_unused_enum() {
    let src = r#"
@lint(allow = unused)
enum E { A, B }
func main() -> int { return 0 }
"#;
    let r = check_src(src);
    assert!(
        !r.errors.iter().any(|e| e.message.contains("unused enum")),
        "@lint(allow = unused) should suppress unused enum warning, got: {r:?}"
    );
}

/// `@lint(allow = unused)` suppresses unused enum variant warning.
#[test]
fn lint_allow_unused_suppresses_unused_enum_variant() {
    let src = r#"
@lint(allow = unused)
enum E { A, B }
func main() -> int { return 0 }
"#;
    let r = check_src(src);
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused enum variant")),
        "@lint(allow = unused) should suppress unused enum variant warning, got: {r:?}"
    );
}

/// `@lint(allow = unused)` suppresses unused trait warning.
#[test]
fn lint_allow_unused_suppresses_unused_trait() {
    let src = r#"
@lint(allow = unused)
trait Draw { func draw(self) -> int }
func main() -> int { return 0 }
"#;
    let r = check_src(src);
    assert!(
        !r.errors.iter().any(|e| e.message.contains("unused trait")),
        "@lint(allow = unused) should suppress unused trait warning, got: {r:?}"
    );
}

/// `@lint(allow = unused)` suppresses unused type alias warning.
#[test]
fn lint_allow_unused_suppresses_unused_alias() {
    let src = r#"
@lint(allow = unused)
type Point = int
func main() -> int { return 0 }
"#;
    let r = check_src(src);
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused type alias")),
        "@lint(allow = unused) should suppress unused type alias warning, got: {r:?}"
    );
}

/// Dead suppression does NOT fire when @lint(allow = unused) on an unused
/// struct actually suppresses the unused struct warning.
#[test]
fn dead_suppression_struct_not_dead_when_suppressed() {
    use zz_checker::check_program_with_module_ns_typed;
    use zz_checker_core::CheckerConfig;
    use zz_diag_core::{LevelSet, LintGroup, LintLevel};

    let src = r#"
@lint(allow = unused)
struct Point { x: int, y: int }
func main() -> int { return 0 }
"#;
    let parsed = zz_frontend::parse(src);
    assert!(
        parsed.errors.is_empty(),
        "parse errors: {:?}",
        parsed.errors
    );
    let mut levels = LevelSet::default();
    levels.set(LintGroup::Unused, LintLevel::Warn);
    let config = CheckerConfig {
        warn_dead_suppression: true,
        needs_span_types: false,
    };
    let (r, _) = check_program_with_module_ns_typed(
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
        config,
    );
    // No unused struct warning should be present (suppressed by @lint).
    assert!(
        !r.errors.iter().any(|e| e.message.contains("unused struct")),
        "@lint(allow = unused) should suppress unused struct warning, got: {r:?}"
    );
    // Z0083 should NOT fire because something WAS suppressed.
    let has_z0083 = r.errors.iter().any(|e| e.code == Some(ErrorCode(83)));
    assert!(
        !has_z0083,
        "Z0083 should NOT fire when @lint(allow = unused) suppresses something, got: {r:?}"
    );
}

/// Dead suppression does NOT fire when @lint(allow = unused) on struct
/// with unused fields actually suppresses them.
#[test]
fn dead_suppression_struct_not_dead_when_field_suppressed() {
    use zz_checker::check_program_with_module_ns_typed;
    use zz_checker_core::CheckerConfig;
    use zz_diag_core::{LevelSet, LintGroup, LintLevel};

    let src = r#"
@lint(allow = unused)
struct Point { x: int, y: int }
func main() -> int {
    p = Point { x: 1, y: 2 }
    return p.x
}
"#;
    let parsed = zz_frontend::parse(src);
    assert!(
        parsed.errors.is_empty(),
        "parse errors: {:?}",
        parsed.errors
    );
    let mut levels = LevelSet::default();
    levels.set(LintGroup::Unused, LintLevel::Warn);
    let config = CheckerConfig {
        warn_dead_suppression: true,
        needs_span_types: false,
    };
    let (r, _) = check_program_with_module_ns_typed(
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
        config,
    );
    let has_z0083 = r.errors.iter().any(|e| e.code == Some(ErrorCode(83)));
    assert!(
        !has_z0083,
        "Z0083 should NOT fire when @lint(allow = unused) suppresses an unused field, got: {r:?}"
    );
}

/// Z0083 fires when @lint(allow = unused) on a function that IS called,
/// because the function IS used, so @lint(allow = unused) suppresses nothing.
#[test]
fn dead_suppression_struct_fires_z0083() {
    use zz_checker::check_program_with_module_ns_typed;
    use zz_checker_core::CheckerConfig;
    use zz_diag_core::{LevelSet, LintGroup, LintLevel};

    let src = r#"
@lint(allow = unused)
func used_func() -> int { return 42 }
func main() -> int {
    return used_func()
}
"#;
    let parsed = zz_frontend::parse(src);
    assert!(
        parsed.errors.is_empty(),
        "parse errors: {:?}",
        parsed.errors
    );
    let mut levels = LevelSet::default();
    levels.set(LintGroup::Unused, LintLevel::Warn);
    let config = CheckerConfig {
        warn_dead_suppression: true,
        needs_span_types: false,
    };
    let (r, _) = check_program_with_module_ns_typed(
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
        config,
    );
    // used_func is called, so used_func_names contains "used_func".
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused function `used_func`")),
        "used_func is called, should not warn, got: {r:?}"
    );
    // Z0083 SHOULD fire because @lint(allow = unused) suppresses nothing.
    let has_z0083 = r.errors.iter().any(|e| e.code == Some(ErrorCode(83)));
    assert!(
        has_z0083,
        "Z0083 should fire when @lint(allow = unused) suppresses nothing, got: {r:?}"
    );
}

#[test]
fn lint_scope_does_not_leak_to_next_declaration() {
    let src = r#"
@lint(allow = unused)
struct Point { x: int, y: int }
func f(p: Point) -> int { return p.x }
func main() -> int {
    return 0
}
struct Unused { x: int }
"#;
    let r = check_src(src);
    // Point is used as a parameter type, so used_struct_names contains "Point".
    assert!(
        !r.errors
            .iter()
            .any(|e| e.message.contains("unused struct Point")),
        "Point is used as a parameter type, should not warn, got: {r:?}"
    );
    // Unused is NOT decorated, so it SHOULD warn.
    assert!(
        r.errors
            .iter()
            .any(|e| e.message.contains("unused struct `Unused`")),
        "Unused struct should warn (no @lint on it), got: {r:?}"
    );
}
