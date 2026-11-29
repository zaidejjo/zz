// std.math — pure-ZZ implementations.
//
// Every std.math function (abs, signum, sin/cos/tan/asin/acos/atan,
// log/log10/exp, sqrt, pow, round/floor/ceil/trunc, gcd/lcm/factorial/isqrt,
// sum/product, min/max, dot_product/magnitude/matrix_mul, mean/median, random,
// is_nan/is_inf, ...) is implemented in Pure-ZZ under
// crates/zz_stdlib/zz/math/{scalar,int,stats,linalg,rounding,log,trig}.zz
// (reconciled into zz/math/mod.zz).
//
// There are NO Rust native bodies for std.math functions, and NO
// `libzz_stdlib.a` symbol exists for them. This file intentionally contains
// only this note.
//
// The VM interprets the pure-ZZ bodies. The AOT codegen lowers them to C
// directly (no `native_impl` entry, no C twin required), so math calls emit
// calls to the lowered `zz_fn_math_*` functions.
//
// Libm C twins exist in crates/zz_codegen_runtime/src/runtime/math.c
// (zz_math_sin/cos/tan/asin/acos/atan/log/log10/exp) but are intentionally
// NOT wired into `native_impl` yet: activating them unilaterally would make
// AOT use libm while the VM uses pure-ZZ Taylor bodies, breaking bit-identity
// (~1 ulp). Wire them once VM-side libm natives are added so both engines
// compute identically.
