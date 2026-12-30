//! `std.term` natives (VM side).
//!
//! Thin adapters between [`Value`] and the shared implementation in
//! `zz_native_rt::term` (which also backs the AOT `zz_term_*` FFI).
//! Fallible ops surface as `Result<_, str>` so piped/CI stdin degrades
//! gracefully (`.err("std.term.<op>: not a tty")`); `is_tty` is total.

use std::ffi::c_int;

use zz_native_rt::cabi::{
    cvalue_to_string, zz_array_at, zz_array_len, zz_value_release, zz_vbox_release, CValue,
    TAG_RESULT_ERR, TAG_RESULT_OK,
};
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

/// Read a `ZZ_RESULT_OK`/`ZZ_RESULT_ERR` CValue, returning
/// `(is_ok, inner_value)`. The boxed payload is read and released.
fn cvalue_to_result(v: CValue) -> Option<(bool, Value)> {
    if v.tag != TAG_RESULT_OK && v.tag != TAG_RESULT_ERR {
        return None;
    }
    let inner_ptr = v.payload as *mut CValue;
    if inner_ptr.is_null() {
        return None;
    }
    let inner = unsafe { inner_ptr.read_unaligned() };
    let val = cvalue_to_value(inner);
    unsafe { zz_vbox_release(inner_ptr) };
    Some((v.tag == TAG_RESULT_OK, val))
}

/// Convert a `CValue` returned from a C native into a Rust `Value`.
///
/// Handles UNIT, INT, FLOAT, BOOL, STR, ARRAY, BYTES, and result/option
/// variants. Unsupported tags yield `Value::Option(None)`.
fn cvalue_to_value(v: CValue) -> Value {
    match v.tag {
        zz_native_rt::cabi::TAG_UNIT => Value::Option(None),
        zz_native_rt::cabi::TAG_INT => Value::Int(v.as_i64().unwrap_or(0)),
        zz_native_rt::cabi::TAG_FLOAT => Value::Float(v.as_f64().unwrap_or(f64::NAN)),
        zz_native_rt::cabi::TAG_BOOL => Value::Bool(v.as_bool().unwrap_or(false)),
        zz_native_rt::cabi::TAG_STR => Value::Str(cvalue_to_string(v).unwrap_or_default().into()),
        zz_native_rt::cabi::TAG_ARRAY => {
            let Some(ptr) = v.as_array_ptr() else {
                return Value::Option(None);
            };
            let n = unsafe { zz_array_len(ptr) };
            let mut out = Vec::with_capacity(n.min(1_000_000));
            for i in 0..n.min(1_000_000) {
                let mut err: c_int = 0;
                let item = unsafe { zz_array_at(v, i, &mut err) };
                debug_assert_eq!(err, 0, "in-range array read must not set err");
                out.push(cvalue_to_value(item));
                unsafe { zz_value_release(item) };
            }
            Value::Array(std::sync::Arc::new(out))
        }
        zz_native_rt::cabi::TAG_BYTES => Value::Bytes(Box::new(zz_runtime::BytesData::from_vec(
            zz_native_rt::cabi::cvalue_to_bytes(v).unwrap_or_default(),
        ))),
        _ => Value::Option(None),
    }
}

pub(crate) fn term_enable_raw(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let mut err: c_int = 0;
    let cv = unsafe { zz_term_enable_raw(CValue::unit(), &mut err) };
    if err != 0 {
        return Ok(err_wrap("std.term.enable_raw: failed".to_string()));
    }
    match cvalue_to_result(cv) {
        Some((true, _)) => Ok(ok_wrap(Value::Unit)),
        Some((false, Value::Str(msg))) => Ok(err_wrap(msg.to_string())),
        _ => Ok(err_wrap("std.term.enable_raw: failed".to_string())),
    }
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
    match cvalue_to_result(cv) {
        Some((true, Value::Int(n))) => Ok(ok_wrap(Value::Int(n))),
        Some((false, Value::Str(msg))) => Ok(err_wrap(msg.to_string())),
        _ => Ok(err_wrap("std.term.read_key: failed".to_string())),
    }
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
    let cv = unsafe { zz_term_get_size(CValue::unit(), &mut err) };
    if err != 0 {
        return Ok(err_wrap("std.term.get_size: failed".to_string()));
    }
    match cvalue_to_result(cv) {
        Some((true, Value::Array(arr))) => Ok(ok_wrap(Value::Array(arr))),
        Some((false, Value::Str(msg))) => Ok(err_wrap(msg.to_string())),
        _ => Ok(err_wrap("std.term.get_size: failed".to_string())),
    }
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
