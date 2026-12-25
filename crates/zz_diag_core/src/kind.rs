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
        /// Optional free-form message override. When `Some`, `message()` returns
        /// it verbatim so emission sites with custom messages (e.g. discarded
        // tails, range-bound mismatches) keep byte-identical snapshot output.
        custom_message: Option<String>,
    },
    UndefinedVar {
        name: String,
        span: Span,
        custom_message: Option<String>,
    },
    UnknownField {
        field: String,
        on_type: String,
        span: Span,
        custom_message: Option<String>,
    },
    UnknownMethod {
        method: String,
        on_type: String,
        span: Span,
        custom_message: Option<String>,
    },
    UnknownFunction {
        name: String,
        span: Span,
        custom_message: Option<String>,
    },
    CallArity {
        expected: usize,
        found: usize,
        span: Span,
        custom_message: Option<String>,
    },
    UnknownStruct {
        name: String,
        span: Span,
        custom_message: Option<String>,
    },
    UnknownVariant {
        variant: String,
        on_enum: String,
        span: Span,
        custom_message: Option<String>,
    },
    BoundViolation {
        ty: String,
        bound: String,
        span: Span,
        custom_message: Option<String>,
    },
    MissingReturn {
        ret_ty: String,
        span: Span,
        custom_message: Option<String>,
    },
    UnreachableCode {
        span: Span,
        custom_message: Option<String>,
    },
    NonExhaustiveMatch {
        scrutinee_ty: String,
        span: Span,
        custom_message: Option<String>,
    },
    RedundantArm {
        span: Span,
        custom_message: Option<String>,
    },
    UnusedVar {
        name: String,
        span: Span,
        custom_message: Option<String>,
    },
    UnusedImport {
        path: String,
        span: Span,
        custom_message: Option<String>,
    },
    UnusedFunc {
        name: String,
        span: Span,
        custom_message: Option<String>,
    },
    UnusedStruct {
        name: String,
        span: Span,
        custom_message: Option<String>,
    },
    UnusedField {
        struct_name: String,
        field: String,
        span: Span,
        custom_message: Option<String>,
    },
    UnusedVariant {
        enum_name: String,
        variant: String,
        span: Span,
        custom_message: Option<String>,
    },
    UnusedAlias {
        name: String,
        span: Span,
        custom_message: Option<String>,
    },
    ModuleNotFound {
        path: String,
        span: Span,
        custom_message: Option<String>,
    },
    CircularImport {
        path: String,
        span: Span,
        custom_message: Option<String>,
    },
    // --- codes 3, 7, 8, 9, 11 ------------------------------------------------
    GenericBoundViolation {
        ty: String,
        bound: String,
        span: Span,
        custom_message: Option<String>,
    },
    UseBeforeInit {
        name: String,
        span: Span,
        custom_message: Option<String>,
    },
    IndexOutOfBounds {
        span: Span,
        custom_message: Option<String>,
    },
    DivisionByZero {
        span: Span,
        custom_message: Option<String>,
    },
    IndexOnIncompatibleType {
        ty: String,
        span: Span,
        custom_message: Option<String>,
    },
    // --- codes 14–19 ----------------------------------------------------------
    ControlFlowOutsideContext {
        keyword: String,
        span: Span,
        custom_message: Option<String>,
    },
    ExpectedBoolean {
        found: String,
        span: Span,
        custom_message: Option<String>,
    },
    HttpRequestNoField {
        name: String,
        span: Span,
        custom_message: Option<String>,
    },
    CannotAssignToImmutable {
        name: String,
        span: Span,
        custom_message: Option<String>,
    },
    CannotAssignToFieldOfNonStruct {
        field: String,
        ty: String,
        span: Span,
        custom_message: Option<String>,
    },
    UnknownParameter {
        name: String,
        span: Span,
        custom_message: Option<String>,
    },
    // --- codes 22–28 ----------------------------------------------------------
    PatternArgumentError {
        variant: String,
        span: Span,
        custom_message: Option<String>,
    },
    LinkDirectiveError {
        span: Span,
        custom_message: Option<String>,
    },
    QuestionMarkOnNonResult {
        ty: String,
        span: Span,
        custom_message: Option<String>,
    },
    DuplicateDefinition {
        name: String,
        span: Span,
        custom_message: Option<String>,
    },
    GenericParameterBoundViolation {
        ty: String,
        bound: String,
        span: Span,
        custom_message: Option<String>,
    },
    EnumInitError {
        name: String,
        span: Span,
        custom_message: Option<String>,
    },
    TypeInferenceFailed {
        name: String,
        span: Span,
        custom_message: Option<String>,
    },
    // --- codes 29–36 ----------------------------------------------------------
    DeprecatedTraitBound {
        trait_name: String,
        span: Span,
        custom_message: Option<String>,
    },
    NoSuchMemberOnNamespace {
        name: String,
        span: Span,
        custom_message: Option<String>,
    },
    DeprecatedApiUsage {
        name: String,
        span: Span,
        custom_message: Option<String>,
    },
    FieldAccessOnNonStruct {
        field: String,
        ty: String,
        span: Span,
        custom_message: Option<String>,
    },
    CannotSliceValue {
        ty: String,
        span: Span,
        custom_message: Option<String>,
    },
    CannotIterateValue {
        ty: String,
        span: Span,
        custom_message: Option<String>,
    },
    CannotCompareDifferentTypes {
        left: String,
        right: String,
        span: Span,
        custom_message: Option<String>,
    },
    InvalidOperandForUnaryOperator {
        op: String,
        ty: String,
        span: Span,
        custom_message: Option<String>,
    },
    // --- code 41 --------------------------------------------------------------
    UnusedConst {
        name: String,
        span: Span,
        custom_message: Option<String>,
    },
    // --- codes 48–59 ----------------------------------------------------------
    AmbiguousImport {
        name: String,
        span: Span,
        custom_message: Option<String>,
    },
    LifetimeOrBorrowError {
        span: Span,
        custom_message: Option<String>,
    },
    StateUsedOutsideModuleLevel {
        span: Span,
        custom_message: Option<String>,
    },
    StateHoldsClosureFunctionType {
        span: Span,
        custom_message: Option<String>,
    },
    ReadOfStateBeforeInit {
        name: String,
        span: Span,
        custom_message: Option<String>,
    },
    NonWhitelistedNativeInAutoAtomic {
        name: String,
        span: Span,
        custom_message: Option<String>,
    },
    BlockingCallInsideAtomic {
        name: String,
        span: Span,
        custom_message: Option<String>,
    },
    CheckThenActOnState {
        name: String,
        span: Span,
        custom_message: Option<String>,
    },
    PlainGlobalReachableFromTask {
        name: String,
        span: Span,
        custom_message: Option<String>,
    },
    YieldBlockWhileAtomicDepth {
        name: String,
        span: Span,
        custom_message: Option<String>,
    },
    StateReadsSeparatedByCall {
        span: Span,
        custom_message: Option<String>,
    },
    ShadowDeclaration {
        name: String,
        span: Span,
        custom_message: Option<String>,
    },
    // --- codes 60–69 ----------------------------------------------------------
    CannotCallNonCallable {
        ty: String,
        span: Span,
        custom_message: Option<String>,
    },
    DiscardedNonUnitValue {
        span: Span,
        custom_message: Option<String>,
    },
    MatchGuardNotNativeEvaluatable {
        span: Span,
        custom_message: Option<String>,
    },
    PatternDoesNotMatchScrutinee {
        pattern: String,
        ty: String,
        span: Span,
        custom_message: Option<String>,
    },
    CannotPrintFunctionValue {
        span: Span,
        custom_message: Option<String>,
    },
    CannotUseQuestionMarkHere {
        span: Span,
        custom_message: Option<String>,
    },
    MethodTakesNoArguments {
        method: String,
        span: Span,
        custom_message: Option<String>,
    },
    EnumVariantHoldsAValue {
        variant: String,
        span: Span,
        custom_message: Option<String>,
    },
    EnumVariantArgumentCount {
        variant: String,
        expected: usize,
        found: usize,
        span: Span,
        custom_message: Option<String>,
    },
    NestedFunctionNotSupported {
        span: Span,
        custom_message: Option<String>,
    },
    // --- codes 71–78 ----------------------------------------------------------
    InferenceHintFromUsage {
        name: String,
        suggested: String,
        span: Span,
        custom_message: Option<String>,
    },
    PrimitiveCastSuggestion {
        from: String,
        to: String,
        span: Span,
        custom_message: Option<String>,
    },
    MissingImport {
        name: String,
        module: String,
        span: Span,
        custom_message: Option<String>,
    },
    MethodShadowingFreeFunction {
        method: String,
        span: Span,
        custom_message: Option<String>,
    },
    AmbiguousTraitMethod {
        method: String,
        span: Span,
        custom_message: Option<String>,
    },
    DiscardedNonUnitFunctionTail {
        span: Span,
        custom_message: Option<String>,
    },
    DeferredGenericBoundNotSatisfied {
        bound: String,
        span: Span,
        custom_message: Option<String>,
    },
    HeterogeneousLiteralElementTypes {
        span: Span,
        element_types: Vec<String>,
        custom_message: Option<String>,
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
                custom_message: None,
            },
            DiagKind::UndefinedVar {
                name: "foo".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::UnknownField {
                field: "z".into(),
                on_type: "P".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::UnknownMethod {
                method: "lenght".into(),
                on_type: "[int]".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::UnknownFunction {
                name: "dont_exist".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::CallArity {
                expected: 2,
                found: 1,
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::UnknownStruct {
                name: "Nope".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::UnknownVariant {
                variant: ".nope".into(),
                on_enum: "Opt".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::BoundViolation {
                ty: "Circle".into(),
                bound: "Draw".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::MissingReturn {
                ret_ty: "int".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::UnreachableCode {
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::NonExhaustiveMatch {
                scrutinee_ty: "Option<int>".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::RedundantArm {
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::UnusedVar {
                name: "x".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::UnusedImport {
                path: "std.math".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::UnusedFunc {
                name: "unused".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::UnusedStruct {
                name: "Circle".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::UnusedField {
                struct_name: "Point".into(),
                field: "y".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::UnusedVariant {
                enum_name: "E".into(),
                variant: "B".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::UnusedAlias {
                name: "Id".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::ModuleNotFound {
                path: "std.nope".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::CircularImport {
                path: "a".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            // codes 3, 7, 8, 9, 11
            DiagKind::GenericBoundViolation {
                ty: "String".into(),
                bound: "Num".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::UseBeforeInit {
                name: "x".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::IndexOutOfBounds {
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::DivisionByZero {
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::IndexOnIncompatibleType {
                ty: "str".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            // codes 14–19
            DiagKind::ControlFlowOutsideContext {
                keyword: "break".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::ExpectedBoolean {
                found: "int".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::HttpRequestNoField {
                name: "method".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::CannotAssignToImmutable {
                name: "x".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::CannotAssignToFieldOfNonStruct {
                field: "x".into(),
                ty: "int".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::UnknownParameter {
                name: "y".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            // codes 22–28
            DiagKind::PatternArgumentError {
                variant: ".some".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::LinkDirectiveError {
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::QuestionMarkOnNonResult {
                ty: "int".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::DuplicateDefinition {
                name: "f".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::GenericParameterBoundViolation {
                ty: "String".into(),
                bound: "Num".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::EnumInitError {
                name: "Point".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::TypeInferenceFailed {
                name: "x".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            // codes 29–36
            DiagKind::DeprecatedTraitBound {
                trait_name: "DeprecatedTrait".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::FieldAccessOnNonStruct {
                field: "y".into(),
                ty: "int".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::CannotSliceValue {
                ty: "int".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::CannotIterateValue {
                ty: "int".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::CannotCompareDifferentTypes {
                left: "int".into(),
                right: "float".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::InvalidOperandForUnaryOperator {
                op: "-".into(),
                ty: "str".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            // code 41
            DiagKind::UnusedConst {
                name: "MAX".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            // codes 48–59
            DiagKind::AmbiguousImport {
                name: "sin".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::LifetimeOrBorrowError {
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::StateUsedOutsideModuleLevel {
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::StateHoldsClosureFunctionType {
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::ReadOfStateBeforeInit {
                name: "x".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::NonWhitelistedNativeInAutoAtomic {
                name: "foo".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::BlockingCallInsideAtomic {
                name: "ch.recv()".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::CheckThenActOnState {
                name: "n".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::PlainGlobalReachableFromTask {
                name: "n".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::YieldBlockWhileAtomicDepth {
                name: "sleep_ms".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::StateReadsSeparatedByCall {
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::ShadowDeclaration {
                name: "x".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            // codes 60–69
            DiagKind::CannotCallNonCallable {
                ty: "int".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::DiscardedNonUnitValue {
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::MatchGuardNotNativeEvaluatable {
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::PatternDoesNotMatchScrutinee {
                pattern: ".ok(v)".into(),
                ty: "Option<int>".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::CannotPrintFunctionValue {
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::CannotUseQuestionMarkHere {
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::MethodTakesNoArguments {
                method: "length".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::EnumVariantHoldsAValue {
                variant: "IntLit".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::EnumVariantArgumentCount {
                variant: "Point".into(),
                expected: 2,
                found: 3,
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::NestedFunctionNotSupported {
                span: Span::new(0, 3),
                custom_message: None,
            },
            // codes 71–78
            DiagKind::InferenceHintFromUsage {
                name: "n".into(),
                suggested: "int".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::PrimitiveCastSuggestion {
                from: "str".into(),
                to: "int".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::MissingImport {
                name: "sin".into(),
                module: "std.math".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::MethodShadowingFreeFunction {
                method: "to_upper".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::AmbiguousTraitMethod {
                method: "draw".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::DiscardedNonUnitFunctionTail {
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::DeferredGenericBoundNotSatisfied {
                bound: "Draw".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::HeterogeneousLiteralElementTypes {
                span: Span::new(0, 3),
                element_types: vec!["int".into(), "str".into()],
                custom_message: None,
            },
            DiagKind::NoSuchMemberOnNamespace {
                name: "nonexistent".into(),
                span: Span::new(0, 3),
                custom_message: None,
            },
            DiagKind::DeprecatedApiUsage {
                name: "old_api".into(),
                span: Span::new(0, 3),
                custom_message: None,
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
            DiagKind::UnusedStruct { .. } => ErrorCode(79),
            DiagKind::UnusedField { .. } => ErrorCode(42),
            DiagKind::UnusedVariant { .. } => ErrorCode(43),
            DiagKind::UnusedAlias { .. } => ErrorCode(44),
            DiagKind::ModuleNotFound { .. } => ErrorCode(45),
            DiagKind::CircularImport { .. } => ErrorCode(46),
            // codes 3, 7, 8, 9, 11
            DiagKind::GenericBoundViolation { .. } => ErrorCode(3),
            DiagKind::UseBeforeInit { .. } => ErrorCode(7),
            DiagKind::IndexOutOfBounds { .. } => ErrorCode(8),
            DiagKind::DivisionByZero { .. } => ErrorCode(9),
            DiagKind::IndexOnIncompatibleType { .. } => ErrorCode(11),
            // codes 14–19
            DiagKind::ControlFlowOutsideContext { .. } => ErrorCode(14),
            DiagKind::ExpectedBoolean { .. } => ErrorCode(15),
            DiagKind::HttpRequestNoField { .. } => ErrorCode(16),
            DiagKind::CannotAssignToImmutable { .. } => ErrorCode(17),
            DiagKind::CannotAssignToFieldOfNonStruct { .. } => ErrorCode(18),
            DiagKind::UnknownParameter { .. } => ErrorCode(19),
            // codes 22–28
            DiagKind::PatternArgumentError { .. } => ErrorCode(22),
            DiagKind::LinkDirectiveError { .. } => ErrorCode(23),
            DiagKind::QuestionMarkOnNonResult { .. } => ErrorCode(24),
            DiagKind::DuplicateDefinition { .. } => ErrorCode(25),
            DiagKind::GenericParameterBoundViolation { .. } => ErrorCode(26),
            DiagKind::EnumInitError { .. } => ErrorCode(27),
            DiagKind::TypeInferenceFailed { .. } => ErrorCode(28),
            // codes 29–36
            DiagKind::DeprecatedTraitBound { .. } => ErrorCode(29),
            DiagKind::NoSuchMemberOnNamespace { .. } => ErrorCode(30),
            DiagKind::DeprecatedApiUsage { .. } => ErrorCode(31),
            DiagKind::FieldAccessOnNonStruct { .. } => ErrorCode(32),
            DiagKind::CannotSliceValue { .. } => ErrorCode(33),
            DiagKind::CannotIterateValue { .. } => ErrorCode(34),
            DiagKind::CannotCompareDifferentTypes { .. } => ErrorCode(35),
            DiagKind::InvalidOperandForUnaryOperator { .. } => ErrorCode(36),
            // code 41
            DiagKind::UnusedConst { .. } => ErrorCode(41),
            // codes 48–59
            DiagKind::AmbiguousImport { .. } => ErrorCode(48),
            DiagKind::LifetimeOrBorrowError { .. } => ErrorCode(49),
            DiagKind::StateUsedOutsideModuleLevel { .. } => ErrorCode(50),
            DiagKind::StateHoldsClosureFunctionType { .. } => ErrorCode(51),
            DiagKind::ReadOfStateBeforeInit { .. } => ErrorCode(52),
            DiagKind::NonWhitelistedNativeInAutoAtomic { .. } => ErrorCode(53),
            DiagKind::BlockingCallInsideAtomic { .. } => ErrorCode(54),
            DiagKind::CheckThenActOnState { .. } => ErrorCode(55),
            DiagKind::PlainGlobalReachableFromTask { .. } => ErrorCode(56),
            DiagKind::YieldBlockWhileAtomicDepth { .. } => ErrorCode(57),
            DiagKind::StateReadsSeparatedByCall { .. } => ErrorCode(58),
            DiagKind::ShadowDeclaration { .. } => ErrorCode(59),
            // codes 60–69
            DiagKind::CannotCallNonCallable { .. } => ErrorCode(60),
            DiagKind::DiscardedNonUnitValue { .. } => ErrorCode(61),
            DiagKind::MatchGuardNotNativeEvaluatable { .. } => ErrorCode(62),
            DiagKind::PatternDoesNotMatchScrutinee { .. } => ErrorCode(63),
            DiagKind::CannotPrintFunctionValue { .. } => ErrorCode(64),
            DiagKind::CannotUseQuestionMarkHere { .. } => ErrorCode(65),
            DiagKind::MethodTakesNoArguments { .. } => ErrorCode(66),
            DiagKind::EnumVariantHoldsAValue { .. } => ErrorCode(67),
            DiagKind::EnumVariantArgumentCount { .. } => ErrorCode(68),
            DiagKind::NestedFunctionNotSupported { .. } => ErrorCode(69),
            // codes 71–78
            DiagKind::InferenceHintFromUsage { .. } => ErrorCode(71),
            DiagKind::PrimitiveCastSuggestion { .. } => ErrorCode(72),
            DiagKind::MissingImport { .. } => ErrorCode(73),
            DiagKind::MethodShadowingFreeFunction { .. } => ErrorCode(74),
            DiagKind::AmbiguousTraitMethod { .. } => ErrorCode(75),
            DiagKind::DiscardedNonUnitFunctionTail { .. } => ErrorCode(76),
            DiagKind::DeferredGenericBoundNotSatisfied { .. } => ErrorCode(77),
            DiagKind::HeterogeneousLiteralElementTypes { .. } => ErrorCode(78),
        }
    }

    /// Human-readable message built from the structured fields.
    pub fn message(&self) -> String {
        match self {
            DiagKind::TypeMismatch {
                expected,
                found,
                context,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                match context {
                    Some(c) => format!("expected `{expected}` for `{c}`, found `{found}`"),
                    None => format!("expected `{expected}`, found `{found}`"),
                }
            }
            DiagKind::UndefinedVar {
                name,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("undefined variable `{name}`")
            }
            DiagKind::UnknownField {
                field,
                on_type,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("has no field `{field}` on `{on_type}`")
            }
            DiagKind::UnknownMethod {
                method,
                on_type,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("no method `{method}` on `{on_type}`")
            }
            DiagKind::UnknownFunction {
                name,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("unknown function `{name}`")
            }
            DiagKind::CallArity {
                expected,
                found,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("expected {expected} arguments, found {found}")
            }
            DiagKind::UnknownStruct { name, .. } => format!("unknown struct `{name}`"),
            DiagKind::UnknownVariant {
                variant,
                on_enum,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("unknown variant `{variant}` on enum `{on_enum}`")
            }
            DiagKind::BoundViolation { ty, bound, .. } => {
                format!("type `{ty}` does not satisfy bound `{bound}`")
            }
            DiagKind::MissingReturn {
                ret_ty,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("body can fall through; expected `return` of type `{ret_ty}`")
            }
            DiagKind::UnreachableCode { custom_message, .. } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                "unreachable code".into()
            }
            DiagKind::NonExhaustiveMatch {
                scrutinee_ty,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("non-exhaustive match: not all `{scrutinee_ty}` values are covered")
            }
            DiagKind::RedundantArm { custom_message, .. } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                "unreachable pattern: this arm can never be reached".into()
            }
            DiagKind::UnusedVar {
                name,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("unused variable `{name}`")
            }
            DiagKind::UnusedImport { path, .. } => format!("unused import `{path}`"),
            DiagKind::UnusedFunc { name, .. } => format!("unused function `{name}`"),
            DiagKind::UnusedStruct {
                name,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("unused struct `{name}`")
            }
            DiagKind::UnusedField {
                struct_name,
                field,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("unused struct field `{struct_name}.{field}`")
            }
            DiagKind::UnusedVariant {
                enum_name, variant, ..
            } => format!("unused enum variant `{enum_name}::{variant}`"),
            DiagKind::UnusedAlias {
                name,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("unused type alias `{name}`")
            }
            DiagKind::ModuleNotFound { path, .. } => format!("module not found `{path}`"),
            DiagKind::CircularImport { path, .. } => format!("circular import involving `{path}`"),
            // codes 3, 7, 8, 9, 11
            DiagKind::GenericBoundViolation {
                ty,
                bound,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("type argument `{ty}` does not satisfy bound `{bound}`")
            }
            DiagKind::UseBeforeInit {
                name,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("use of `{name}` before initialization")
            }
            DiagKind::IndexOutOfBounds { custom_message, .. } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                "index out of bounds".into()
            }
            DiagKind::DivisionByZero { custom_message, .. } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                "division by zero".into()
            }
            DiagKind::IndexOnIncompatibleType {
                ty, custom_message, ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("cannot index a value of type `{ty}`")
            }
            // codes 14–19
            DiagKind::ControlFlowOutsideContext {
                keyword,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("`{keyword}` outside of context")
            }
            DiagKind::ExpectedBoolean {
                found,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("expected boolean, found `{found}`")
            }
            DiagKind::HttpRequestNoField {
                name,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("http.request has no field `{name}`")
            }
            DiagKind::CannotAssignToImmutable { name, .. } => {
                format!("cannot assign to immutable variable `{name}`")
            }
            DiagKind::CannotAssignToFieldOfNonStruct {
                field,
                ty,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("cannot access field `{field}` on a value of type `{ty}`")
            }
            DiagKind::UnknownParameter {
                name,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("unknown parameter `{name}`")
            }
            // codes 22–28
            DiagKind::PatternArgumentError {
                variant,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("pattern `{variant}` takes a wrong number of arguments")
            }
            DiagKind::LinkDirectiveError { custom_message, .. } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                "link directive requires a non-empty library name".into()
            }
            DiagKind::QuestionMarkOnNonResult {
                ty, custom_message, ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("cannot use `?` on non-`Result`/`Option` type `{ty}`")
            }
            DiagKind::DuplicateDefinition {
                name,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("duplicate definition of `{name}`")
            }
            DiagKind::GenericParameterBoundViolation {
                ty,
                bound,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("generic parameter `{ty}` does not satisfy bound `{bound}`")
            }
            DiagKind::EnumInitError {
                name,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("enum or struct initialization error for `{name}`")
            }
            DiagKind::TypeInferenceFailed {
                name,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("type inference failed for `{name}`")
            }
            // codes 29–36
            DiagKind::DeprecatedTraitBound { trait_name, .. } => {
                format!("deprecated trait bound `{trait_name}`")
            }
            DiagKind::NoSuchMemberOnNamespace {
                name,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("no such member `{name}` on namespace")
            }
            DiagKind::DeprecatedApiUsage {
                name,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("deprecated API usage: `{name}`")
            }
            DiagKind::FieldAccessOnNonStruct { field, ty, .. } => {
                format!("field access `{field}` on non-struct value of type `{ty}`")
            }
            DiagKind::CannotSliceValue {
                ty, custom_message, ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("cannot slice a value of type `{ty}`")
            }
            DiagKind::CannotIterateValue {
                ty, custom_message, ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("cannot iterate a value of type `{ty}`")
            }
            DiagKind::CannotCompareDifferentTypes {
                left,
                right,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("cannot compare values of different types: `{left}` and `{right}`")
            }
            DiagKind::InvalidOperandForUnaryOperator {
                op,
                ty,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("invalid operand for unary operator `{op}` on type `{ty}`")
            }
            // code 41
            DiagKind::UnusedConst {
                name,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("unused const `{name}`")
            }
            // codes 48–59
            DiagKind::AmbiguousImport {
                name,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("ambiguous import: name `{name}` conflicts with another binding")
            }
            DiagKind::LifetimeOrBorrowError { custom_message, .. } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                "lifetime or borrow error: reference outlives borrowed value".into()
            }
            DiagKind::StateUsedOutsideModuleLevel { custom_message, .. } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                "`state` used outside module level".into()
            }
            DiagKind::StateHoldsClosureFunctionType { custom_message, .. } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                "`state` holds closure or function type".into()
            }
            DiagKind::ReadOfStateBeforeInit {
                name,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("read of `state` `{name}` before init")
            }
            DiagKind::NonWhitelistedNativeInAutoAtomic {
                name,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("non-whitelisted native or user call `{name}` in auto-atomic statement")
            }
            DiagKind::BlockingCallInsideAtomic {
                name,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("blocking call `{name}` inside `atomic {{ }}`")
            }
            DiagKind::CheckThenActOnState {
                name,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("check-then-act on `state` `{name}` outside `atomic {{ }}`")
            }
            DiagKind::PlainGlobalReachableFromTask {
                name,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("plain global `{name}` reachable from a task")
            }
            DiagKind::YieldBlockWhileAtomicDepth {
                name,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("yield/block `{name}` while atomic depth > 0")
            }
            DiagKind::StateReadsSeparatedByCall { custom_message, .. } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                "state reads in one statement separated by a call".into()
            }
            DiagKind::ShadowDeclaration {
                name,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("shadow declaration of `{name}`")
            }
            // codes 60–69
            DiagKind::CannotCallNonCallable {
                ty, custom_message, ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("cannot call a non-callable value of type `{ty}`")
            }
            DiagKind::DiscardedNonUnitValue { custom_message, .. } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                "discarded non-unit value".into()
            }
            DiagKind::MatchGuardNotNativeEvaluatable { custom_message, .. } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                "match guard not native-evaluable".into()
            }
            DiagKind::PatternDoesNotMatchScrutinee {
                pattern,
                ty,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("pattern `{pattern}` does not match scrutinee type `{ty}`")
            }
            DiagKind::CannotPrintFunctionValue { custom_message, .. } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                "cannot print a function value".into()
            }
            DiagKind::CannotUseQuestionMarkHere { custom_message, .. } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                "cannot use `?` / `try` here".into()
            }
            DiagKind::MethodTakesNoArguments {
                method,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("method `{method}` takes no arguments")
            }
            DiagKind::EnumVariantHoldsAValue {
                variant,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("enum variant `{variant}` holds a value")
            }
            DiagKind::EnumVariantArgumentCount {
                variant,
                expected,
                found,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!(
                    "enum variant `{variant}` argument count: expected {expected}, found {found}"
                )
            }
            DiagKind::NestedFunctionNotSupported { custom_message, .. } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                "nested function not supported".into()
            }
            // codes 71–78
            DiagKind::InferenceHintFromUsage {
                name,
                suggested,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("inference hint for `{name}`: use `{suggested}`")
            }
            DiagKind::PrimitiveCastSuggestion {
                from,
                to,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("primitive cast suggestion: cast `{from}` to `{to}`")
            }
            DiagKind::MissingImport {
                name,
                module,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("missing import: `{name}` is exported by `{module}`")
            }
            DiagKind::MethodShadowingFreeFunction {
                method,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("method `{method}` shadows free function")
            }
            DiagKind::AmbiguousTraitMethod {
                method,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("ambiguous trait method `{method}`")
            }
            DiagKind::DiscardedNonUnitFunctionTail { custom_message, .. } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                "discarded non-unit function tail".into()
            }
            DiagKind::DeferredGenericBoundNotSatisfied {
                bound,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!("deferred generic bound not satisfied: `{bound}`")
            }
            DiagKind::HeterogeneousLiteralElementTypes {
                element_types,
                custom_message,
                ..
            } => {
                if let Some(msg) = custom_message {
                    return msg.clone();
                }
                format!(
                    "heterogeneous literal element types: {}",
                    element_types.join(" and ")
                )
            }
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
            | DiagKind::UnusedAlias { .. }
            | DiagKind::UnusedConst { .. }
            | DiagKind::DiscardedNonUnitValue { .. }
            | DiagKind::RedundantArm { .. }
            | DiagKind::ShadowDeclaration { .. } => Severity::Warning,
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
            custom_message: None,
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
