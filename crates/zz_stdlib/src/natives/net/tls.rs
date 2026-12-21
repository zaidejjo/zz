//! `net.tls_*` natives (VM side).
//!
//! Thin adapters between [`Value`] and the shared driver in
//! `zz_native_rt::tls_conn` (which also backs the AOT `zz_tls_*` FFI).
//! Connections are [`Value::Opaque`] handles under tag `"tls"`, so
//! `c.write(..)` / `c.read_line()?` method syntax works through the
//! standard tag-based dispatch.

use std::ffi::c_int;

use zz_native_rt::cabi::{
    cvalue_bytes, cvalue_str, cvalue_to_bytes, cvalue_to_string, zz_vbox_release, CValue, TAG_BOOL,
    TAG_BYTES, TAG_INT, TAG_STR,
};
use zz_native_rt::{drop_handle, Handle};
use zz_runtime::{BytesData, EvalError, Interp, Span, Value};

use crate::natives::{arg, expect_int, expect_str};

const TAG_RESULT_OK: u32 = 11;
const TAG_RESULT_ERR: u32 = 12;

const TLS_TAG: &str = "tls";
const LISTENER_TAG: &str = "tls_listener";

extern "C" {
    fn zz_tls_connect(addr: CValue, name: CValue, timeout: CValue, err: *mut c_int) -> CValue;
    fn zz_tls_connect_with_ca(
        addr: CValue,
        name: CValue,
        ca: CValue,
        timeout: CValue,
        err: *mut c_int,
    ) -> CValue;
    fn zz_tls_connect_insecure(
        addr: CValue,
        name: CValue,
        timeout: CValue,
        err: *mut c_int,
    ) -> CValue;
    fn zz_tls_write(id: CValue, data: CValue, err: *mut c_int) -> CValue;
    fn zz_tls_write_bytes(id: CValue, data: CValue, err: *mut c_int) -> CValue;
    fn zz_tls_read(id: CValue, max: CValue, err: *mut c_int) -> CValue;
    fn zz_tls_read_bytes(id: CValue, max: CValue, err: *mut c_int) -> CValue;
    fn zz_tls_read_exact(id: CValue, want: CValue, err: *mut c_int) -> CValue;
    fn zz_tls_read_line(id: CValue, err: *mut c_int) -> CValue;
    fn zz_tls_set_read_timeout(id: CValue, ms: CValue, err: *mut c_int) -> CValue;
    fn zz_tls_set_write_timeout(id: CValue, ms: CValue, err: *mut c_int) -> CValue;
    fn zz_tls_close(id: CValue, err: *mut c_int) -> CValue;
    fn zz_tls_peer_addr(id: CValue, err: *mut c_int) -> CValue;
    fn zz_tls_listen(addr: CValue, cert: CValue, key: CValue, err: *mut c_int) -> CValue;
    fn zz_tls_accept(id: CValue, err: *mut c_int) -> CValue;
    fn zz_tls_listener_close(id: CValue, err: *mut c_int) -> CValue;
}

/// Decode a C result variant into a ZZ [`Result<Value, Value>`].
///
/// `cv` is the raw `zz_value` returned by a `zz_tls_*` FFI call. On the
/// `ZZ_RESULT_OK` tag the inner boxed value is converted (caller owns it
/// exclusively) and released via [`zz_vbox_release`] after conversion;
/// on `ZZ_RESULT_ERR` the inner boxed string is returned as [`Err`] for a
/// `Result::Err`. Returns `None` on an unrecognised tag.
fn decode_result(cv: CValue) -> Option<Result<Value, Value>> {
    match cv.tag {
        TAG_RESULT_OK => {
            // `cv.payload` holds a `*mut CValue` boxed by the C runtime.
            // Convert the inner value by its tag, then release the box.
            let inner_ptr = cv.payload as *mut CValue;
            if inner_ptr.is_null() {
                return None;
            }
            let inner = unsafe { inner_ptr.read_unaligned() };
            let v = match inner.tag {
                TAG_INT => Value::Int(inner.payload as i64),
                TAG_BOOL => Value::Bool(inner.payload != 0),
                TAG_STR => Value::Str(cvalue_to_string(inner).unwrap_or_default().into()),
                TAG_BYTES => Value::Bytes(Box::new(BytesData::from_vec(
                    cvalue_to_bytes(inner).unwrap_or_default(),
                ))),
                _ => return None,
            };
            // Release the box we now own exclusively.
            unsafe { zz_vbox_release(inner_ptr) };
            Some(Ok(v))
        }
        TAG_RESULT_ERR => {
            let inner_ptr = cv.payload as *mut CValue;
            if inner_ptr.is_null() {
                return None;
            }
            let inner = unsafe { inner_ptr.read_unaligned() };
            let msg = cvalue_to_string(inner).unwrap_or_default();
            // Release the box we now own exclusively.
            unsafe { zz_vbox_release(inner_ptr) };
            Some(Err(Value::Str(msg.into())))
        }
        _ => None,
    }
}

/// Call a `zz_tls_*` FFI function and decode its result variant.
fn call_tls(name: &str, span: Span, cv: CValue, err: c_int) -> Result<Value, EvalError> {
    if err != 0 {
        return Err(gone(name, span));
    }
    match decode_result(cv) {
        Some(Ok(v)) => Ok(Value::Result(Box::new(Ok(v)))),
        Some(Err(Value::Str(msg))) => Ok(tls_err(&msg)),
        Some(Err(_)) => Err(EvalError::new(
            format!("`{name}`: unexpected error value from tls FFI"),
            span,
        )),
        None => Err(EvalError::new(
            format!("`{name}`: unexpected result from tls FFI"),
            span,
        )),
    }
}

/// Call a `zz_tls_*` FFI function returning a connection handle id.
fn call_tls_handle(
    name: &str,
    span: Span,
    cv: CValue,
    err: c_int,
    tag: &'static str,
) -> Result<Value, EvalError> {
    if err != 0 {
        return Err(gone(name, span));
    }
    match decode_result(cv) {
        Some(Ok(Value::Int(id))) => Ok(Value::Result(Box::new(Ok(Value::Opaque(Box::new(
            Handle {
                tag: tag.to_string(),
                id: id as u64,
            },
        )))))),
        Some(Err(Value::Str(msg))) => Ok(tls_err(&msg)),
        Some(Ok(_)) => Err(EvalError::new(
            format!("`{name}`: unexpected result value from tls FFI"),
            span,
        )),
        Some(Err(_)) => Err(EvalError::new(
            format!("`{name}`: unexpected error value from tls FFI"),
            span,
        )),
        None => Err(EvalError::new(
            format!("`{name}`: unexpected result from tls FFI"),
            span,
        )),
    }
}

fn gone(name: &str, span: Span) -> EvalError {
    EvalError::new(format!("`{name}`: tls connection is no longer valid"), span)
}

fn tls_err(e: &str) -> Value {
    Value::Result(Box::new(Err(Value::Str(e.to_string().into()))))
}

/// `net.tls_connect(addr, server_name, timeout_ms) -> Result<tls, str>`
pub(crate) fn tls_connect(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let addr = expect_str(args, 0, "std.net.tls_connect")?;
    let name = expect_str(args, 1, "std.net.tls_connect")?;
    let ms = expect_int(args, 2, "std.net.tls_connect")?.max(0) as u64;
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_tls_connect(
            cvalue_str(addr.as_bytes()),
            cvalue_str(name.as_bytes()),
            CValue::int(ms as i64),
            &mut err,
        )
    };
    call_tls_handle("std.net.tls_connect", _span, cv, err, TLS_TAG)
}

/// `net.tls_connect_with_ca(addr, server_name, ca_file, timeout_ms)`
pub(crate) fn tls_connect_with_ca(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let addr = expect_str(args, 0, "std.net.tls_connect_with_ca")?;
    let name = expect_str(args, 1, "std.net.tls_connect_with_ca")?;
    let ca = expect_str(args, 2, "std.net.tls_connect_with_ca")?;
    let ms = expect_int(args, 3, "std.net.tls_connect_with_ca")?.max(0) as u64;
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_tls_connect_with_ca(
            cvalue_str(addr.as_bytes()),
            cvalue_str(name.as_bytes()),
            cvalue_str(ca.as_bytes()),
            CValue::int(ms as i64),
            &mut err,
        )
    };
    call_tls_handle("std.net.tls_connect_with_ca", _span, cv, err, TLS_TAG)
}

/// `net.tls_connect_insecure(addr, server_name, timeout_ms)` — verification OFF.
pub(crate) fn tls_connect_insecure(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let addr = expect_str(args, 0, "std.net.tls_connect_insecure")?;
    let name = expect_str(args, 1, "std.net.tls_connect_insecure")?;
    let ms = expect_int(args, 2, "std.net.tls_connect_insecure")?.max(0) as u64;
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_tls_connect_insecure(
            cvalue_str(addr.as_bytes()),
            cvalue_str(name.as_bytes()),
            CValue::int(ms as i64),
            &mut err,
        )
    };
    call_tls_handle("std.net.tls_connect_insecure", _span, cv, err, TLS_TAG)
}

pub(crate) fn tls_write(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let h = expect_tls(args, 0, "std.net.tls_write", span)?;
    let data = expect_str(args, 1, "std.net.tls_write")?;
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_tls_write(
            CValue::int(h.id as i64),
            cvalue_str(data.as_bytes()),
            &mut err,
        )
    };
    call_tls("std.net.tls_write", span, cv, err)
}

pub(crate) fn tls_write_bytes(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let h = expect_tls(args, 0, "std.net.tls_write_bytes", span)?;
    let data = match arg(args, 1, "std.net.tls_write_bytes")? {
        Value::Bytes(b) => b.as_slice().to_vec(),
        other => {
            return Err(EvalError::new(
                "std.net.tls_write_bytes: expected bytes".to_string()
                    + &format!(", found `{other}`"),
                span,
            ))
        }
    };
    let mut err: c_int = 0;
    let cv = unsafe { zz_tls_write_bytes(CValue::int(h.id as i64), cvalue_bytes(&data), &mut err) };
    call_tls("std.net.tls_write_bytes", span, cv, err)
}

pub(crate) fn tls_read(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let h = expect_tls(args, 0, "std.net.tls_read", span)?;
    let max = expect_int(args, 1, "std.net.tls_read")?.clamp(1, 8 * 1024 * 1024) as u64;
    let mut err: c_int = 0;
    let cv = unsafe { zz_tls_read(CValue::int(h.id as i64), CValue::int(max as i64), &mut err) };
    call_tls("std.net.tls_read", span, cv, err)
}

pub(crate) fn tls_read_bytes(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let h = expect_tls(args, 0, "std.net.tls_read_bytes", span)?;
    let max = expect_int(args, 1, "std.net.tls_read_bytes")?.clamp(1, 8 * 1024 * 1024) as u64;
    let mut err: c_int = 0;
    let cv =
        unsafe { zz_tls_read_bytes(CValue::int(h.id as i64), CValue::int(max as i64), &mut err) };
    call_tls("std.net.tls_read_bytes", span, cv, err)
}

/// `tls.read_exact(n) -> Result<bytes, str>` — loops until `n` bytes (RESP bulk reads).
pub(crate) fn tls_read_exact(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let h = expect_tls(args, 0, "std.net.tls_read_exact", span)?;
    let n = expect_int(args, 1, "std.net.tls_read_exact")?;
    if n <= 0 || n > 64 * 1024 * 1024 {
        return Ok(tls_err(&format!(
            "tls:io: bad read length {n} (want 1..67108864)"
        )));
    }
    let mut err: c_int = 0;
    let cv = unsafe { zz_tls_read_exact(CValue::int(h.id as i64), CValue::int(n), &mut err) };
    call_tls("std.net.tls_read_exact", span, cv, err)
}

pub(crate) fn tls_readline(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let h = expect_tls(args, 0, "std.net.tls_readline", span)?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_tls_read_line(CValue::int(h.id as i64), &mut err) };
    call_tls("std.net.tls_readline", span, cv, err)
}

pub(crate) fn tls_set_read_timeout(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let h = expect_tls(args, 0, "std.net.tls_set_read_timeout", span)?;
    let ms = expect_int(args, 1, "std.net.tls_set_read_timeout")?;
    let mut err: c_int = 0;
    let cv =
        unsafe { zz_tls_set_read_timeout(CValue::int(h.id as i64), CValue::int(ms), &mut err) };
    call_tls("std.net.tls_set_read_timeout", span, cv, err)
}

pub(crate) fn tls_set_write_timeout(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let h = expect_tls(args, 0, "std.net.tls_set_write_timeout", span)?;
    let ms = expect_int(args, 1, "std.net.tls_set_write_timeout")?;
    let mut err: c_int = 0;
    let cv =
        unsafe { zz_tls_set_write_timeout(CValue::int(h.id as i64), CValue::int(ms), &mut err) };
    call_tls("std.net.tls_set_write_timeout", span, cv, err)
}

pub(crate) fn tls_close(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let h = expect_tls(args, 0, "std.net.tls_close", span)?;
    let mut err: c_int = 0;
    let _cv = unsafe { zz_tls_close(CValue::int(h.id as i64), &mut err) };
    if err != 0 {
        return Err(gone("std.net.tls_close", span));
    }
    drop_handle(h.id);
    Ok(Value::Result(Box::new(Ok(Value::Unit))))
}

pub(crate) fn tls_peer_addr(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let h = expect_tls(args, 0, "std.net.tls_peer_addr", span)?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_tls_peer_addr(CValue::int(h.id as i64), &mut err) };
    call_tls("std.net.tls_peer_addr", span, cv, err)
}

/// `net.tls_listen(addr, cert_file, key_file) -> Result<tls_listener, str>`
pub(crate) fn tls_listen(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let addr = expect_str(args, 0, "std.net.tls_listen")?;
    let cert = expect_str(args, 1, "std.net.tls_listen")?;
    let key = expect_str(args, 2, "std.net.tls_listen")?;
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_tls_listen(
            cvalue_str(addr.as_bytes()),
            cvalue_str(cert.as_bytes()),
            cvalue_str(key.as_bytes()),
            &mut err,
        )
    };
    call_tls_handle("std.net.tls_listen", _span, cv, err, LISTENER_TAG)
}

/// `net.tls_accept(listener) -> Result<tls, str>` (server-side handshake).
pub(crate) fn tls_accept(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let id = match arg(args, 0, "std.net.tls_accept")? {
        Value::Opaque(h) if h.tag == LISTENER_TAG => h.id,
        other => {
            return Err(EvalError::new(
                format!("`std.net.tls_accept` expects a tls listener, found `{other}`"),
                span,
            ))
        }
    };
    let mut err: c_int = 0;
    let cv = unsafe { zz_tls_accept(CValue::int(id as i64), &mut err) };
    call_tls_handle("std.net.tls_accept", span, cv, err, TLS_TAG)
}

/// `tls_listener.close(listener)`.
pub(crate) fn tls_listener_close(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let id = match arg(args, 0, "std.net.tls_listener_close")? {
        Value::Opaque(h) if h.tag == LISTENER_TAG => h.id,
        other => {
            return Err(EvalError::new(
                format!("`std.net.tls_listener_close` expects a tls listener, found `{other}`"),
                span,
            ))
        }
    };
    let mut err: c_int = 0;
    let _cv = unsafe { zz_tls_listener_close(CValue::int(id as i64), &mut err) };
    if err != 0 {
        return Err(gone("std.net.tls_listener_close", span));
    }
    drop_handle(id);
    Ok(Value::Result(Box::new(Ok(Value::Bool(true)))))
}

fn expect_tls(
    args: &mut Vec<Value>,
    i: usize,
    name: &str,
    span: Span,
) -> Result<Handle, EvalError> {
    match arg(args, i, name)? {
        Value::Opaque(h) if h.tag == TLS_TAG => Ok((**h).clone()),
        other => Err(EvalError::new(
            format!("`{name}` expects a tls connection, found `{other}`"),
            span,
        )),
    }
}
