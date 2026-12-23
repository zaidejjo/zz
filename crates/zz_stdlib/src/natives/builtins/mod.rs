use std::ffi::c_int;

use zz_native_rt::cabi::{
    cvalue_bool, cvalue_float, cvalue_int, cvalue_str, cvalue_to_string, zz_array_at, zz_array_len,
    zz_value_release, CValue, TAG_ARRAY, TAG_BOOL, TAG_BYTES, TAG_FLOAT, TAG_INT, TAG_OPTION_NONE,
    TAG_RESULT_ERR, TAG_RESULT_OK, TAG_STR, TAG_UNIT,
};
use zz_runtime::{EvalError, Interp, Span, Value};

extern "C" {
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/core.c`).
    fn zz_typeof(v: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/core.c`).
    fn zz_str_cast(v: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/core.c`).
    fn zz_int_cast(v: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/core.c`).
    fn zz_float_cast(v: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/core.c`).
    fn zz_dbg(v: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/core.c`).
    fn zz_clone_deep(v: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/core.c`).
    fn zz_value_weak(v: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/core.c`).
    fn zz_value_upgrade(v: CValue, err: *mut c_int) -> CValue;
}

/// Read a `ZZ_RESULT_OK`/`ZZ_RESULT_ERR` CValue into a Rust `Value`.
///
/// The payload is a boxed `CValue`; it is read and released.
fn cvalue_to_result(v: CValue) -> Option<Value> {
    if v.tag != TAG_RESULT_OK && v.tag != TAG_RESULT_ERR {
        return None;
    }
    let inner_ptr = v.payload as *mut CValue;
    if inner_ptr.is_null() {
        return None;
    }
    let inner = unsafe { inner_ptr.read_unaligned() };
    let val = cvalue_to_value(inner);
    unsafe { zz_value_release(inner) };
    if v.tag == TAG_RESULT_OK {
        Some(Value::Result(Box::new(Ok(val))))
    } else {
        Some(Value::Result(Box::new(Err(Value::Str(match &val {
            Value::Str(s) => s.clone(),
            other => other.to_display_string().into(),
        })))))
    }
}

/// Convert a `CValue` returned from a C native into a Rust `Value`.
///
/// Handles UNIT, INT, FLOAT, BOOL, STR, ARRAY, BYTES, and result/option
/// variants. Unsupported tags yield `Value::Option(None)`.
fn cvalue_to_value(v: CValue) -> Value {
    match v.tag {
        TAG_UNIT => Value::Option(None),
        TAG_INT => Value::Int(v.as_i64().unwrap_or(0)),
        TAG_FLOAT => Value::Float(v.as_f64().unwrap_or(f64::NAN)),
        TAG_BOOL => Value::Bool(v.as_bool().unwrap_or(false)),
        TAG_STR => Value::Str(cvalue_to_string(v).unwrap_or_default().into()),
        TAG_ARRAY => {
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
        TAG_BYTES => Value::Bytes(Box::new(zz_runtime::BytesData::from_vec(
            zz_native_rt::cabi::cvalue_to_bytes(v).unwrap_or_default(),
        ))),
        TAG_OPTION_NONE => Value::Option(None),
        TAG_RESULT_OK | TAG_RESULT_ERR => match cvalue_to_result(v) {
            Some(val) => val,
            None => Value::Option(None),
        },
        _ => Value::Option(None),
    }
}

/// Convert a Rust `Value` into a `CValue` for passing to C natives.
fn value_to_cvalue(v: &Value) -> CValue {
    match v {
        Value::Option(None) => CValue {
            tag: TAG_OPTION_NONE,
            _pad: 0,
            payload: 0,
        },
        Value::Int(i) => cvalue_int(*i),
        Value::Float(f) => cvalue_float(*f),
        Value::Bool(b) => cvalue_bool(*b),
        Value::Str(s) => cvalue_str(s.as_bytes()),
        Value::Bytes(_) => CValue {
            tag: TAG_BYTES,
            _pad: 0,
            payload: 0,
        },
        _ => CValue {
            tag: TAG_OPTION_NONE,
            _pad: 0,
            payload: 0,
        },
    }
}

/// `typeof(v) -> str`.
pub(crate) fn typeof_fn(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let v = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument for typeof", span))?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_typeof(value_to_cvalue(&v), &mut err) };
    if err != 0 {
        return Err(EvalError::new("typeof: failed", span));
    }
    Ok(cvalue_to_value(cv))
}

/// `str(v) -> str`.
pub(crate) fn conv_str(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let v = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument for str", span))?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_str_cast(value_to_cvalue(&v), &mut err) };
    if err != 0 {
        return Err(EvalError::new("str: failed", span));
    }
    Ok(Value::Str(cvalue_to_string(cv).unwrap_or_default().into()))
}

/// `int(v) -> Option[int]`.
pub(crate) fn conv_int(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let v = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument for int", span))?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_int_cast(value_to_cvalue(&v), &mut err) };
    if err != 0 {
        return Err(EvalError::new("int: failed", span));
    }
    match cvalue_to_result(cv) {
        Some(val) => Ok(val),
        None => Ok(Value::Option(None)),
    }
}

/// `float(v) -> float`.
pub(crate) fn conv_float(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let v = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument for float", span))?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_float_cast(value_to_cvalue(&v), &mut err) };
    if err != 0 {
        return Err(EvalError::new("float: failed", span));
    }
    Ok(Value::Float(cv.as_f64().unwrap_or(f64::NAN)))
}

/// `dbg(v)` — debug print preserving Option wrappers.
pub(crate) fn dbg_fn(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let v = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument for dbg", span))?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_dbg(value_to_cvalue(&v), &mut err) };
    if err != 0 {
        return Err(EvalError::new("dbg: failed", span));
    }
    Ok(cvalue_to_value(cv))
}

/// `clone(v) -> T`.
pub(crate) fn clone_fn(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let v = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument for clone", span))?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_clone_deep(value_to_cvalue(&v), &mut err) };
    if err != 0 {
        return Err(EvalError::new("clone: failed", span));
    }
    Ok(cvalue_to_value(cv))
}

/// `weak(v) -> weak`.
pub(crate) fn weak_fn(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let v = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument for weak", span))?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_value_weak(value_to_cvalue(&v), &mut err) };
    if err != 0 {
        return Err(EvalError::new("weak: failed", span));
    }
    Ok(cvalue_to_value(cv))
}

/// `upgrade(w) -> Option[T]` or `T` if not weak.
pub(crate) fn upgrade_fn(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let v = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument for upgrade", span))?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_value_upgrade(value_to_cvalue(&v), &mut err) };
    if err != 0 {
        return Err(EvalError::new("upgrade: failed", span));
    }
    Ok(cvalue_to_value(cv))
}

// Push is `vec.push(v, x)` plus the method form `xs.push(x)`: the old
// bare `append(arr, val)` builtin was removed (single push spelling).
