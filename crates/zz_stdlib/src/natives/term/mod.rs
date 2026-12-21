//! `std.term` natives (VM side).
//!
//! Thin adapters between [`Value`] and the shared implementation in
//! `zz_native_rt::term` (which also backs the AOT `zz_term_*` FFI).
//! Fallible ops surface as `Result<_, str>` so piped/CI stdin degrades
//! gracefully (`.err("std.term.<op>: not a tty")`); `is_tty` is total.

use std::ffi::c_int;

use zz_native_rt::cabi::CValue;
use zz_runtime::{EvalError, Interp, Span, Value};

extern "C" {
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_term_enable_raw(_unit: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_term_disable_raw(_unit: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_term_read_key(_unit: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_term_poll(ms: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_term_get_size(_unit: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_term_is_tty(_unit: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_term_flush(_unit: CValue, err: *mut c_int) -> CValue;
}

fn ok_wrap(v: Value) -> Value {
    Value::Result(Box::new(Ok(v)))
}

fn err_wrap(msg: String) -> Value {
    Value::Result(Box::new(Err(Value::Str(msg.into()))))
}

pub(crate) fn term_enable_raw(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let mut err: c_int = 0;
    let _cv = unsafe { zz_term_enable_raw(CValue::unit(), &mut err) };
    if err != 0 {
        return Ok(err_wrap("std.term.enable_raw: failed".to_string()));
    }
    Ok(ok_wrap(Value::Unit))
}

pub(crate) fn term_disable_raw(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let mut err: c_int = 0;
    let _cv = unsafe { zz_term_disable_raw(CValue::unit(), &mut err) };
    if err != 0 {
        return Ok(err_wrap("std.term.disable_raw: failed".to_string()));
    }
    Ok(ok_wrap(Value::Unit))
}

pub(crate) fn term_read_key(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let mut err: c_int = 0;
    let cv = unsafe { zz_term_read_key(CValue::unit(), &mut err) };
    if err != 0 {
        return Ok(err_wrap("std.term.read_key: failed".to_string()));
    }
    Ok(ok_wrap(Value::Int(cv.as_i64().unwrap_or(0))))
}

pub(crate) fn term_poll(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let ms = match args.first() {
        Some(Value::Int(ms)) => *ms,
        other => {
            return Err(EvalError::new(
                format!(
                    "poll expects `int` ms, found `{}`",
                    other
                        .map(|v| v.type_name())
                        .unwrap_or_else(|| "nothing".to_string())
                ),
                span,
            ))
        }
    };
    let mut err: c_int = 0;
    let cv = unsafe { zz_term_poll(CValue::int(ms), &mut err) };
    if err != 0 {
        return Ok(err_wrap("std.term.poll: failed".to_string()));
    }
    Ok(ok_wrap(Value::Bool(cv.payload != 0)))
}

pub(crate) fn term_get_size(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let mut err: c_int = 0;
    let _cv = unsafe { zz_term_get_size(CValue::unit(), &mut err) };
    if err != 0 {
        return Ok(err_wrap("std.term.get_size: failed".to_string()));
    }
    Ok(ok_wrap(Value::Array(std::sync::Arc::new(vec![
        Value::Int(0),
        Value::Int(0),
    ]))))
}

pub(crate) fn term_is_tty(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let mut err: c_int = 0;
    let cv = unsafe { zz_term_is_tty(CValue::unit(), &mut err) };
    if err != 0 {
        return Ok(Value::Bool(false));
    }
    Ok(Value::Bool(cv.payload != 0))
}

pub(crate) fn term_flush(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let mut err: c_int = 0;
    let _cv = unsafe { zz_term_flush(CValue::unit(), &mut err) };
    Ok(Value::Unit)
}
