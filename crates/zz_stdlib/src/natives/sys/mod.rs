//! `std.sys` natives (VM side).
//!
//! Thin adapters between [`Value`] and the shared implementation in
//! `zz_native_rt::sys` (which also backs the AOT `zz_sys_*` FFI). All
//! queries are infallible from ZZ's perspective (empty string / fallback
//! values instead of errors).

use std::ffi::c_int;

use zz_native_rt::cabi::{cvalue_to_string, CValue};
use zz_runtime::{EvalError, Interp, Span, Value};

extern "C" {
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_sys_os(_unit: CValue, err: *mut c_int) -> CValue;
}

/// `std.sys.os() -> str`.
///
/// Canonical implementation lives in C (`zz_sys_os` in
/// `zz_native_rt`); the VM calls it via FFI so there is exactly one
/// source of truth. AOT binaries reach the same symbol through
/// `native_impl` (`crates/zz_stdlib_meta/src/c_impl.rs`).
pub(crate) fn sys_os(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let mut err: c_int = 0;
    let cv = unsafe { zz_sys_os(CValue::unit(), &mut err) };
    if err != 0 {
        return Err(EvalError::new("std.sys.os: failed to get OS", _span));
    }
    let s = cvalue_to_string(cv).unwrap_or_default();
    Ok(Value::Str(s.into()))
}
extern "C" {
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_sys_arch(_unit: CValue, err: *mut c_int) -> CValue;
}

/// `std.sys.arch() -> str`.
///
/// Canonical implementation lives in C (`zz_sys_arch` in
/// `zz_native_rt`); the VM calls it via FFI so there is exactly one
/// source of truth. AOT binaries reach the same symbol through
/// `native_impl` (`crates/zz_stdlib_meta/src/c_impl.rs`).
pub(crate) fn sys_arch(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let mut err: c_int = 0;
    let cv = unsafe { zz_sys_arch(CValue::unit(), &mut err) };
    if err != 0 {
        return Err(EvalError::new("std.sys.arch: failed to get arch", _span));
    }
    let s = cvalue_to_string(cv).unwrap_or_default();
    Ok(Value::Str(s.into()))
}
extern "C" {
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_sys_cpu_count(_unit: CValue, err: *mut c_int) -> CValue;
}

/// `std.sys.cpu_count() -> int`.
///
/// Canonical implementation lives in C (`zz_sys_cpu_count` in
/// `zz_native_rt`); the VM calls it via FFI so there is exactly one
/// source of truth. AOT binaries reach the same symbol through
/// `native_impl` (`crates/zz_stdlib_meta/src/c_impl.rs`).
pub(crate) fn sys_cpu_count(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let mut err: c_int = 0;
    let cv = unsafe { zz_sys_cpu_count(CValue::unit(), &mut err) };
    if err != 0 {
        return Err(EvalError::new(
            "std.sys.cpu_count: failed to get cpu count",
            _span,
        ));
    }
    Ok(Value::Int(cv.as_i64().unwrap_or(0)))
}

extern "C" {
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_sys_hostname(_unit: CValue, err: *mut c_int) -> CValue;
}

/// `std.sys.hostname() -> str`.
///
/// Canonical implementation lives in C (`zz_sys_hostname` in
/// `zz_native_rt`); the VM calls it via FFI so there is exactly one
/// source of truth. AOT binaries reach the same symbol through
/// `native_impl` (`crates/zz_stdlib_meta/src/c_impl.rs`).
pub(crate) fn sys_hostname(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let mut err: c_int = 0;
    let cv = unsafe { zz_sys_hostname(CValue::unit(), &mut err) };
    if err != 0 {
        return Err(EvalError::new(
            "std.sys.hostname: failed to get hostname",
            _span,
        ));
    }
    let s = cvalue_to_string(cv).unwrap_or_default();
    Ok(Value::Str(s.into()))
}

extern "C" {
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_sys_total_mem(_unit: CValue, err: *mut c_int) -> CValue;
}

/// `std.sys.total_mem() -> int` (bytes).
///
/// Canonical implementation lives in C (`zz_sys_total_mem` in
/// `zz_native_rt`); the VM calls it via FFI so there is exactly one
/// source of truth. AOT binaries reach the same symbol through
/// `native_impl` (`crates/zz_stdlib_meta/src/c_impl.rs`).
pub(crate) fn sys_total_mem(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let mut err: c_int = 0;
    let cv = unsafe { zz_sys_total_mem(CValue::unit(), &mut err) };
    if err != 0 {
        return Err(EvalError::new(
            "std.sys.total_mem: failed to get total memory",
            _span,
        ));
    }
    Ok(Value::Int(cv.as_i64().unwrap_or(0)))
}

extern "C" {
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_sys_avail_mem(_unit: CValue, err: *mut c_int) -> CValue;
}

/// `std.sys.avail_mem() -> int` (bytes).
///
/// Canonical implementation lives in C (`zz_sys_avail_mem` in
/// `zz_native_rt`); the VM calls it via FFI so there is exactly one
/// source of truth. AOT binaries reach the same symbol through
/// `native_impl` (`crates/zz_stdlib_meta/src/c_impl.rs`).
pub(crate) fn sys_avail_mem(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let mut err: c_int = 0;
    let cv = unsafe { zz_sys_avail_mem(CValue::unit(), &mut err) };
    if err != 0 {
        return Err(EvalError::new(
            "std.sys.avail_mem: failed to get available memory",
            _span,
        ));
    }
    Ok(Value::Int(cv.as_i64().unwrap_or(0)))
}
