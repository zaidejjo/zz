use zz_diag_core::{error_code_lookup, DiagKind};

/// Every `DiagKind` variant renders a non-empty message and carries a code
/// present in the error catalog — the render core shared by text (`message()`)
/// and JSON (`error_code_kind` → `kind`) output. Pins render parity so a
/// future change cannot silently drop a message or its code.
#[test]
fn every_diag_kind_renders_with_code() {
    for kind in DiagKind::all_variants() {
        let code = kind.code();
        let message = kind.message();
        assert!(
            !message.is_empty(),
            "kind {kind:?} renders an empty message"
        );
        assert!(
            error_code_lookup(code).is_some(),
            "kind {kind:?} code {code} missing from ALL_ERROR_CODES"
        );
    }
}
