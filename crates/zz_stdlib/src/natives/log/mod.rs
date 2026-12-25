//! `std.log` natives (VM side).
//!
//! Thin adapters between [`Value`] and the shared implementation in
//! `zz_native_rt::log` (which also backs the AOT `zz_log_*` FFI).
//! Records go to stderr (never stdout); spans are [`Value::Opaque`]
//! handles under tag `"span"`, so `sp.end()` method syntax works through
//! the standard tag-based dispatch.

use std::ffi::c_int;

use zz_native_rt::cabi::{cvalue_str, cvalue_to_string, CValue};
use zz_runtime::{EvalError, Interp, Span, Value};

use crate::natives::expect_str;

extern "C" {
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_log_set_level(s: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_log_get_level(_unit: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_log_set_format(s: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_log_to_file(s: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_log_to_stderr(_unit: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_log_trace(s: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_log_debug(s: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_log_info(s: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_log_warn(s: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_log_error(s: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_log_span_begin(s: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_span_end(id: CValue, err: *mut c_int) -> CValue;
}

pub(crate) fn log_set_level(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let name = expect_str(args, 0, "std.log.set_level")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_log_set_level(cvalue_str(name.as_bytes()), &mut err) };
    if err != 0 {
        return Err(EvalError::new("std.log.set_level: unknown level", _span));
    }
    Ok(Value::Bool(cv.payload != 0))
}

pub(crate) fn log_get_level(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let mut err: c_int = 0;
    let cv = unsafe { zz_log_get_level(CValue::unit(), &mut err) };
    if err != 0 {
        return Err(EvalError::new(
            "std.log.get_level: failed to get level",
            _span,
        ));
    }
    Ok(Value::Str(cvalue_to_string(cv).unwrap_or_default().into()))
}

pub(crate) fn log_set_format(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let name = expect_str(args, 0, "std.log.set_format")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_log_set_format(cvalue_str(name.as_bytes()), &mut err) };
    if err != 0 {
        return Err(EvalError::new("std.log.set_format: unknown format", _span));
    }
    Ok(Value::Bool(cv.payload != 0))
}

pub(crate) fn log_to_file(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.log.to_file")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_log_to_file(cvalue_str(path.as_bytes()), &mut err) };
    if err != 0 {
        return Err(EvalError::new(
            "std.log.to_file: failed to open file",
            _span,
        ));
    }
    Ok(Value::Bool(cv.payload != 0))
}

pub(crate) fn log_to_stderr(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let mut err: c_int = 0;
    let _cv = unsafe { zz_log_to_stderr(CValue::unit(), &mut err) };
    Ok(Value::Unit)
}

pub(crate) fn log_trace(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let msg = expect_str(args, 0, "std.log.trace")?;
    let mut err: c_int = 0;
    let _cv = unsafe { zz_log_trace(cvalue_str(msg.as_bytes()), &mut err) };
    Ok(Value::Unit)
}

pub(crate) fn log_debug(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let msg = expect_str(args, 0, "std.log.debug")?;
    let mut err: c_int = 0;
    let _cv = unsafe { zz_log_debug(cvalue_str(msg.as_bytes()), &mut err) };
    Ok(Value::Unit)
}

pub(crate) fn log_info(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let msg = expect_str(args, 0, "std.log.info")?;
    let mut err: c_int = 0;
    let _cv = unsafe { zz_log_info(cvalue_str(msg.as_bytes()), &mut err) };
    Ok(Value::Unit)
}

pub(crate) fn log_warn(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let msg = expect_str(args, 0, "std.log.warn")?;
    let mut err: c_int = 0;
    let _cv = unsafe { zz_log_warn(cvalue_str(msg.as_bytes()), &mut err) };
    Ok(Value::Unit)
}

pub(crate) fn log_error(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let msg = expect_str(args, 0, "std.log.error")?;
    let mut err: c_int = 0;
    let _cv = unsafe { zz_log_error(cvalue_str(msg.as_bytes()), &mut err) };
    Ok(Value::Unit)
}

pub(crate) fn log_span_begin(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let name = expect_str(args, 0, "std.log.span_begin")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_log_span_begin(cvalue_str(name.as_bytes()), &mut err) };
    if err != 0 {
        return Err(EvalError::new(
            "std.log.span_begin: failed to begin span",
            _span,
        ));
    }
    Ok(Value::Opaque(Box::new(zz_native_rt::Handle {
        tag: "span".to_string(),
        id: cv.as_i64().unwrap_or(0) as u64,
    })))
}

pub(crate) fn span_end(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let id = match crate::natives::arg(args, 0, "span.end")? {
        Value::Opaque(h) => h.id,
        other => {
            return Err(EvalError::new(
                format!("`span.end` expects a span handle, found `{other}`"),
                span,
            ));
        }
    };
    let mut err: c_int = 0;
    let cv = unsafe { zz_span_end(CValue::int(id as i64), &mut err) };
    if err != 0 {
        return Err(EvalError::new("std.log.span.end: failed to end span", span));
    }
    Ok(Value::Int(cv.payload as i64))
}
