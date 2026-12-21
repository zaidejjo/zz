//! `std.uuid` natives (VM side).
//!
//! Thin adapters between [`Value`] and the shared implementation in
//! `zz_native_rt::uuid` (which also backs the AOT `zz_uuid_*` FFI).
//! UUIDs cross as canonical strings; no handles are involved.

use zz_runtime::{EvalError, Interp, Span, Value};

use crate::natives::expect_str;

/// `std.uuid.v4() -> str`.
///
/// Canonical implementation lives in `zz_native_rt::uuid::v4`, also backing
/// the AOT `zz_uuid_v4` FFI (single source of truth). The VM calls the safe
/// Rust API directly because str-returning FFI cannot reach the real C
/// runtime under `zz run` (only the weak aborting `cabi_fallback.c` stubs
/// are linked there). AOT binaries reach the symbol through
/// `native_impl` (`crates/zz_stdlib_meta/src/c_impl.rs`).
pub(crate) fn uuid_v4(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    Ok(Value::Str(zz_native_rt::uuid::v4().into()))
}

/// `std.uuid.v7() -> str`.
///
/// Canonical implementation lives in `zz_native_rt::uuid::v7`, also backing
/// the AOT `zz_uuid_v7` FFI (single source of truth). See [`uuid_v4`].
pub(crate) fn uuid_v7(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    Ok(Value::Str(zz_native_rt::uuid::v7().into()))
}

/// `std.uuid.parse(s: str) -> Result<str, str>`.
///
/// Canonical implementation lives in `zz_native_rt::uuid::parse`, also
/// backing the AOT `zz_uuid_parse` FFI (single source of truth). See
/// [`uuid_v4`] for why the VM calls the safe API directly.
pub(crate) fn uuid_parse(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.uuid.parse")?;
    match zz_native_rt::uuid::parse(&s) {
        Ok(u) => Ok(Value::Result(Box::new(Ok(Value::Str(u.into()))))),
        Err(e) => Ok(Value::Result(Box::new(Err(Value::Str(e.into()))))),
    }
}

/// `std.uuid.is_valid(s: str) -> bool`.
///
/// Canonical implementation lives in `zz_native_rt::uuid::is_valid`, also
/// backing the AOT `zz_uuid_is_valid` FFI (single source of truth). See
/// [`uuid_v4`] for why the VM calls the safe API directly.
pub(crate) fn uuid_is_valid(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.uuid.is_valid")?;
    Ok(Value::Bool(zz_native_rt::uuid::is_valid(&s)))
}
