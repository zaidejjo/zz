//! DiagKind structured-diagnostic tests (Phase 5, Task 1).
//!
//! Every diagnostic kind carries a catalog code, builds a non-empty message,
//! and converts to a RawDiag preserving code + spans.

use zz_diag_core::{error_code_lookup, DiagKind, ErrorCode, Span};

#[test]
fn every_kind_has_a_catalog_code() {
    for kind in DiagKind::all_variants() {
        let code = kind.code();
        assert!(
            error_code_lookup(code).is_some(),
            "kind {kind:?} code {code} missing from ALL_ERROR_CODES"
        );
        assert!(
            !kind.message().is_empty(),
            "kind {kind:?} has empty message"
        );
    }
}

#[test]
fn into_raw_preserves_code_and_spans() {
    let kind = DiagKind::TypeMismatch {
        expected: "int".into(),
        found: "str".into(),
        expected_span: Some(Span::new(0, 3)),
        found_span: Some(Span::new(5, 8)),
        context: None,
        custom_message: None,
    };
    let raw = kind.into_raw();
    assert_eq!(raw.code, Some(ErrorCode(2)));
    assert_eq!(raw.severity, zz_diag_core::Severity::Error);
    assert_eq!(raw.secondary.len(), 2);
    assert!(raw
        .secondary
        .iter()
        .any(|s| s.message.contains("expected `int`")));
    assert!(raw
        .secondary
        .iter()
        .any(|s| s.message.contains("found `str`")));
}
