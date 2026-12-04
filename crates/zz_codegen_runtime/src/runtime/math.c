// ZZ native runtime — libm fast-path for `std.math` transcendentals.
//
// Each native mirrors the pure-ZZ body in crates/zz_stdlib/zz/math/:
//   sin/cos/tan/asin/acos/atan  → trig.zz
//   log/log10/exp               → log.zz
//
// The pure-ZZ bodies remain the VM implementation and AOT fallback; these
// C twins are only reached when `try_emit_math_native_raw` fires (raw
// `double` args in AOT, no green/yield context).

#include <math.h>   // sin, cos, tan, asin, acos, atan, log, log10, exp

// Domain-error helper: libm sets errno on domain/pole errors; mirror that
// into ZZ's `*err` so callers can distinguish "computed NaN" from "error".
static void math_domain_err(int *err, int code) {
    if (err) *err = code;
}

// math.sin(x) → sin(x)
zz_value zz_math_sin(zz_value x, int *err) {
    (void)err;
    return zz_float(sin(zz_val_to_double(x)));
}

// math.cos(x) → cos(x)
zz_value zz_math_cos(zz_value x, int *err) {
    (void)err;
    return zz_float(cos(zz_val_to_double(x)));
}

// math.tan(x) → tan(x)
zz_value zz_math_tan(zz_value x, int *err) {
    (void)err;
    return zz_float(tan(zz_val_to_double(x)));
}

// math.asin(x) → asin(x), domain [-1, 1]
zz_value zz_math_asin(zz_value x, int *err) {
    double v = zz_val_to_double(x);
    if (v < -1.0 || v > 1.0) {
        math_domain_err(err, 1);
        return zz_float(0.0 / 0.0); // NaN
    }
    return zz_float(asin(v));
}

// math.acos(x) → acos(x), domain [-1, 1]
zz_value zz_math_acos(zz_value x, int *err) {
    double v = zz_val_to_double(x);
    if (v < -1.0 || v > 1.0) {
        math_domain_err(err, 1);
        return zz_float(0.0 / 0.0); // NaN
    }
    return zz_float(acos(v));
}

// math.atan(x) → atan(x)
zz_value zz_math_atan(zz_value x, int *err) {
    (void)err;
    return zz_float(atan(zz_val_to_double(x)));
}

// math.log(x) → log(x), domain (0, ∞)
zz_value zz_math_log(zz_value x, int *err) {
    double v = zz_val_to_double(x);
    if (v <= 0.0) {
        math_domain_err(err, 1);
        return zz_float(0.0 / 0.0); // NaN
    }
    return zz_float(log(v));
}

// math.log10(x) → log10(x), domain (0, ∞)
zz_value zz_math_log10(zz_value x, int *err) {
    double v = zz_val_to_double(x);
    if (v <= 0.0) {
        math_domain_err(err, 1);
        return zz_float(0.0 / 0.0); // NaN
    }
    return zz_float(log10(v));
}

// math.exp(x) → exp(x)
zz_value zz_math_exp(zz_value x, int *err) {
    (void)err;
    return zz_float(exp(zz_val_to_double(x)));
}

// math.sqrt(x) → sqrt(x), domain [0, ∞)
zz_value zz_math_sqrt(zz_value x, int *err) {
    double v = zz_val_to_double(x);
    if (v < 0.0) {
        math_domain_err(err, 1);
        return zz_float(0.0 / 0.0); // NaN
    }
    return zz_float(sqrt(v));
}

// math.pow(x, y) → x^y
zz_value zz_math_pow(zz_value x, zz_value y, int *err) {
    (void)err;
    double base = zz_val_to_double(x);
    double exp = zz_val_to_double(y);
    return zz_float(pow(base, exp));
}

// math.abs(x) → |x|, matching libm fabs for float input.
zz_value zz_math_abs(zz_value x, int *err) {
    (void)err;
    return zz_float(fabs(zz_val_to_double(x)));
}

// math.floor(x) → floor(x), returns Int in ZZ (double in C twin).
zz_value zz_math_floor(zz_value x, int *err) {
    (void)err;
    return zz_float(floor(zz_val_to_double(x)));
}

// math.ceil(x) → ceil(x), returns Int in ZZ (double in C twin).
zz_value zz_math_ceil(zz_value x, int *err) {
    (void)err;
    return zz_float(ceil(zz_val_to_double(x)));
}

// math.clamp(v, lo, hi) → clamp(v, lo, hi), returns double.
zz_value zz_math_clamp(zz_value v, zz_value lo, zz_value hi, int *err) {
    (void)err;
    double dv = zz_val_to_double(v);
    double dlo = zz_val_to_double(lo);
    double dhi = zz_val_to_double(hi);
    return zz_float(dv < dlo ? dlo : (dv > dhi ? dhi : dv));
}
