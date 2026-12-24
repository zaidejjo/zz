//! `std.pty` natives (VM side).
//!
//! Thin adapters between [`Value`] and the shared implementation in
//! `zz_native_rt::pty` (which also backs the AOT `zz_pty_*` FFI). Fallible
//! ops surface as `Result<_, str>` so non-tty fds degrade gracefully;
//! `isatty` is total.

use std::ffi::c_int;

use zz_native_rt::cabi::{cvalue_to_string, zz_array_at, zz_array_len, zz_value_release, CValue};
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
    span: Span,
) -> Result<Value, EvalError> {
    let mut _err: std::ffi::c_int = 0;
    let cv = unsafe { zz_pty_open(CValue::unit(), &mut _err) };
    // `cv` is a Result variant: ZZ_RESULT_OK holds the [master_fd, slave_fd] array.
    match cv.tag {
        zz_native_rt::cabi::TAG_RESULT_OK => {
            let pair = cvalue_to_array_strings(cv, span)?;
            if pair.len() == 2 {
                Ok(Value::Result(Box::new(Ok(Value::Array(
                    std::sync::Arc::new(vec![
                        Value::Int(pair[0].parse::<i64>().unwrap_or(-1)),
                        Value::Int(pair[1].parse::<i64>().unwrap_or(-1)),
                    ]),
                )))))
            } else {
                Err(EvalError::new(
                    "std.pty.open: invalid result".to_string(),
                    span,
                ))
            }
        }
        zz_native_rt::cabi::TAG_RESULT_ERR => {
            let inner = unsafe { *(cv.payload as *mut CValue) };
            Err(EvalError::new(
                format!(
                    "std.pty.open: failed: {}",
                    cvalue_to_string(inner).unwrap_or_default()
                ),
                span,
            ))
        }
        _ => Err(EvalError::new(
            "std.pty.open: unexpected result".to_string(),
            span,
        )),
    }
}

fn cvalue_to_array_strings(cv: CValue, _span: Span) -> Result<Vec<String>, EvalError> {
    let inner = unsafe { *(cv.payload as *mut CValue) };
    let n = unsafe { zz_array_len(inner.as_array_ptr().unwrap_or(std::ptr::null_mut())) };
    let mut out = Vec::with_capacity(n.min(1_000_000));
    for i in 0..n.min(1_000_000) {
        let mut err: c_int = 0;
        let item = unsafe { zz_array_at(inner, i, &mut err) };
        debug_assert_eq!(err, 0, "in-range array read must not set err");
        let s = cvalue_to_string(item).unwrap_or_default();
        unsafe { zz_value_release(item) };
        out.push(s);
    }
    Ok(out)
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
    let mut _err: std::ffi::c_int = 0;
    let cv = unsafe { zz_pty_read(CValue::int(fd as i64), CValue::int(n as i64), &mut _err) };
    match cv.tag {
        zz_native_rt::cabi::TAG_RESULT_OK => {
            let inner = unsafe { *(cv.payload as *mut CValue) };
            Ok(Value::Str(
                cvalue_to_string(inner).unwrap_or_default().into(),
            ))
        }
        zz_native_rt::cabi::TAG_RESULT_ERR => {
            let inner = unsafe { *(cv.payload as *mut CValue) };
            Ok(Value::Result(Box::new(Err(Value::Str(
                cvalue_to_string(inner).unwrap_or_default().into(),
            )))))
        }
        _ => Err(EvalError::new(
            "std.pty.read: unexpected result".to_string(),
            span,
        )),
    }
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
            zz_native_rt::cabi::cvalue_str(data),
            &mut err,
        )
    };
    if err != 0 {
        return Err(EvalError::new("std.pty.write: failed", span));
    }
    match cv.tag {
        zz_native_rt::cabi::TAG_RESULT_OK => {
            let inner = unsafe { *(cv.payload as *mut CValue) };
            Ok(Value::Int(inner.as_i64().unwrap_or(0)))
        }
        zz_native_rt::cabi::TAG_RESULT_ERR => {
            let inner = unsafe { *(cv.payload as *mut CValue) };
            Ok(Value::Result(Box::new(Err(Value::Str(
                cvalue_to_string(inner).unwrap_or_default().into(),
            )))))
        }
        _ => Err(EvalError::new(
            "std.pty.write: unexpected result".to_string(),
            span,
        )),
    }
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
    let mut _err: std::ffi::c_int = 0;
    let cv = unsafe { zz_pty_ptsname(CValue::int(fd as i64), &mut _err) };
    match cv.tag {
        zz_native_rt::cabi::TAG_RESULT_OK => {
            let inner = unsafe { *(cv.payload as *mut CValue) };
            Ok(Value::Str(
                cvalue_to_string(inner).unwrap_or_default().into(),
            ))
        }
        zz_native_rt::cabi::TAG_RESULT_ERR => {
            let inner = unsafe { *(cv.payload as *mut CValue) };
            Ok(Value::Result(Box::new(Err(Value::Str(
                cvalue_to_string(inner).unwrap_or_default().into(),
            )))))
        }
        _ => Err(EvalError::new(
            "std.pty.ptsname: unexpected result".to_string(),
            span,
        )),
    }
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
    let cv = unsafe { zz_pty_grantpt(CValue::int(fd as i64), &mut 0) };
    match cv.tag {
        zz_native_rt::cabi::TAG_RESULT_OK => Ok(Value::Unit),
        zz_native_rt::cabi::TAG_RESULT_ERR => {
            let inner = unsafe { *(cv.payload as *mut CValue) };
            Ok(Value::Result(Box::new(Err(Value::Str(
                cvalue_to_string(inner).unwrap_or_default().into(),
            )))))
        }
        _ => Err(EvalError::new(
            "std.pty.grantpt: unexpected result".to_string(),
            span,
        )),
    }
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
    let cv = unsafe { zz_pty_unlockpt(CValue::int(fd as i64), &mut 0) };
    match cv.tag {
        zz_native_rt::cabi::TAG_RESULT_OK => Ok(Value::Unit),
        zz_native_rt::cabi::TAG_RESULT_ERR => {
            let inner = unsafe { *(cv.payload as *mut CValue) };
            Ok(Value::Result(Box::new(Err(Value::Str(
                cvalue_to_string(inner).unwrap_or_default().into(),
            )))))
        }
        _ => Err(EvalError::new(
            "std.pty.unlockpt: unexpected result".to_string(),
            span,
        )),
    }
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
    let cv = unsafe {
        zz_pty_set_winsz(
            CValue::int(fd as i64),
            CValue::int(cols),
            CValue::int(rows),
            &mut 0,
        )
    };
    match cv.tag {
        zz_native_rt::cabi::TAG_RESULT_OK => Ok(Value::Unit),
        zz_native_rt::cabi::TAG_RESULT_ERR => {
            let inner = unsafe { *(cv.payload as *mut CValue) };
            Ok(Value::Result(Box::new(Err(Value::Str(
                cvalue_to_string(inner).unwrap_or_default().into(),
            )))))
        }
        _ => Err(EvalError::new(
            "std.pty.set_winsz: unexpected result".to_string(),
            span,
        )),
    }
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
    match cv.tag {
        zz_native_rt::cabi::TAG_RESULT_OK => {
            let inner = unsafe { *(cv.payload as *mut CValue) };
            Ok(Value::Bool(inner.as_i64().unwrap_or(0) != 0))
        }
        _ => Ok(Value::Bool(false)),
    }
}
