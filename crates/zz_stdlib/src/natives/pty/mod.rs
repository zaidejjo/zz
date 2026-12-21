//! `std.pty` natives (VM side).
//!
//! Thin adapters between [`Value`] and the shared implementation in
//! `zz_native_rt::pty` (which also backs the AOT `zz_pty_*` FFI). Fallible
//! ops surface as `Result<_, str>` so non-tty fds degrade gracefully;
//! `isatty` is total.

use std::ffi::c_int;

use zz_native_rt::cabi::{cvalue_to_string, CValue};
use zz_runtime::{EvalError, Interp, Span, Value};

extern "C" {
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_pty_open(_unit: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_pty_read(fd: CValue, n: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_pty_write(fd: CValue, data: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_pty_ptsname(fd: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_pty_grantpt(fd: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_pty_unlockpt(fd: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_pty_set_winsz(fd: CValue, cols: CValue, rows: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_pty_isatty(fd: CValue, err: *mut c_int) -> CValue;
}

pub(crate) fn pty_open(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let mut err: c_int = 0;
    let cv = unsafe { zz_pty_open(CValue::unit(), &mut err) };
    if err != 0 {
        return Err(EvalError::new("std.pty.open: failed", _span));
    }
    // payload points to boxed (fd, path) string pair.
    let pair = cvalue_to_string(cv).unwrap_or_default();
    let parts: Vec<&str> = pair.splitn(2, '\0').collect();
    if parts.len() == 2 {
        Ok(Value::Array(std::sync::Arc::new(vec![
            Value::Int(parts[0].parse::<i64>().unwrap_or(-1)),
            Value::Str(parts[1].to_string().into()),
        ])))
    } else {
        Err(EvalError::new(
            "std.pty.open: invalid result".to_string(),
            _span,
        ))
    }
}

pub(crate) fn pty_read(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let fd = match args.first() {
        Some(Value::Int(fd)) => *fd as i32,
        other => {
            return Err(EvalError::new(
                format!("std.pty.read: expects `int` fd, found `{other:?}`"),
                span,
            ))
        }
    };
    let n = match args.get(1) {
        Some(Value::Int(n)) => *n as usize,
        other => {
            return Err(EvalError::new(
                format!("std.pty.read: expects `int` n, found `{other:?}`"),
                span,
            ))
        }
    };
    let mut err: c_int = 0;
    let cv = unsafe { zz_pty_read(CValue::int(fd as i64), CValue::int(n as i64), &mut err) };
    if err != 0 {
        return Err(EvalError::new("std.pty.read: failed", span));
    }
    Ok(Value::Str(cvalue_to_string(cv).unwrap_or_default().into()))
}

pub(crate) fn pty_write(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let fd = match args.first() {
        Some(Value::Int(fd)) => *fd as i32,
        other => {
            return Err(EvalError::new(
                format!("std.pty.write: expects `int` fd, found `{other:?}`"),
                span,
            ))
        }
    };
    let data = match args.get(1) {
        Some(Value::Str(s)) => s.as_bytes(),
        Some(Value::Bytes(b)) => b.as_slice(),
        other => {
            return Err(EvalError::new(
                format!("std.pty.write: expects `str` or bytes, found `{other:?}`"),
                span,
            ))
        }
    };
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_pty_write(
            CValue::int(fd as i64),
            zz_native_rt::cabi::cvalue_bytes(data),
            &mut err,
        )
    };
    if err != 0 {
        return Err(EvalError::new("std.pty.write: failed", span));
    }
    Ok(Value::Int(cv.as_i64().unwrap_or(0)))
}

pub(crate) fn pty_ptsname(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let fd = match args.first() {
        Some(Value::Int(fd)) => *fd as i32,
        other => {
            return Err(EvalError::new(
                format!("std.pty.ptsname: expects `int` fd, found `{other:?}`"),
                span,
            ))
        }
    };
    let mut err: c_int = 0;
    let cv = unsafe { zz_pty_ptsname(CValue::int(fd as i64), &mut err) };
    if err != 0 {
        return Err(EvalError::new("std.pty.ptsname: failed", span));
    }
    Ok(Value::Str(cvalue_to_string(cv).unwrap_or_default().into()))
}

pub(crate) fn pty_grantpt(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let fd = match args.first() {
        Some(Value::Int(fd)) => *fd as i32,
        other => {
            return Err(EvalError::new(
                format!("std.pty.grantpt: expects `int` fd, found `{other:?}`"),
                span,
            ))
        }
    };
    let mut err: c_int = 0;
    let _cv = unsafe { zz_pty_grantpt(CValue::int(fd as i64), &mut err) };
    if err != 0 {
        return Err(EvalError::new("std.pty.grantpt: failed", span));
    }
    Ok(Value::Unit)
}

pub(crate) fn pty_unlockpt(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let fd = match args.first() {
        Some(Value::Int(fd)) => *fd as i32,
        other => {
            return Err(EvalError::new(
                format!("std.pty.unlockpt: expects `int` fd, found `{other:?}`"),
                span,
            ))
        }
    };
    let mut err: c_int = 0;
    let _cv = unsafe { zz_pty_unlockpt(CValue::int(fd as i64), &mut err) };
    if err != 0 {
        return Err(EvalError::new("std.pty.unlockpt: failed", span));
    }
    Ok(Value::Unit)
}

pub(crate) fn pty_set_winsz(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let fd = match args.first() {
        Some(Value::Int(fd)) => *fd as i32,
        other => {
            return Err(EvalError::new(
                format!("std.pty.set_winsz: expects `int` fd, found `{other:?}`"),
                span,
            ))
        }
    };
    let cols = match args.get(1) {
        Some(Value::Int(cols)) => *cols,
        other => {
            return Err(EvalError::new(
                format!("std.pty.set_winsz: expects `int` cols, found `{other:?}`"),
                span,
            ))
        }
    };
    let rows = match args.get(2) {
        Some(Value::Int(rows)) => *rows,
        other => {
            return Err(EvalError::new(
                format!("std.pty.set_winsz: expects `int` rows, found `{other:?}`"),
                span,
            ))
        }
    };
    let mut err: c_int = 0;
    let _cv = unsafe {
        zz_pty_set_winsz(
            CValue::int(fd as i64),
            CValue::int(cols),
            CValue::int(rows),
            &mut err,
        )
    };
    if err != 0 {
        return Err(EvalError::new("std.pty.set_winsz: failed", span));
    }
    Ok(Value::Unit)
}

pub(crate) fn pty_isatty(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let fd = match args.first() {
        Some(Value::Int(fd)) => *fd as i32,
        other => {
            return Err(EvalError::new(
                format!("std.pty.isatty: expects `int` fd, found `{other:?}`"),
                span,
            ))
        }
    };
    let mut err: c_int = 0;
    let cv = unsafe { zz_pty_isatty(CValue::int(fd as i64), &mut err) };
    if err != 0 {
        return Ok(Value::Bool(false));
    }
    Ok(Value::Bool(cv.payload != 0))
}
