//! `std.uuid` natives (VM side).
//!
//! Thin adapters between [`Value`] and the shared implementation in
//! `zz_native_rt::uuid` (which also backs the AOT `zz_uuid_*` FFI).
//! UUIDs cross as canonical strings; no handles are involved.

use std::ffi::c_int;

use zz_native_rt::cabi::{cvalue_to_string, CValue};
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

pub(crate) fn uuid_is_valid(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.uuid.is_valid")?;
    Ok(Value::Bool(zz_native_rt::uuid::is_valid(&s)))
}
