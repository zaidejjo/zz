use zz_diag_core::{error_code_lookup, DiagKind, ErrorCode};

/// Codes used at emission sites that currently lack `DiagKind` variants.
/// Every one must have a catalog entry AND a variant.
const MISSING_CODES: &[u32] = &[
    3, 7, 8, 9, 11, 14, 15, 16, 17, 18, 19, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, 35,
    36, 41, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 58, 59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 69,
    71, 72, 73, 74, 75, 76, 77, 78,
];

#[test]
fn every_code_used_at_emission_site_has_a_diag_kind_variant() {
    for code in MISSING_CODES {
        let ec = ErrorCode(*code);
        assert!(
            error_code_lookup(ec).is_some(),
            "code {ec} missing from ALL_ERROR_CODES"
        );
        assert!(
            diag_kind_for_code(ec).is_some(),
            "code {ec} has no DiagKind variant"
        );
    }
}

#[test]
fn every_diag_kind_variant_has_catalog_entry() {
    for kind in DiagKind::all_variants() {
        assert!(
            error_code_lookup(kind.code()).is_some(),
            "kind {kind:?} code {} missing from ALL_ERROR_CODES",
            kind.code()
        );
    }
}

fn diag_kind_for_code(code: ErrorCode) -> Option<DiagKind> {
    DiagKind::all_variants()
        .into_iter()
        .find(|kind| kind.code() == code)
}
