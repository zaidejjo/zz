use std::ffi::c_int;
use std::sync::Arc;

use zz_native_rt::cabi::{
    cvalue_bool, cvalue_float, cvalue_int, cvalue_str, cvalue_to_string, zz_array_at, zz_array_len,
    zz_array_new, zz_array_push, zz_dict_entries, zz_dict_new_exported, zz_dict_set_exported,
    zz_value_release, zz_variant_err, zz_variant_ok, zz_variant_some, zz_vbox_release, CValue,
    TAG_ARRAY, TAG_BOOL, TAG_BYTES, TAG_DICT, TAG_FLOAT, TAG_INT, TAG_OPAQUE, TAG_OPTION_NONE,
    TAG_OPTION_SOME, TAG_RESULT_ERR, TAG_RESULT_OK, TAG_STR, TAG_UNIT,
};
use zz_native_rt::lookup;
use zz_runtime::{DictData, EvalError, Interp, ObjectValue, Span, Value};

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
    unsafe { zz_vbox_release(inner_ptr) };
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
        TAG_DICT => {
            let mut err: c_int = 0;
            let entries_cv = unsafe { zz_dict_entries(v, &mut err) };
            if err != 0 {
                return Value::Option(None);
            }
            let Some(ptr) = entries_cv.as_array_ptr() else {
                return Value::Option(None);
            };
            let n = unsafe { zz_array_len(ptr) };
            let mut out = Vec::with_capacity(n.min(1_000_000));
            for i in 0..n.min(1_000_000) {
                let mut err: c_int = 0;
                let pair = unsafe { zz_array_at(entries_cv, i, &mut err) };
                debug_assert_eq!(err, 0, "in-range array read must not set err");
                // pair is a TAG_ARRAY of [key, value]
                let Some(pair_ptr) = pair.as_array_ptr() else {
                    unsafe { zz_value_release(pair) };
                    continue;
                };
                let pair_n = unsafe { zz_array_len(pair_ptr) };
                if pair_n < 2 {
                    unsafe { zz_value_release(pair) };
                    continue;
                }
                let key = unsafe { zz_array_at(pair, 0, &mut err) };
                let val = unsafe { zz_array_at(pair, 1, &mut err) };
                out.push((cvalue_to_value(key), cvalue_to_value(val)));
                unsafe { zz_value_release(key) };
                unsafe { zz_value_release(val) };
                unsafe { zz_value_release(pair) };
            }
            unsafe { zz_value_release(entries_cv) };
            Value::Dict(std::sync::Arc::new(zz_runtime::DictData::from_entries(out)))
        }
        TAG_BYTES => Value::Bytes(Box::new(zz_runtime::BytesData::from_vec(
            zz_native_rt::cabi::cvalue_to_bytes(v).unwrap_or_default(),
        ))),
        TAG_OPTION_NONE => Value::Option(None),
        TAG_OPTION_SOME => {
            let inner_ptr = v.payload as *mut CValue;
            if inner_ptr.is_null() {
                Value::Option(None)
            } else {
                let inner = unsafe { inner_ptr.read_unaligned() };
                let val = cvalue_to_value(inner);
                unsafe { zz_vbox_release(inner_ptr) };
                Value::Option(Some(Box::new(val)))
            }
        }
        TAG_OPAQUE => {
            let (tag, _) =
                lookup(v.payload).unwrap_or_else(|| ("unknown".to_string(), Arc::new(())));
            Value::Opaque(Box::new(zz_native_rt::Handle { tag, id: v.payload }))
        }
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
        Value::Option(Some(v)) => {
            let inner_cv = value_to_cvalue(v.as_ref());
            unsafe { zz_variant_some(inner_cv) }
        }
        Value::Int(i) => cvalue_int(*i),
        Value::Float(f) => cvalue_float(*f),
        Value::Bool(b) => cvalue_bool(*b),
        Value::Str(s) => cvalue_str(s.as_bytes()),
        Value::Bytes(_) => CValue {
            tag: TAG_BYTES,
            _pad: 0,
            payload: 0,
        },
        Value::Array(items) => {
            // SAFETY: constructors are provided by the linked AOT program.
            let arr = unsafe { zz_array_new() };
            let ptr = arr.as_array_ptr().unwrap_or(std::ptr::null_mut());
            for item in items.iter() {
                unsafe { zz_array_push(ptr, value_to_cvalue(item)) };
            }
            arr
        }
        Value::Dict(entries) => {
            // SAFETY: constructors are provided by the linked AOT program.
            let dict = unsafe { zz_dict_new_exported() };
            for (k, v) in entries.iter() {
                unsafe { zz_dict_set_exported(dict, value_to_cvalue(k), value_to_cvalue(v)) };
            }
            dict
        }
        Value::FlatArray(_) => CValue {
            tag: TAG_OPTION_NONE,
            _pad: 0,
            payload: 0,
        },
        Value::Opaque(h) => CValue {
            tag: TAG_OPAQUE,
            _pad: 0,
            payload: h.id,
        },
        Value::Result(r) => match &**r {
            Ok(v) => {
                let inner_cv = value_to_cvalue(v);
                unsafe { zz_variant_ok(inner_cv) }
            }
            Err(e) => {
                let inner_cv: CValue = match e {
                    Value::Str(s) => cvalue_str(s.as_bytes()),
                    other => cvalue_str(other.to_display_string().as_bytes()),
                };
                unsafe { zz_variant_err(inner_cv) }
            }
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
    // Ranges and objects have no C-ABI representation (`cabi` has no
    // TAG_RANGE, structs never cross the boundary), so classify them in
    // Rust before the C call — the `value_to_cvalue` catch-all tags both
    // as `.none` and the C side would report "option". Structs report
    // their display name (namespace stripped), matching the AOT lowerer's
    // static classification.
    match &v {
        Value::Range(_) => return Ok(Value::Str("range".to_string().into())),
        Value::Object(o) => {
            return Ok(Value::Str(o.display_name().to_string().into()));
        }
        _ => {}
    }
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

pub(crate) fn conv_int(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let v = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument for int", span))?;
    // Scalar fast path: no C-ABI round trip for int/float args (the
    // infallible conversions). Strings keep the C twin's parse.
    if let Some(r) = v.fast_int_cast() {
        return Ok(r);
    }
    let mut err: c_int = 0;
    let cv = unsafe { zz_int_cast(value_to_cvalue(&v), &mut err) };
    if err != 0 {
        return Err(EvalError::new("int: failed", span));
    }
    match cv.tag {
        TAG_OPTION_SOME => {
            let inner_ptr = cv.payload as *mut CValue;
            if inner_ptr.is_null() {
                Ok(Value::Option(None))
            } else {
                let inner = unsafe { inner_ptr.read_unaligned() };
                let val = cvalue_to_value(inner);
                unsafe { zz_vbox_release(inner_ptr) };
                Ok(Value::Option(Some(Box::new(val))))
            }
        }
        TAG_OPTION_NONE => Ok(Value::Option(None)),
        _ => Ok(Value::Option(None)),
    }
}

/// `float(v) -> option[float]`. Invalid parses yield `.none` (matches `int`).
pub(crate) fn conv_float(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let v = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument for float", span))?;
    // Scalar fast path: no C-ABI round trip for int/float args (the
    // infallible conversions). Strings keep the C twin's strtod parse.
    if let Some(r) = v.fast_float_cast() {
        return Ok(r);
    }
    let mut err: c_int = 0;
    let cv = unsafe { zz_float_cast(value_to_cvalue(&v), &mut err) };
    if err != 0 {
        return Err(EvalError::new("float: failed", span));
    }
    match cv.tag {
        TAG_OPTION_SOME => {
            let inner_ptr = cv.payload as *mut CValue;
            if inner_ptr.is_null() {
                Ok(Value::Option(None))
            } else {
                let inner = unsafe { inner_ptr.read_unaligned() };
                let val = cvalue_to_value(inner);
                unsafe { zz_vbox_release(inner_ptr) };
                Ok(Value::Option(Some(Box::new(val))))
            }
        }
        TAG_OPTION_NONE => Ok(Value::Option(None)),
        _ => Ok(Value::Option(None)),
    }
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
    // Objects (structs) are deep-cloned natively in Rust to avoid the
    // complexity of round-tripping through C object representation.
    // Arrays and dicts go through the C path (zz_clone_deep) which handles
    // them correctly, matching AOT behavior.
    if let Value::Object(obj) = &v {
        let cloned_fields: Vec<(std::sync::Arc<str>, Value)> = obj
            .fields
            .iter()
            .map(|(k, field_val)| (k.clone(), deep_clone_value(field_val)))
            .collect();
        return Ok(Value::Object(std::sync::Arc::new(ObjectValue {
            name: obj.name.clone(),
            fields: cloned_fields,
        })));
    }
    let mut err: c_int = 0;
    let cv = unsafe { zz_clone_deep(value_to_cvalue(&v), &mut err) };
    if err != 0 {
        return Err(EvalError::new("clone: failed", span));
    }
    Ok(cvalue_to_value(cv))
}

/// Deep-clone a `Value` recursively, producing a fully independent copy.
/// Used for cloning objects (structs) whose fields may contain arrays,
/// dicts, or nested objects.
fn deep_clone_value(v: &Value) -> Value {
    match v {
        Value::Array(items) => {
            let cloned: Vec<Value> = items.iter().map(deep_clone_value).collect();
            Value::Array(std::sync::Arc::new(cloned))
        }
        Value::Dict(entries) => {
            let cloned: Vec<(Value, Value)> = entries
                .iter()
                .map(|(k, v)| (deep_clone_value(k), deep_clone_value(v)))
                .collect();
            Value::Dict(std::sync::Arc::new(DictData::from_entries(cloned)))
        }
        Value::Object(obj) => {
            let cloned_fields: Vec<(std::sync::Arc<str>, Value)> = obj
                .fields
                .iter()
                .map(|(k, field_val)| (k.clone(), deep_clone_value(field_val)))
                .collect();
            Value::Object(std::sync::Arc::new(ObjectValue {
                name: obj.name.clone(),
                fields: cloned_fields,
            }))
        }
        _ => v.clone(),
    }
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
