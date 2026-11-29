// ZZ native runtime — libm fast-path for `std.math` transcendentals.
//
// These C twins back the AOT lowering fast-path
// (`try_emit_math_native_raw` in `zz_lower/src/expr.rs`). Each takes an
// unboxed-ish `zz_value` argument, calls the corresponding libm function,
// and returns a boxed `zz_float`. Domain errors (e.g. `log(-1)`, `asin(2)`)
// propagate libm's NaN result; `*err` is set non-zero on hard failures.
//
// The pure-ZZ bodies in `crates/zz_stdlib/zz/math/{log,trig}.zz` remain the
// VM implementation and the AOT fallback whenever the fast-path does not
// fire (non-scalar args, green/yield contexts).

#ifndef ZZ_RUNTIME_MATH_H
#define ZZ_RUNTIME_MATH_H

#include "core.h"

#ifdef __cplusplus
extern "C" {
#endif

// Unary transcendentals: double → double.
zz_value zz_math_sin(zz_value x, int *err);
zz_value zz_math_cos(zz_value x, int *err);
zz_value zz_math_tan(zz_value x, int *err);
zz_value zz_math_asin(zz_value x, int *err);
zz_value zz_math_acos(zz_value x, int *err);
zz_value zz_math_atan(zz_value x, int *err);
zz_value zz_math_log(zz_value x, int *err);
zz_value zz_math_log10(zz_value x, int *err);
zz_value zz_math_exp(zz_value x, int *err);
zz_value zz_math_sqrt(zz_value x, int *err);
zz_value zz_math_pow(zz_value x, zz_value y, int *err);
zz_value zz_math_abs(zz_value x, int *err);
zz_value zz_math_floor(zz_value x, int *err);
zz_value zz_math_ceil(zz_value x, int *err);
zz_value zz_math_clamp(zz_value x, zz_value lo, zz_value hi, int *err);

#ifdef __cplusplus
}
#endif

#endif // ZZ_RUNTIME_MATH_H
