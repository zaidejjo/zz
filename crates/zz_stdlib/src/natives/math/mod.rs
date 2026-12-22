// std.math — VM libm natives for transcendentals.
//
// Every std.math function is implemented in Pure-ZZ under
// crates/zz_stdlib/zz/math/{scalar,int,stats,linalg,rounding,log,trig}.zz
// (reconciled into zz/math/mod.zz). Those pure-ZZ bodies remain the
// reference implementation and the fallback.
//
// The transcendentals below additionally get libm C twins (math.c) that
// call libm directly. The VM reaches them through thin FFI trampolines over
// `zz_native_rt::cabi::CValue` — the same calling convention the AOT C
// runtime uses — so VM and AOT share one libm call site and stay
// bit-identical.
//
// math.pow and math.abs are intentionally NOT VM natives:
//   - pow: Rust's f64::powf() diverges from exp(y * log(x)) by ~1 ulp;
//     keep pow on the pure-ZZ lowered body in both VM and AOT.
//   - abs: generic <T: Num + Ord>, returns int for int input;
//     fabs would change the type.
// See crates/zz_stdlib/zz/math/log.zz and crates/zz_stdlib/zz/math/scalar.zz.

use std::ffi::c_int;

use zz_native_rt::cabi::CValue;
use zz_runtime::{EvalError, Interp, NativeEntry, Span, Value};

extern "C" {
    fn zz_math_sin(x: CValue, err: *mut c_int) -> CValue;
    fn zz_math_cos(x: CValue, err: *mut c_int) -> CValue;
    fn zz_math_tan(x: CValue, err: *mut c_int) -> CValue;
    fn zz_math_asin(x: CValue, err: *mut c_int) -> CValue;
    fn zz_math_acos(x: CValue, err: *mut c_int) -> CValue;
    fn zz_math_atan(x: CValue, err: *mut c_int) -> CValue;
    fn zz_math_log(x: CValue, err: *mut c_int) -> CValue;
    fn zz_math_log10(x: CValue, err: *mut c_int) -> CValue;
    fn zz_math_exp(x: CValue, err: *mut c_int) -> CValue;
    fn zz_math_sqrt(x: CValue, err: *mut c_int) -> CValue;
    fn zz_math_floor(x: CValue, err: *mut c_int) -> CValue;
    fn zz_math_ceil(x: CValue, err: *mut c_int) -> CValue;
    fn zz_math_clamp(v: CValue, lo: CValue, hi: CValue, err: *mut c_int) -> CValue;
}

/// Call a unary `zz_math_*` C symbol and wrap its `CValue` result.
///
/// Non-float results (err set, or NaN for domain errors) are mirrored
/// from the C twin's `*err` into a VM `EvalError`.
fn math_call1(
    _interp: &mut Interp,
    f: unsafe extern "C" fn(CValue, *mut c_int) -> CValue,
    args: &mut Vec<Value>,
    span: Span,
    name: &str,
) -> Result<Value, EvalError> {
    let v = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new(format!("missing argument for {name}"), span))?;
    let x = match v.to_float() {
        Some(x) => x,
        None => return Ok(Value::Float(f64::NAN)),
    };
    let mut err: c_int = 0;
    let cv = unsafe { f(CValue::float(x), &mut err) };
    if err != 0 {
        return Err(EvalError::new(format!("{name}: domain error"), span));
    }
    match cv.as_f64() {
        Some(f) => Ok(Value::Float(f)),
        None => Ok(Value::Float(f64::NAN)),
    }
}

/// Call `zz_math_floor`/`zz_math_ceil` returning an Int.
fn math_call1_int(
    _interp: &mut Interp,
    f: unsafe extern "C" fn(CValue, *mut c_int) -> CValue,
    args: &mut Vec<Value>,
    span: Span,
    name: &str,
) -> Result<Value, EvalError> {
    let v = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new(format!("missing argument for {name}"), span))?;
    let x = match v.to_float() {
        Some(x) => x,
        None => return Ok(Value::Float(f64::NAN)),
    };
    let mut err: c_int = 0;
    let cv = unsafe { f(CValue::float(x), &mut err) };
    if err != 0 {
        return Err(EvalError::new(format!("{name}: domain error"), span));
    }
    match cv.as_f64() {
        Some(f) => Ok(Value::Int(f as i64)),
        None => Ok(Value::Float(f64::NAN)),
    }
}

/// Call `zz_math_clamp` returning a Float.
fn math_clamp_ffi(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let v = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument for math.clamp", span))?;
    let lo = args
        .get(1)
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument for math.clamp", span))?;
    let hi = args
        .get(2)
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument for math.clamp", span))?;
    let v = match v.to_float() {
        Some(x) => x,
        None => return Ok(Value::Float(f64::NAN)),
    };
    let lo = match lo.to_float() {
        Some(x) => x,
        None => return Ok(Value::Float(f64::NAN)),
    };
    let hi = match hi.to_float() {
        Some(x) => x,
        None => return Ok(Value::Float(f64::NAN)),
    };
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_math_clamp(
            CValue::float(v),
            CValue::float(lo),
            CValue::float(hi),
            &mut err,
        )
    };
    if err != 0 {
        return Err(EvalError::new("math.clamp: domain error", span));
    }
    match cv.as_f64() {
        Some(f) => Ok(Value::Float(f)),
        None => Ok(Value::Float(f64::NAN)),
    }
}

pub(crate) fn math_sin(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    math_call1(_interp, zz_math_sin, args, span, "math.sin")
}

pub(crate) fn math_cos(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    math_call1(_interp, zz_math_cos, args, span, "math.cos")
}

pub(crate) fn math_tan(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    math_call1(_interp, zz_math_tan, args, span, "math.tan")
}

pub(crate) fn math_asin(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    math_call1(_interp, zz_math_asin, args, span, "math.asin")
}

pub(crate) fn math_acos(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    math_call1(_interp, zz_math_acos, args, span, "math.acos")
}

pub(crate) fn math_atan(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    math_call1(_interp, zz_math_atan, args, span, "math.atan")
}

pub(crate) fn math_log(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    math_call1(_interp, zz_math_log, args, span, "math.log")
}

pub(crate) fn math_log10(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    math_call1(_interp, zz_math_log10, args, span, "math.log10")
}

pub(crate) fn math_exp(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    math_call1(_interp, zz_math_exp, args, span, "math.exp")
}

pub(crate) fn math_sqrt(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    math_call1(_interp, zz_math_sqrt, args, span, "math.sqrt")
}

pub(crate) fn math_floor(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    math_call1_int(_interp, zz_math_floor, args, span, "math.floor")
}

pub(crate) fn math_ceil(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    math_call1_int(_interp, zz_math_ceil, args, span, "math.ceil")
}

pub(crate) fn math_clamp(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    math_clamp_ffi(_interp, args, span)
}

/// All std.math native implementations registered for the VM.
pub(crate) const MATH_NATIVES: &[(&str, NativeEntry)] = &[
    // Only canonical `std.math.*` names: bare `math.*` spellings resolve
    // through the VM's canonical-std-alias lookup (`lookup_callable` in
    // eval/interp_helpers.rs) which rewrites bare names to their `std.*`
    // equivalent when a `std.*` native/signature exists.
    (
        "std.math.sin",
        NativeEntry {
            arity: 1,
            f: math_sin,
        },
    ),
    (
        "std.math.cos",
        NativeEntry {
            arity: 1,
            f: math_cos,
        },
    ),
    (
        "std.math.tan",
        NativeEntry {
            arity: 1,
            f: math_tan,
        },
    ),
    (
        "std.math.asin",
        NativeEntry {
            arity: 1,
            f: math_asin,
        },
    ),
    (
        "std.math.acos",
        NativeEntry {
            arity: 1,
            f: math_acos,
        },
    ),
    (
        "std.math.atan",
        NativeEntry {
            arity: 1,
            f: math_atan,
        },
    ),
    (
        "std.math.log",
        NativeEntry {
            arity: 1,
            f: math_log,
        },
    ),
    (
        "std.math.log10",
        NativeEntry {
            arity: 1,
            f: math_log10,
        },
    ),
    (
        "std.math.exp",
        NativeEntry {
            arity: 1,
            f: math_exp,
        },
    ),
    (
        "std.math.sqrt",
        NativeEntry {
            arity: 1,
            f: math_sqrt,
        },
    ),
    // std.math.pow is intentionally NOT a VM native: Rust's f64::powf()
    // diverges from exp(y * log(x)) by ~1 ulp (e.g. pow(8, 1/3)).
    // Keep pow on the pure-ZZ lowered body in both VM and AOT for bit-identity.
    (
        "std.math.floor",
        NativeEntry {
            arity: 1,
            f: math_floor,
        },
    ),
    (
        "std.math.ceil",
        NativeEntry {
            arity: 1,
            f: math_ceil,
        },
    ),
    (
        "std.math.clamp",
        NativeEntry {
            arity: 3,
            f: math_clamp,
        },
    ),
];
