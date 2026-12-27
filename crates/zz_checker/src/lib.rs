//! ZZ type checker (Phase 1).
//!
//! Unification-based inference for locals, explicit generics, pattern
//! matching with exhaustiveness, and spanned diagnostics for type errors.

pub mod checker;
pub use zz_types as type_;
pub use zz_unify as unify;

pub use checker::{
    canonical_std_name, check_program, check_program_typed, check_program_with_consts,
    check_program_with_module_ns, check_program_with_module_ns_typed, contains_std,
    is_std_module_head, lookup_std, meta_for, stdlib_meta, trait_type_key, AliasSig, CheckResult,
    CheckerConfig, ConvertImpl, EnumSig, FuncSig, Resolution, Resolutions, SpanKey, StdMeta,
    StructSig, TraitSig, SELF_TYPE_PARAM, STD_MODULES, TOP_SCOPE,
};
pub use zz_diag_core::LevelSet;
pub use zz_infer::subst as subst_type;
pub use zz_types::Type;
pub use zz_unify::{Unifier, UnifyError};
