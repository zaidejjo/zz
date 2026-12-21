//! `std.uuid` natives (VM side).
//!
//! Thin adapters between [`Value`] and the shared implementation in
//! `zz_native_rt::uuid` (which also backs the AOT `zz_uuid_*` FFI).
//! UUIDs cross as canonical strings; no handles are involved.

use std::ffi::c_int;

use zz_native_rt::cabi::{
    cvalue_str, cvalue_to_string, zz_value_release, CValue, TAG_RESULT_ERR, TAG_RESULT_OK,
};
use zz_runtime::{EvalError, Interp, Span, Value};

use crate::natives::expect_str;

extern "C" {
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_uuid_v4(_unit: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_uuid_v7(_unit: CValue, err: *mut c_int) -> CValue;
}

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
    let s = cvalue_to_string(cv).unwrap_or_default();
    Ok(Value::Str(s.into()))
}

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
    let s = cvalue_to_string(cv).unwrap_or_default();
    Ok(Value::Str(s.into()))
}

extern "C" {
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_uuid_parse(s: CValue, err: *mut c_int) -> CValue;
}

pub(crate) fn uuid_parse(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.uuid.parse")?;
    let sv = cvalue_str(s.as_bytes());
    let mut err: c_int = 0;
    let cv = unsafe { zz_uuid_parse(sv, &mut err) };
    match cv.tag {
        TAG_RESULT_OK => {
            // SAFETY: `cv.payload` points to the boxed inner `CValue`.
            let inner = unsafe { *(cv.payload as *mut CValue) };
            let inner_s = cvalue_to_string(inner).unwrap_or_default();
            // SAFETY: `zz_value_release` releases the boxed variant
            // (inner string + box memory).
            unsafe { zz_value_release(cv) };
            Ok(Value::Result(Box::new(Ok(Value::Str(inner_s.into())))))
        }
        TAG_RESULT_ERR => {
            // SAFETY: `cv.payload` points to the boxed inner `CValue`.
            let inner = unsafe { *(cv.payload as *mut CValue) };
            let inner_s = cvalue_to_string(inner).unwrap_or_default();
            // SAFETY: `zz_value_release` releases the boxed variant
            // (inner string + box memory).
            unsafe { zz_value_release(cv) };
            Ok(Value::Result(Box::new(Err(Value::Str(inner_s.into())))))
        }
        _ => Err(EvalError::new(
            "std.uuid.parse: unexpected result variant",
            _span,
        )),
    }
}

pub(crate) fn uuid_is_valid(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.uuid.is_valid")?;
    Ok(Value::Bool(zz_native_rt::uuid::is_valid(&s)))
}
