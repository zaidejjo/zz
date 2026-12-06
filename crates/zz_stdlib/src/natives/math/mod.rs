// std.math — VM libm natives for transcendentals.
//
// Every std.math function is implemented in Pure-ZZ under
// crates/zz_stdlib/zz/math/{scalar,int,stats,linalg,rounding,log,trig}.zz
// (reconciled into zz/math/mod.zz). Those pure-ZZ bodies remain the
// reference implementation and the fallback.
//
// The transcendentals below additionally get Rust VM natives that call
// Rust's f64 methods, which delegate to the system libm — the same libm
// the AOT C twins (crates/zz_codegen_runtime/src/runtime/math.c) call.
// VM and AOT therefore produce bit-identical results for transcendentals.
//
// Libm C twins exist in math.c (zz_math_sin/cos/tan/asin/acos/atan/log/
// log10/exp) and are wired into `native_impl` in zz_stdlib_meta so the AOT
// lowerer emits raw libm calls on unboxed doubles.

use zz_runtime::{EvalError, Interp, NativeEntry, Span, Value};

macro_rules! math_unary {
    ($name:ident, $method:ident, $err_msg:expr) => {
        fn $name(
            _interp: &mut Interp,
            args: &mut Vec<Value>,
            span: Span,
        ) -> Result<Value, EvalError> {
            let v = args
                .first()
                .cloned()
                .ok_or_else(|| EvalError::new($err_msg, span))?;
            let x = match v.to_float() {
                Some(x) => x,
                None => return Ok(Value::Float(f64::NAN)),
            };
            Ok(Value::Float(x.$method()))
        }
    };
}

math_unary!(math_sin, sin, "missing argument for math.sin");
math_unary!(math_cos, cos, "missing argument for math.cos");
math_unary!(math_tan, tan, "missing argument for math.tan");
math_unary!(math_atan, atan, "missing argument for math.atan");
math_unary!(math_exp, exp, "missing argument for math.exp");

// asin/acos return NaN for |x| > 1, matching libm and the pure-ZZ bodies.
math_unary!(math_asin, asin, "missing argument for math.asin");
math_unary!(math_acos, acos, "missing argument for math.acos");

// log(x) = ln(x); returns NaN for x <= 0, matching libm.
math_unary!(math_log, ln, "missing argument for math.log");

// math.sqrt(x) → sqrt(x), matching libm sqrt (double → double).
math_unary!(math_sqrt, sqrt, "missing argument for math.sqrt");

// log10(x) = ln(x) / ln(10); returns NaN for x <= 0, matching libm.
fn math_log10(_interp: &mut Interp, args: &mut Vec<Value>, span: Span) -> Result<Value, EvalError> {
    let v = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument for math.log10", span))?;
    let x = match v.to_float() {
        Some(x) => x,
        None => return Ok(Value::Float(f64::NAN)),
    };
    Ok(Value::Float(x.ln() / 10_f64.ln()))
}

// math.pow(x, y) → x^y, matching libm pow (double, double → double).
fn math_pow(_interp: &mut Interp, args: &mut Vec<Value>, span: Span) -> Result<Value, EvalError> {
    let base = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument for math.pow", span))?;
    let exp = args
        .get(1)
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument for math.pow", span))?;
    let x = match base.to_float() {
        Some(x) => x,
        None => return Ok(Value::Float(f64::NAN)),
    };
    let y = match exp.to_float() {
        Some(y) => y,
        None => return Ok(Value::Float(f64::NAN)),
    };
    Ok(Value::Float(x.powf(y)))
}

// math.floor(x) → floor(x) as Int, matching libm floor (double → int64_t).
fn math_floor(_interp: &mut Interp, args: &mut Vec<Value>, span: Span) -> Result<Value, EvalError> {
    let v = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument for math.floor", span))?;
    let x = match v.to_float() {
        Some(x) => x,
        None => return Ok(Value::Float(f64::NAN)),
    };
    Ok(Value::Int(x.floor() as i64))
}

// math.ceil(x) → ceil(x) as Int, matching libm ceil (double → int64_t).
fn math_ceil(_interp: &mut Interp, args: &mut Vec<Value>, span: Span) -> Result<Value, EvalError> {
    let v = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument for math.ceil", span))?;
    let x = match v.to_float() {
        Some(x) => x,
        None => return Ok(Value::Float(f64::NAN)),
    };
    Ok(Value::Int(x.ceil() as i64))
}

// math.clamp(v, lo, hi) → clamp(v, lo, hi) as Float, matching libm fmin/fmax.
fn math_clamp(_interp: &mut Interp, args: &mut Vec<Value>, span: Span) -> Result<Value, EvalError> {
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
    Ok(Value::Float(v.clamp(lo, hi)))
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
    (
        "std.math.pow",
        NativeEntry {
            arity: 2,
            f: math_pow,
        },
    ),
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
