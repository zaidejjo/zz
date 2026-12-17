//! `DiagKind`: the single source of truth for a diagnostic's *data*.
//!
//! Emission sites construct a `DiagKind` (structured fields, no hand-formed
//! message strings) and convert it to a `RawDiag` via [`DiagKind::into_raw`].
//! Every variant carries an `ErrorCode` present in `ALL_ERROR_CODES`, so a
//! test can assert 100% code coverage of emitted diagnostics.

use crate::{error_code_lookup, ErrorCode, Severity};
use zz_span_ast::Span;

use super::{FixIt, SecondaryLabel};

/// All diagnostic kinds, in the order their codes appear in `ALL_ERROR_CODES`.
///
/// When adding a variant, add a matching catalog entry next to its code in
/// `ALL_ERROR_CODES` and a match arm here for `code()`, `message()`,
/// `severity()`, `secondary()`, `notes()`, and `fixits()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiagKind {
    TypeMismatch {
        expected: String,
        found: String,
        context: Option<String>,
        expected_span: Option<Span>,
        found_span: Option<Span>,
    },
    UndefinedVar {
        name: String,
        span: Span,
    },
    UnknownField {
        field: String,
        on_type: String,
        span: Span,
    },
    UnknownMethod {
        method: String,
        on_type: String,
        span: Span,
    },
    UnknownFunction {
        name: String,
        span: Span,
    },
    CallArity {
        expected: usize,
        found: usize,
        span: Span,
    },
    UnknownStruct {
        name: String,
        span: Span,
    },
    UnknownVariant {
        variant: String,
        on_enum: String,
        span: Span,
    },
    BoundViolation {
        ty: String,
        bound: String,
        span: Span,
    },
    MissingReturn {
        ret_ty: String,
        span: Span,
    },
    UnreachableCode {
        span: Span,
    },
    NonExhaustiveMatch {
        scrutinee_ty: String,
        span: Span,
    },
    RedundantArm {
        span: Span,
    },
    UnusedVar {
        name: String,
        span: Span,
    },
    UnusedImport {
        path: String,
        span: Span,
    },
    UnusedFunc {
        name: String,
        span: Span,
    },
    UnusedStruct {
        name: String,
        span: Span,
    },
    UnusedField {
        struct_name: String,
        field: String,
        span: Span,
    },
    UnusedVariant {
        enum_name: String,
        variant: String,
        span: Span,
    },
    UnusedAlias {
        name: String,
        span: Span,
    },
    ModuleNotFound {
        path: String,
        span: Span,
    },
    CircularImport {
        path: String,
        span: Span,
    },
}

impl DiagKind {
    /// Every variant, in a stable order (used by coverage tests).
    pub fn all_variants() -> Vec<DiagKind> {
        vec![
            DiagKind::TypeMismatch {
                expected: "int".into(),
                found: "str".into(),
                context: None,
                expected_span: None,
                found_span: None,
            },
            DiagKind::UndefinedVar {
                name: "foo".into(),
                span: Span::new(0, 3),
            },
            DiagKind::UnknownField {
                field: "z".into(),
                on_type: "P".into(),
                span: Span::new(0, 3),
            },
            DiagKind::UnknownMethod {
                method: "lenght".into(),
                on_type: "[int]".into(),
                span: Span::new(0, 3),
            },
            DiagKind::UnknownFunction {
                name: "dont_exist".into(),
                span: Span::new(0, 3),
            },
            DiagKind::CallArity {
                expected: 2,
                found: 1,
                span: Span::new(0, 3),
            },
            DiagKind::UnknownStruct {
                name: "Nope".into(),
                span: Span::new(0, 3),
            },
            DiagKind::UnknownVariant {
                variant: ".nope".into(),
                on_enum: "Opt".into(),
                span: Span::new(0, 3),
            },
            DiagKind::BoundViolation {
                ty: "Circle".into(),
                bound: "Draw".into(),
                span: Span::new(0, 3),
            },
            DiagKind::MissingReturn {
                ret_ty: "int".into(),
                span: Span::new(0, 3),
            },
            DiagKind::UnreachableCode {
                span: Span::new(0, 3),
            },
            DiagKind::NonExhaustiveMatch {
                scrutinee_ty: "Option<int>".into(),
                span: Span::new(0, 3),
            },
            DiagKind::RedundantArm {
                span: Span::new(0, 3),
            },
            DiagKind::UnusedVar {
                name: "x".into(),
                span: Span::new(0, 3),
            },
            DiagKind::UnusedImport {
                path: "std.math".into(),
                span: Span::new(0, 3),
            },
            DiagKind::UnusedFunc {
                name: "unused".into(),
                span: Span::new(0, 3),
            },
            DiagKind::UnusedStruct {
                name: "Circle".into(),
                span: Span::new(0, 3),
            },
            DiagKind::UnusedField {
                struct_name: "Point".into(),
                field: "y".into(),
                span: Span::new(0, 3),
            },
            DiagKind::UnusedVariant {
                enum_name: "E".into(),
                variant: "B".into(),
                span: Span::new(0, 3),
            },
            DiagKind::UnusedAlias {
                name: "Id".into(),
                span: Span::new(0, 3),
            },
            DiagKind::ModuleNotFound {
                path: "std.nope".into(),
                span: Span::new(0, 3),
            },
            DiagKind::CircularImport {
                path: "a".into(),
                span: Span::new(0, 3),
            },
        ]
    }

    /// Stable error code for this kind; must exist in `ALL_ERROR_CODES`.
    pub fn code(&self) -> ErrorCode {
        match self {
            DiagKind::TypeMismatch { .. } => ErrorCode(2),
            DiagKind::UndefinedVar { .. } => ErrorCode(1),
            DiagKind::UnknownField { .. } => ErrorCode(10),
            DiagKind::UnknownMethod { .. } => ErrorCode(70),
            DiagKind::UnknownFunction { .. } => ErrorCode(20),
            DiagKind::CallArity { .. } => ErrorCode(21),
            DiagKind::UnknownStruct { .. } => ErrorCode(12),
            DiagKind::UnknownVariant { .. } => ErrorCode(13),
            DiagKind::BoundViolation { .. } => ErrorCode(47),
            DiagKind::MissingReturn { .. } => ErrorCode(6),
            DiagKind::UnreachableCode { .. } => ErrorCode(40),
            DiagKind::NonExhaustiveMatch { .. } => ErrorCode(4),
            DiagKind::RedundantArm { .. } => ErrorCode(5),
            DiagKind::UnusedVar { .. } => ErrorCode(37),
            DiagKind::UnusedImport { .. } => ErrorCode(38),
            DiagKind::UnusedFunc { .. } => ErrorCode(39),
            DiagKind::UnusedStruct { .. } => ErrorCode(42),
            DiagKind::UnusedField { .. } => ErrorCode(42),
            DiagKind::UnusedVariant { .. } => ErrorCode(43),
            DiagKind::UnusedAlias { .. } => ErrorCode(44),
            DiagKind::ModuleNotFound { .. } => ErrorCode(45),
            DiagKind::CircularImport { .. } => ErrorCode(46),
        }
    }

    /// Human-readable message built from the structured fields.
    pub fn message(&self) -> String {
        match self {
            DiagKind::TypeMismatch {
                expected,
                found,
                context,
                ..
            } => match context {
                Some(c) => format!("expected `{expected}` for `{c}`, found `{found}`"),
                None => format!("expected `{expected}`, found `{found}`"),
            },
            DiagKind::UndefinedVar { name, .. } => format!("undefined variable `{name}`"),
            DiagKind::UnknownField { field, on_type, .. } => {
                format!("has no field `{field}` on `{on_type}`")
            }
            DiagKind::UnknownMethod {
                method, on_type, ..
            } => {
                format!("no method `{method}` on `{on_type}`")
            }
            DiagKind::UnknownFunction { name, .. } => format!("unknown function `{name}`"),
            DiagKind::CallArity {
                expected, found, ..
            } => format!("expected {expected} arguments, found {found}"),
            DiagKind::UnknownStruct { name, .. } => format!("unknown struct `{name}`"),
            DiagKind::UnknownVariant {
                variant, on_enum, ..
            } => {
                format!("unknown variant `{variant}` on enum `{on_enum}`")
            }
            DiagKind::BoundViolation { ty, bound, .. } => {
                format!("type `{ty}` does not satisfy bound `{bound}`")
            }
            DiagKind::MissingReturn { ret_ty, .. } => {
                format!("body can fall through; expected `return` of type `{ret_ty}`")
            }
            DiagKind::UnreachableCode { .. } => "unreachable code".into(),
            DiagKind::NonExhaustiveMatch { scrutinee_ty, .. } => {
                format!("non-exhaustive match: not all `{scrutinee_ty}` values are covered")
            }
            DiagKind::RedundantArm { .. } => {
                "unreachable pattern: this arm can never be reached".into()
            }
            DiagKind::UnusedVar { name, .. } => format!("unused variable `{name}`"),
            DiagKind::UnusedImport { path, .. } => format!("unused import `{path}`"),
            DiagKind::UnusedFunc { name, .. } => format!("unused function `{name}`"),
            DiagKind::UnusedStruct { name, .. } => format!("unused struct `{name}`"),
            DiagKind::UnusedField {
                struct_name, field, ..
            } => format!("unused struct field `{struct_name}.{field}`"),
            DiagKind::UnusedVariant {
                enum_name, variant, ..
            } => {
                format!("unused enum variant `{enum_name}::{variant}`")
            }
            DiagKind::UnusedAlias { name, .. } => format!("unused type alias `{name}`"),
            DiagKind::ModuleNotFound { path, .. } => format!("module not found `{path}`"),
            DiagKind::CircularImport { path, .. } => format!("circular import involving `{path}`"),
        }
    }

    /// Default severity for this kind.
    pub fn severity(&self) -> Severity {
        match self {
            DiagKind::UnusedVar { .. }
            | DiagKind::UnusedImport { .. }
            | DiagKind::UnusedFunc { .. }
            | DiagKind::UnusedStruct { .. }
            | DiagKind::UnusedField { .. }
            | DiagKind::UnusedVariant { .. }
            | DiagKind::UnusedAlias { .. } => Severity::Warning,
            _ => Severity::Error,
        }
    }

    /// Secondary source labels attached when this kind is rendered.
    pub fn secondary(&self) -> Vec<SecondaryLabel> {
        match self {
            DiagKind::TypeMismatch {
                expected_span,
                found_span,
                expected,
                found,
                ..
            } => {
                let mut out = Vec::new();
                if let Some(span) = expected_span {
                    out.push(SecondaryLabel {
                        span: *span,
                        message: format!("expected `{expected}` here"),
                    });
                }
                if let Some(span) = found_span {
                    out.push(SecondaryLabel {
                        span: *span,
                        message: format!("found `{found}` here"),
                    });
                }
                out
            }
            _ => Vec::new(),
        }
    }

    /// Notes attached when this kind is rendered.
    pub fn notes(&self) -> Vec<String> {
        Vec::new()
    }

    /// FixIts attached when this kind is rendered.
    pub fn fixits(&self) -> Vec<FixIt> {
        Vec::new()
    }

    /// Convert this kind into a transport `RawDiag`, ready for rendering or
    /// JSON serialization.
    pub fn into_raw(self) -> crate::RawDiag {
        let code = self.code();
        let diag = crate::RawDiag {
            severity: self.severity(),
            code: Some(code),
            message: self.message(),
            span: None,
            notes: self.notes(),
            fixits: self.fixits(),
            secondary: self.secondary(),
        };
        debug_assert!(
            error_code_lookup(code).is_some(),
            "error code {code} is not in ALL_ERROR_CODES"
        );
        diag
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_variants_codes_are_in_catalog() {
        for kind in DiagKind::all_variants() {
            assert!(
                error_code_lookup(kind.code()).is_some(),
                "kind {kind:?} code {} missing",
                kind.code()
            );
        }
    }

    #[test]
    fn type_mismatch_message_and_secondary() {
        let kind = DiagKind::TypeMismatch {
            expected: "int".into(),
            found: "str".into(),
            context: Some("variable `v`".into()),
            expected_span: Some(Span::new(0, 3)),
            found_span: Some(Span::new(5, 8)),
        };
        assert_eq!(
            kind.message(),
            "expected `int` for `variable `v``, found `str`"
        );
        assert_eq!(kind.secondary().len(), 2);
        let raw = kind.into_raw();
        assert_eq!(raw.code, Some(ErrorCode(2)));
    }
}
