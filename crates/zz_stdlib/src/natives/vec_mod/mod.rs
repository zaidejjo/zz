use crate::natives::{expect_array, expect_func, expect_int, expect_str};
use zz_runtime::value::FlatData;
use zz_runtime::{EvalError, Interp, Span, Value};

/// `vec.len(v) -> int`.
pub(crate) fn vec_len(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let vs = expect_array(args, 0, "vec.len")?;
    Ok(Value::Int(vs.len() as i64))
}

/// `vec.pop(v) -> [T]`.
pub(crate) fn vec_pop(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let mut vs = take_array_arg(args, 0, "vec.pop")?;
    if vs.is_empty() {
        return Err(EvalError::new(
            "vec.pop: cannot pop from an empty array",
            _span,
        ));
    }
    vs.pop();
    Ok(Value::Array(std::sync::Arc::new(vs)))
}

/// `vec.reverse(v) -> [T]`.
pub(crate) fn vec_reverse(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let mut vs = take_array_arg(args, 0, "vec.reverse")?;
    vs.reverse();
    Ok(Value::Array(std::sync::Arc::new(vs)))
}

/// `vec.join(v, sep) -> str`.
///
/// Rust closure — no C twin exists (`zz_vec_join` is not in
/// `zz_codegen_runtime/src/runtime/`). Keep as-is.
pub(crate) fn vec_join(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let vs = expect_array(args, 0, "vec.join")?;
    let sep = expect_str(args, 1, "vec.join")?;
    // Display semantics so Options unwrap (`[.some("a")]` joins as `a`).
    let parts: Vec<String> = vs.iter().map(|v| v.to_display_string()).collect();
    Ok(Value::Str(parts.join(&sep).into()))
}

/// `vec.contains(v, x) -> bool`.
pub(crate) fn vec_contains(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let vs = expect_array(args, 0, "vec.contains")?;
    let x = args
        .get(1)
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument `x` for vec.contains", span))?;
    let found = vs.iter().any(|item| item == &x);
    Ok(Value::Bool(found))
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
            format!(
                "vec.insert: index {idx} out of bounds for length {}",
                vs.len()
            ),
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
            format!(
                "vec.remove: index {idx} out of bounds for length {}",
                vs.len()
            ),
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
