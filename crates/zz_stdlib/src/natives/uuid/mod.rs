//! `std.uuid` natives (VM side).
//!
//! Thin adapters between [`Value`] and the shared implementation in
//! `zz_native_rt::uuid` (which also backs the AOT `zz_uuid_*` FFI).
//! UUIDs cross as canonical strings; no handles are involved.

use std::ffi::c_int;

use zz_native_rt::cabi::{cvalue_str, cvalue_to_string, zz_vbox_release, CValue};
use zz_runtime::{EvalError, Interp, Span, Value};

use crate::natives::expect_str;

extern "C" {
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_uuid_v4(_unit: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_uuid_v7(_unit: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_uuid_parse(s: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_uuid_is_valid(s: CValue, err: *mut c_int) -> CValue;
}

/// `std.uuid.v4() -> str`.
///
/// Canonical implementation lives in C (`zz_uuid_v4` in
/// `zz_native_rt`); the VM calls it via FFI so there is exactly one
/// source of truth. AOT binaries reach the same symbol through
/// `native_impl` (`crates/zz_stdlib_meta/src/c_impl.rs`).
pub(crate) fn uuid_v4(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let mut err: c_int = 0;
    let cv = unsafe { zz_uuid_v4(CValue::unit(), &mut err) };
    if err != 0 {
        return Err(EvalError::new(
            "std.uuid.v4: failed to generate UUID",
            _span,
        ));
    }
    Ok(Value::Str(cvalue_to_string(cv).unwrap_or_default().into()))
}

/// `std.uuid.v7() -> str`.
///
/// Canonical implementation lives in C (`zz_uuid_v7` in
/// `zz_native_rt`); the VM calls it via FFI so there is exactly one
/// source of truth. AOT binaries reach the same symbol through
/// `native_impl` (`crates/zz_stdlib_meta/src/c_impl.rs`).
pub(crate) fn uuid_v7(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let mut err: c_int = 0;
    let cv = unsafe { zz_uuid_v7(CValue::unit(), &mut err) };
    if err != 0 {
        return Err(EvalError::new(
            "std.uuid.v7: failed to generate UUID",
            _span,
        ));
    }
    Ok(Value::Str(cvalue_to_string(cv).unwrap_or_default().into()))
}

/// `std.uuid.parse(s: str) -> Result<str, str>`.
///
/// Canonical implementation lives in C (`zz_uuid_parse` in
/// `zz_native_rt`); the VM calls it via FFI so there is exactly one
/// source of truth. AOT binaries reach the same symbol through
/// `native_impl` (`crates/zz_stdlib_meta/src/c_impl.rs`).
pub(crate) fn uuid_parse(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.uuid.parse")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_uuid_parse(cvalue_str(s.as_bytes()), &mut err) };
    match cv.tag {
        // zz_uuid_parse returns ZZ_RESULT_OK with inner string payload boxed.
        // cv.payload points to the boxed inner CValue.
        11 => {
            // SAFETY: payload is a pointer to a boxed inner CValue we own.
            // Convert the inner value to a String BEFORE releasing the box,
            // otherwise zz_vbox_release frees the inner CValue's Arc<String>
            // first and cvalue_to_string reads dangling memory.
            let inner = unsafe { *(cv.payload as *mut CValue) };
            let inner_s = cvalue_to_string(inner).unwrap_or_default();
            // SAFETY: balances the boxed variant inner value.
            unsafe { zz_vbox_release(cv.payload as *mut CValue) };
            Ok(Value::Result(Box::new(Ok(Value::Str(inner_s.into())))))
        }
        // ZZ_RESULT_ERR with inner string payload boxed.
        12 => {
            // SAFETY: payload is a pointer to a boxed inner CValue we own.
            let inner = unsafe { *(cv.payload as *mut CValue) };
            let inner_s = cvalue_to_string(inner).unwrap_or_default();
            // SAFETY: balances the boxed variant inner value.
            unsafe { zz_vbox_release(cv.payload as *mut CValue) };
            Ok(Value::Result(Box::new(Err(Value::Str(inner_s.into())))))
        }
        _ => Err(EvalError::new(
            "std.uuid.parse: unexpected result variant",
            _span,
        )),
    }
}

/// `std.uuid.is_valid(s: str) -> bool`.
///
/// Canonical implementation lives in C (`zz_uuid_is_valid` in
/// `zz_native_rt`); the VM calls it via FFI so there is exactly one
/// source of truth. AOT binaries reach the same symbol through
/// `native_impl` (`crates/zz_stdlib_meta/src/c_impl.rs`).
pub(crate) fn uuid_is_valid(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.uuid.is_valid")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_uuid_is_valid(cvalue_str(s.as_bytes()), &mut err) };
    if err != 0 {
        return Err(EvalError::new(
            "std.uuid.is_valid: failed to validate UUID",
            _span,
        ));
    }
    Ok(Value::Bool(cv.payload != 0))
}
