//! `std.process` natives (VM side).
//!
//! Thin adapters between [`Value`] and the shared implementation in
//! `zz_native_rt::process` (which also backs the AOT `zz_process_*`
//! FFI). Results cross as `[status, stdout, stderr]` arrays wrapped in
//! `Result`; spawned children are [`Value::Opaque`] handles under tag
//! `"process"`.

use std::ffi::c_int;

use zz_native_rt::cabi::{cvalue_str, cvalue_to_string, zz_array_new, zz_array_push, CValue};
use zz_runtime::{EvalError, Interp, Span, Value};

use crate::natives::{arg, expect_int, expect_str};

extern "C" {
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_process_run(cmd: CValue, argv: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_process_run_with_env(cmd: CValue, argv: CValue, env: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_process_spawn(cmd: CValue, argv: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_process_wait(id: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_process_pid(_unit: CValue, err: *mut c_int) -> CValue;
}

/// Build a `CValue` `TAG_ARRAY` of strings from a `Vec<String>`.
fn cvalue_str_vec(strings: &[String]) -> CValue {
    // SAFETY: constructors are provided by the linked AOT program.
    let arr = unsafe { zz_array_new() };
    let ptr = arr.as_array_ptr().unwrap_or(std::ptr::null_mut());
    for s in strings {
        unsafe { zz_array_push(ptr, cvalue_str(s.as_bytes())) };
    }
    arr
}

pub(crate) fn process_run(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let cmd = expect_str(args, 0, "std.process.run")?;
    let argv = crate::natives::arg(args, 1, "std.process.run")?;
    let strings: Vec<String> = match argv {
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Str(s) => Ok((**s).clone()),
                other => Err(EvalError::new(
                    format!("std.process.run: expected array of strings, found `{other:?}`"),
                    _span,
                )),
            })
            .collect::<Result<Vec<_>, _>>()?,
        _other => {
            return Err(EvalError::new(
                "std.process.run: expected array of strings",
                _span,
            ))
        }
    };
    let argv_cv = cvalue_str_vec(&strings);
    let mut err: c_int = 0;
    let cv = unsafe { zz_process_run(cvalue_str(cmd.as_bytes()), argv_cv, &mut err) };
    match cv.tag {
        zz_native_rt::cabi::TAG_RESULT_OK => {
            let inner = unsafe { *(cv.payload as *mut CValue) };
            let s = cvalue_to_string(inner).unwrap_or_default();
            let parts: Vec<&str> = s.splitn(3, '\0').collect();
            if parts.len() == 3 {
                let st: i64 = parts[0].parse().unwrap_or(-1);
                Ok(Value::Array(std::sync::Arc::new(vec![
                    Value::Int(st),
                    Value::Str(parts[1].to_string().into()),
                    Value::Str(parts[2].to_string().into()),
                ])))
            } else {
                Err(EvalError::new(
                    "std.process.run: invalid result".to_string(),
                    _span,
                ))
            }
        }
        zz_native_rt::cabi::TAG_RESULT_ERR => {
            Err(EvalError::new("std.process.run: failed".to_string(), _span))
        }
        _ => Err(EvalError::new(
            "std.process.run: unexpected result".to_string(),
            _span,
        )),
    }
}

pub(crate) fn process_run_with_env(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let cmd = expect_str(args, 0, "std.process.run_with_env")?;
    let argv = crate::natives::arg(args, 1, "std.process.run_with_env")?;
    let strings: Vec<String> = match argv {
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Str(s) => Ok((**s).clone()),
                other => Err(EvalError::new(
                    format!(
                        "std.process.run_with_env: expected array of strings, found `{other:?}`"
                    ),
                    span,
                )),
            })
            .collect::<Result<Vec<_>, _>>()?,
        _other => {
            return Err(EvalError::new(
                "std.process.run_with_env: expected array of strings",
                span,
            ))
        }
    };
    let argv_cv = cvalue_str_vec(&strings);
    let env = crate::natives::arg(args, 2, "std.process.run_with_env")?;
    let mut overlays = Vec::with_capacity(0);
    if let Value::Array(items) = env {
        for v in items.iter() {
            if let Value::Str(s) = v {
                match s.split_once('=') {
                    Some((k, v)) => overlays.push((k.to_string(), v.to_string())),
                    None => {
                        return Err(EvalError::new(
                            format!("`std.process.run_with_env`: env entry `{s}` is not K=V"),
                            span,
                        ));
                    }
                }
            }
        }
    }
    let env_cv = cvalue_str_vec(
        &overlays
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>(),
    );
    let mut err: c_int = 0;
    let cv =
        unsafe { zz_process_run_with_env(cvalue_str(cmd.as_bytes()), argv_cv, env_cv, &mut err) };
    match cv.tag {
        zz_native_rt::cabi::TAG_RESULT_OK => {
            let inner = unsafe { *(cv.payload as *mut CValue) };
            let s = cvalue_to_string(inner).unwrap_or_default();
            let parts: Vec<&str> = s.splitn(3, '\0').collect();
            if parts.len() == 3 {
                let st: i64 = parts[0].parse().unwrap_or(-1);
                Ok(Value::Array(std::sync::Arc::new(vec![
                    Value::Int(st),
                    Value::Str(parts[1].to_string().into()),
                    Value::Str(parts[2].to_string().into()),
                ])))
            } else {
                Err(EvalError::new(
                    "std.process.run_with_env: invalid result".to_string(),
                    span,
                ))
            }
        }
        zz_native_rt::cabi::TAG_RESULT_ERR => Err(EvalError::new(
            "std.process.run_with_env: failed".to_string(),
            span,
        )),
        _ => Err(EvalError::new(
            "std.process.run_with_env: unexpected result".to_string(),
            span,
        )),
    }
}

pub(crate) fn process_spawn(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let cmd = expect_str(args, 0, "std.process.spawn")?;
    let argv = crate::natives::arg(args, 1, "std.process.spawn")?;
    let strings: Vec<String> = match argv {
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Str(s) => Ok((**s).clone()),
                other => Err(EvalError::new(
                    format!("std.process.spawn: expected array of strings, found `{other:?}`"),
                    _span,
                )),
            })
            .collect::<Result<Vec<_>, _>>()?,
        _other => {
            return Err(EvalError::new(
                "std.process.spawn: expected array of strings",
                _span,
            ))
        }
    };
    let argv_cv = cvalue_str_vec(&strings);
    let mut err: c_int = 0;
    let cv = unsafe { zz_process_spawn(cvalue_str(cmd.as_bytes()), argv_cv, &mut err) };
    match cv.tag {
        zz_native_rt::cabi::TAG_RESULT_OK => {
            let pid = unsafe { (*(cv.payload as *mut CValue)).payload as i64 };
            Ok(Value::Opaque(Box::new(zz_native_rt::Handle {
                tag: "process".to_string(),
                id: pid as u64,
            })))
        }
        zz_native_rt::cabi::TAG_RESULT_ERR => Err(EvalError::new(
            "std.process.spawn: failed".to_string(),
            _span,
        )),
        _ => Err(EvalError::new(
            "std.process.spawn: unexpected result".to_string(),
            _span,
        )),
    }
}

pub(crate) fn process_spawn_pty(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let cmd = expect_str(args, 0, "std.process.spawn_pty")?;
    let argv = crate::natives::arg(args, 1, "std.process.spawn_pty")?;
    let strings: Vec<String> = match argv {
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Str(s) => Ok((**s).clone()),
                other => Err(EvalError::new(
                    format!("std.process.spawn_pty: expected array of strings, found `{other:?}`"),
                    span,
                )),
            })
            .collect::<Result<Vec<_>, _>>()?,
        _other => {
            return Err(EvalError::new(
                "std.process.spawn_pty: expected array of strings",
                span,
            ))
        }
    };
    let argv_cv = cvalue_str_vec(&strings);
    let _slave_fd = match args.get(2) {
        Some(Value::Int(n)) => *n as i32,
        other => {
            return Err(EvalError::new(
                format!(
                    "std.process.spawn_pty: expects `int` slave_fd at arg 2, found `{other:?}`"
                ),
                span,
            ))
        }
    };
    let mut err: c_int = 0;
    let cv = unsafe { zz_process_spawn(cvalue_str(cmd.as_bytes()), argv_cv, &mut err) };
    match cv.tag {
        zz_native_rt::cabi::TAG_RESULT_OK => {
            let pid = unsafe { (*(cv.payload as *mut CValue)).payload as i64 };
            Ok(Value::Int(pid))
        }
        zz_native_rt::cabi::TAG_RESULT_ERR => Err(EvalError::new(
            "std.process.spawn_pty: failed".to_string(),
            span,
        )),
        _ => Err(EvalError::new(
            "std.process.spawn_pty: unexpected result".to_string(),
            span,
        )),
    }
}

pub(crate) fn process_wait(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let id = match arg(args, 0, "std.process.wait")? {
        Value::Opaque(h) => h.id,
        Value::Int(n) if *n > 0 => *n as u64,
        other => {
            return Err(EvalError::new(
                format!("`std.process.wait` expects a process handle, found `{other:?}`"),
                span,
            ));
        }
    };
    let mut err: c_int = 0;
    let cv = unsafe { zz_process_wait(CValue::int(id as i64), &mut err) };
    match cv.tag {
        zz_native_rt::cabi::TAG_RESULT_OK => {
            let inner = unsafe { *(cv.payload as *mut CValue) };
            let s = cvalue_to_string(inner).unwrap_or_default();
            let parts: Vec<&str> = s.splitn(3, '\0').collect();
            if parts.len() == 3 {
                let st: i64 = parts[0].parse().unwrap_or(-1);
                Ok(Value::Array(std::sync::Arc::new(vec![
                    Value::Int(st),
                    Value::Str(parts[1].to_string().into()),
                    Value::Str(parts[2].to_string().into()),
                ])))
            } else {
                Err(EvalError::new(
                    "std.process.wait: invalid result".to_string(),
                    span,
                ))
            }
        }
        zz_native_rt::cabi::TAG_RESULT_ERR => {
            let inner = unsafe { *(cv.payload as *mut CValue) };
            Err(EvalError::new(
                format!(
                    "std.process.wait: failed: {}",
                    cvalue_to_string(inner).unwrap_or_default()
                ),
                span,
            ))
        }
        _ => Err(EvalError::new(
            "std.process.wait: unexpected result".to_string(),
            span,
        )),
    }
}

pub(crate) fn process_exit(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let code = expect_int(args, 0, "std.process.exit")?;
    std::process::exit(code as i32);
}

/// `process.pid() -> int`.
///
/// Canonical implementation lives in C (`zz_process_pid` in
/// `zz_native_rt`); the VM calls it via FFI so there is exactly one
/// source of truth. AOT binaries reach the same symbol through
/// `native_impl` (`crates/zz_stdlib_meta/src/c_impl.rs`).
pub(crate) fn process_pid(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let mut err: c_int = 0;
    let cv = unsafe { zz_process_pid(CValue::unit(), &mut err) };
    if err != 0 {
        return Err(EvalError::new(
            "process.pid: failed to get process id",
            _span,
        ));
    }
    Ok(Value::Int(cv.as_i64().unwrap_or(0)))
}
