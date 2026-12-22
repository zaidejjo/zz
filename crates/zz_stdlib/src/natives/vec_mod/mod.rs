use crate::natives::{expect_func, expect_int};
use std::ffi::c_int;
use zz_native_rt::cabi::{
    cvalue_bool, cvalue_bytes, cvalue_float, cvalue_int, cvalue_str, cvalue_to_string, CValue,
    TAG_OPTION_NONE, zz_array_at, zz_array_len, zz_value_release,
};
use zz_runtime::value::FlatData;
use zz_runtime::{EvalError, Interp, Span, Value};

/// Convert a Rust `Value` into a `CValue` for passing to C natives.
fn cvalue_from_value(v: &Value) -> CValue {
    match v {
        Value::Unit | Value::Option(None) => CValue {
            tag: TAG_OPTION_NONE,
            _pad: 0,
            payload: 0,
        },
        Value::Int(i) => cvalue_int(*i),
        Value::Float(f) => cvalue_float(*f),
        Value::Bool(b) => cvalue_bool(*b),
        Value::Str(s) => cvalue_str(s.as_bytes()),
        Value::Bytes(b) => cvalue_bytes(b.as_slice()),
        _ => CValue {
            tag: TAG_OPTION_NONE,
            _pad: 0,
            payload: 0,
        },
    }
}

extern "C" {
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/collections.c`).
    fn zz_vec_len(v: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/collections.c`).
    fn zz_vec_pop(arr: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/collections.c`).
    fn zz_vec_reverse(arr: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/collections.c`).
    fn zz_vec_join(arr: CValue, sep: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/collections.c`).
    fn zz_vec_contains(arr: CValue, item: CValue, err: *mut c_int) -> CValue;
}

/// `vec.len(v) -> int`.
pub(crate) fn vec_len(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let v = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument for vec.len", span))?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_vec_len(cvalue_from_value(&v), &mut err) };
    if err != 0 {
        return Err(EvalError::new("vec.len: failed", span));
    }
    Ok(Value::Int(cv.as_i64().unwrap_or(0)))
}

/// `vec.pop(v) -> T`.
pub(crate) fn vec_pop(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let v = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument for vec.pop", span))?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_vec_pop(cvalue_from_value(&v), &mut err) };
    if err != 0 {
        return Err(EvalError::new("vec.pop: cannot pop from an empty array", span));
    }
    Ok(cvalue_to_value(cv))
}

/// `vec.reverse(v) -> [T]`.
pub(crate) fn vec_reverse(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let v = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument for vec.reverse", span))?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_vec_reverse(cvalue_from_value(&v), &mut err) };
    if err != 0 {
        return Err(EvalError::new("vec.reverse: failed", span));
    }
    Ok(cvalue_to_value(cv))
}

/// `vec.join(v, sep) -> str`.
pub(crate) fn vec_join(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let v = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument for vec.join", span))?;
    let sep = args
        .get(1)
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument `sep` for vec.join", span))?;
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_vec_join(
            cvalue_from_value(&v),
            cvalue_from_value(&sep),
            &mut err,
        )
    };
    if err != 0 {
        return Err(EvalError::new("vec.join: failed", span));
    }
    Ok(Value::Str(cvalue_to_string(cv).unwrap_or_default().into()))
}

/// `vec.contains(v, x) -> bool`.
pub(crate) fn vec_contains(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let v = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument for vec.contains", span))?;
    let x = args
        .get(1)
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument `x` for vec.contains", span))?;
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_vec_contains(
            cvalue_from_value(&v),
            cvalue_from_value(&x),
            &mut err,
        )
    };
    if err != 0 {
        return Err(EvalError::new("vec.contains: failed", span));
    }
    Ok(Value::Bool(cv.as_bool().unwrap_or(false)))
}

/// `vec.push(v, x) -> [T]`.
pub(crate) fn vec_push(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    // Move the array out of the argument slot instead of cloning it: call
    // arguments are owned per call (evaluated temps), so reusing the `Vec`
    // allocation is always sound — the caller's slot still holds its own
    // copy when the argument was read by value. This halves the per-push
    // clone cost everywhere; self-reassignment takes (`x = vec.push(x, e)`)
    // remove the remaining read clone at the statement level.
    let mut vs = take_array_arg(args, 0, "vec.push")?;
    let x = args
        .get(1)
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument `x` for vec.push", span))?;
    vs.push(x);
    Ok(Value::Array(std::sync::Arc::new(vs)))
}

/// Move the array argument out of `args[i]`, leaving `Unit` behind.
/// Restores the value and errors (like `expect_array`) on type mismatch.
fn take_array_arg(args: &mut Vec<Value>, i: usize, name: &str) -> Result<Vec<Value>, EvalError> {
    // Same errors as `expect_array` (message parity): missing slot first,
    // then the type mismatch (value restored so error paths see intact args).
    if args.get(i).is_none() {
        return Err(EvalError::new(
            format!("missing argument `{name}` for native function"),
            zz_runtime::Span::new(0, 0),
        ));
    }
    let slot = &mut args[i];
    match std::mem::replace(slot, Value::Unit) {
        // Owned take: reuse the buffer when uniquely owned, copy once
        // otherwise (the copy value semantics always required).
        Value::Array(vs) => Ok(std::sync::Arc::try_unwrap(vs).unwrap_or_else(|a| (*a).clone())),
        // Flat arrays degrade to boxed at the native boundary: box each
        // scalar element into a `Value::Array`. Callers that need flat
        // storage use the `VecPush`/`VecPushMethod` ops instead.
        Value::FlatArray(fa) => Ok(match &fa.data {
            FlatData::Int(d) => d.iter().copied().map(Value::Int).collect(),
            FlatData::Float(d) => d.iter().copied().map(Value::Float).collect(),
            FlatData::Bool(d) => d.iter().copied().map(Value::Bool).collect(),
        }),
        other => {
            let msg = format!("`{name}` expects an array, found `{other}`");
            *slot = other;
            Err(EvalError::new(msg, zz_runtime::Span::new(0, 0)))
        }
    }
}

/// `vec.insert(v, idx, x) -> [T]`.
pub(crate) fn vec_insert(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let mut vs = take_array_arg(args, 0, "vec.insert")?;
    let idx = expect_int(args, 1, "vec.insert")?;
    let x = args
        .get(2)
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument `x` for vec.insert", span))?;
    if idx < 0 || idx as usize > vs.len() {
        return Err(EvalError::new(
            format!("vec.insert: index {idx} out of bounds for length {}", vs.len()),
            span,
        ));
    }
    vs.insert(idx as usize, x);
    Ok(Value::Array(std::sync::Arc::new(vs)))
}

/// `vec.remove(v, idx) -> [T]`.
pub(crate) fn vec_remove(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let mut vs = take_array_arg(args, 0, "vec.remove")?;
    let idx = expect_int(args, 1, "vec.remove")?;
    if idx < 0 || idx as usize >= vs.len() {
        return Err(EvalError::new(
            format!("vec.remove: index {idx} out of bounds for length {}", vs.len()),
            span,
        ));
    }
    vs.remove(idx as usize);
    Ok(Value::Array(std::sync::Arc::new(vs)))
}

/// `vec.sort(v) -> [T]`.
pub(crate) fn vec_sort(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let mut vs = take_array_arg(args, 0, "vec.sort")?;
    vs.sort_by(|a, b| {
        let ta = a.type_name();
        let tb = b.type_name();
        ta.cmp(&tb).then_with(|| match (a, b) {
            (Value::Int(a), Value::Int(b)) => a.cmp(b),
            (Value::Float(a), Value::Float(b)) => {
                a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal)
            }
            (Value::Str(a), Value::Str(b)) => a.cmp(b),
            (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
            _ => std::cmp::Ordering::Equal,
        })
    });
    Ok(Value::Array(std::sync::Arc::new(vs)))
}

/// Compare two values by natural order (int < float < str < bool by tag,
/// then within-tag comparison). Used by `sort_key`.
fn cmp_value(a: &Value, b: &Value) -> std::cmp::Ordering {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => x.cmp(y),
        (Value::Float(x), Value::Float(y)) => x.partial_cmp(y).unwrap_or(std::cmp::Ordering::Equal),
        (Value::Str(x), Value::Str(y)) => x.cmp(y),
        (Value::Bool(x), Value::Bool(y)) => x.cmp(y),
        // Different tags: order by tag name for determinism.
        _ => a.type_name().cmp(&b.type_name()),
    }
}

/// Interpret a comparator's return value as an ordering: negative -> Less,
/// zero -> Equal, positive -> Greater. Accepts int, float, bool.
fn cmp_result(v: &Value) -> std::cmp::Ordering {
    match v {
        Value::Int(n) => n.cmp(&0),
        Value::Float(n) => n.partial_cmp(&0.0).unwrap_or(std::cmp::Ordering::Equal),
        Value::Bool(true) => std::cmp::Ordering::Greater,
        Value::Bool(false) => std::cmp::Ordering::Less,
        _ => std::cmp::Ordering::Equal,
    }
}

/// `vec.sort_by(v, cmp) -> [T]`.
pub(crate) fn vec_sort_by(
    interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let mut vs = take_array_arg(args, 0, "vec.sort_by")?;
    let cmp = expect_func(args, 1, "vec.sort_by")?;
    let err = std::cell::Cell::new(None as Option<EvalError>);
    vs.sort_by(
        |a, b| match interp.call(cmp.clone(), vec![a.clone(), b.clone()], span) {
            Ok(v) => cmp_result(&v),
            Err(e) => {
                err.set(Some(e));
                std::cmp::Ordering::Equal
            }
        },
    );
    if let Some(e) = err.take() {
        return Err(e);
    }
    Ok(Value::Array(std::sync::Arc::new(vs)))
}

/// `vec.sort_by_desc(v, cmp) -> [T]`.
pub(crate) fn vec_sort_by_desc(
    interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let mut vs = take_array_arg(args, 0, "vec.sort_by_desc")?;
    let cmp = expect_func(args, 1, "vec.sort_by_desc")?;
    let err = std::cell::Cell::new(None as Option<EvalError>);
    vs.sort_by(
        |a, b| match interp.call(cmp.clone(), vec![a.clone(), b.clone()], span) {
            Ok(v) => cmp_result(&v).reverse(),
            Err(e) => {
                err.set(Some(e));
                std::cmp::Ordering::Equal
            }
        },
    );
    if let Some(e) = err.take() {
        return Err(e);
    }
    Ok(Value::Array(std::sync::Arc::new(vs)))
}

/// `vec.sort_key(v, key) -> [T]`.
pub(crate) fn vec_sort_key(
    interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let mut vs = take_array_arg(args, 0, "vec.sort_key")?;
    let key = expect_func(args, 1, "vec.sort_key")?;
    let err = std::cell::Cell::new(None as Option<EvalError>);
    vs.sort_by(
        |a, b| match interp.call(key.clone(), vec![a.clone()], span) {
            Ok(ka) => match interp.call(key.clone(), vec![b.clone()], span) {
                Ok(kb) => cmp_value(&ka, &kb),
                Err(e) => {
                    err.set(Some(e));
                    std::cmp::Ordering::Equal
                }
            },
            Err(e) => {
                err.set(Some(e));
                std::cmp::Ordering::Equal
            }
        },
    );
    if let Some(e) = err.take() {
        return Err(e);
    }
    Ok(Value::Array(std::sync::Arc::new(vs)))
}

/// Convert a `CValue` returned from a C native into a Rust `Value`.
///
/// Handles INT, FLOAT, BOOL, STR, ARRAY, BYTES. Unsupported tags yield
/// `Value::None`.
fn cvalue_to_value(v: CValue) -> Value {
    if let Some(i) = v.as_i64() {
        return Value::Int(i);
    }
    if let Some(f) = v.as_f64() {
        return Value::Float(f);
    }
    if let Some(b) = v.as_bool() {
        return Value::Bool(b);
    }
    if let Some(s) = cvalue_to_string(v) {
        return Value::Str(s.into());
    }
    if let Some(ptr) = v.as_array_ptr() {
        let n = unsafe { zz_array_len(ptr) };
        let mut out = Vec::with_capacity(n.min(1_000_000));
        for i in 0..n.min(1_000_000) {
            let mut err: c_int = 0;
            let item = unsafe { zz_array_at(v, i, &mut err) };
            debug_assert_eq!(err, 0, "in-range array read must not set err");
            out.push(cvalue_to_value(item));
            unsafe { zz_value_release(item) };
        }
        return Value::Array(std::sync::Arc::new(out));
    }
    if let Some(bytes) = zz_native_rt::cabi::cvalue_to_bytes(v) {
        return Value::Bytes(Box::new(zz_runtime::BytesData::from_vec(bytes)));
    }
    Value::Option(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smoke() {
        // Trivial smoke test: conversions must not panic on unit values.
        let unit = CValue {
            tag: zz_native_rt::cabi::TAG_UNIT,
            _pad: 0,
            payload: 0,
        };
        let _ = cvalue_to_value(unit);
    }
}
