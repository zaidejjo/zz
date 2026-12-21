//! `std.time` natives (VM side).
//! Thin adapters between [`Value`] and the shared implementation in
//! `zz_native_rt::time_ext` (which also backs the AOT `zz_time_*` FFI).

use std::ffi::c_int;

use zz_native_rt::cabi::CValue;
use zz_runtime::{EvalError, Interp, Span, Value};

extern "C" {
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_time_now_ms(_unit: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_time_sleep_ms(ms: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_time_now_nanos(_unit: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_time_now_micros(_unit: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_time_monotonic_nanos(_unit: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_time_sleep_micros(micros: CValue, err: *mut c_int) -> CValue;
}

pub(crate) fn time_now_ms(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let mut err: c_int = 0;
    let cv = unsafe { zz_time_now_ms(CValue::unit(), &mut err) };
    if err != 0 {
        return Ok(Value::Int(0));
    }
    Ok(Value::Int(cv.as_i64().unwrap_or(0)))
}

pub(crate) fn time_sleep_ms(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let ms = match args.first() {
        Some(Value::Int(ms)) => *ms,
        other => {
            return Err(EvalError::new(
                format!(
                    "sleep_ms expects `int`, found `{}`",
                    other
                        .map(|v| v.type_name())
                        .unwrap_or_else(|| "nothing".to_string())
                ),
                Span::new(0, 0),
            ))
        }
    };
    let mut err: c_int = 0;
    let _cv = unsafe { zz_time_sleep_ms(CValue::int(ms), &mut err) };
    Ok(Value::Unit)
}

pub(crate) fn time_now_nanos(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let mut err: c_int = 0;
    let cv = unsafe { zz_time_now_nanos(CValue::unit(), &mut err) };
    if err != 0 {
        return Ok(Value::Int(0));
    }
    Ok(Value::Int(cv.as_i64().unwrap_or(0)))
}

pub(crate) fn time_now_micros(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let mut err: c_int = 0;
    let cv = unsafe { zz_time_now_micros(CValue::unit(), &mut err) };
    if err != 0 {
        return Ok(Value::Int(0));
    }
    Ok(Value::Int(cv.as_i64().unwrap_or(0)))
}

pub(crate) fn time_monotonic_nanos(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let mut err: c_int = 0;
    let cv = unsafe { zz_time_monotonic_nanos(CValue::unit(), &mut err) };
    if err != 0 {
        return Ok(Value::Int(0));
    }
    Ok(Value::Int(cv.as_i64().unwrap_or(0)))
}

pub(crate) fn time_sleep_micros(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let micros = match args.first() {
        Some(Value::Int(micros)) => *micros,
        other => {
            return Err(EvalError::new(
                format!(
                    "sleep_micros expects `int`, found `{}`",
                    other
                        .map(|v| v.type_name())
                        .unwrap_or_else(|| "nothing".to_string())
                ),
                Span::new(0, 0),
            ))
        }
    };
    let mut err: c_int = 0;
    let _cv = unsafe { zz_time_sleep_micros(CValue::int(micros), &mut err) };
    Ok(Value::Unit)
}
