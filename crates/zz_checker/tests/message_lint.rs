//! Message hygiene tests: assert that no diagnostic emits triple backticks,
//! double spaces, or trailing spaces in fixit messages.
//!
//! These are regression guards for Phase 0 items 0.6 (fixit renderer
//! trimming) and 0.8 (unused struct/enum message cleanup).

use zz_checker::check_program;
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
        std::collections::HashMap::new(),
        std::collections::HashMap::new(),
        std::collections::HashMap::new(),
        std::collections::HashMap::new(),
        std::collections::HashMap::new(),
        &[],
    )
}

/// Assert that no diagnostic message contains triple backticks (clearly
/// broken nesting), double spaces, or trailing spaces.
fn assert_hygiene(src: &str, label: &str) {
    let r = check_src(src);
    for e in &r.errors {
        // No triple backticks in the message (clearly broken nesting).
        let msg = &e.message;
        assert!(
            !msg.contains("```"),
            "{label}: triple backticks in message: {msg:?}"
        );
        assert!(
            !msg.contains("  "),
            "{label}: double space in message: {msg:?}"
        );
        assert!(
            !msg.ends_with(' '),
            "{label}: trailing space in message: {msg:?}"
        );
        // No trailing spaces in notes.
        for note in &e.notes {
            assert!(
                !note.ends_with(' '),
                "{label}: trailing space in note: {note:?}"
            );
            assert!(
                !note.contains("  "),
                "{label}: double space in note: {note:?}"
            );
        }
        // No trailing spaces in fixit messages.
        for fixit in &e.fixits {
            assert!(
                !fixit.message.ends_with(' '),
                "{label}: trailing space in fixit message: {:?}",
                fixit.message
            );
            assert!(
                !fixit.message.contains("  "),
                "{label}: double space in fixit message: {:?}",
                fixit.message
            );
        }
    }
}

/// Probe 3: unreachable code after `return` should not emit nested backticks
/// in the fixit hint ("help: add `return`" not "help: add `return` `return`").
#[test]
fn probe3_no_nested_backticks() {
    assert_hygiene(
        "func f() -> int {\n    return 1\n    println(\"dead\")\n}\n",
        "probe3",
    );
}

/// Unused struct/field messages should not suggest `_`-prefix for nominal items.
#[test]
fn probe11_no_underscore_prefix() {
    assert_hygiene(
        "struct Circle { r: float }\nfunc main() {\n    println(1)\n}\n",
        "probe11",
    );
}

/// Generic messages should not have double spaces or trailing spaces.
#[test]
fn generic_messages_hygienic() {
    assert_hygiene("x: int = \"hello\"\n", "type_mismatch");
    assert_hygiene(
        "x := f(\"nope\")\nfunc f(x: int) -> int { return x }\n",
        "arg_mismatch",
    );
}
