//! `std.regexp` natives (VM side).
//!
//! Thin adapters between [`Value`] and the shared implementation in
//! `zz_native_rt::regexp` (which also backs the AOT `zz_regexp_*` FFI).
//! Compiled patterns are [`Value::Opaque`] handles under tag `"regexp"`,
//! so `re.is_match(s)` method syntax works through the standard tag-based
//! dispatch.

use std::ffi::c_int;
use std::sync::Arc;

use zz_native_rt::cabi::{
    cvalue_str, cvalue_to_string, zz_array_at, zz_array_len, zz_value_release, zz_vbox_release,
    CValue, TAG_OPTION_NONE, TAG_OPTION_SOME, TAG_RESULT_OK,
};
use zz_runtime::{EvalError, Interp, Span, Value};

use crate::natives::{arg, expect_str};

extern "C" {
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_regexp_compile(pat: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_regexp_is_match(h: CValue, s: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_regexp_find(h: CValue, s: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_regexp_replace_all(h: CValue, s: CValue, rep: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_regexp_captures(h: CValue, s: CValue, err: *mut c_int) -> CValue;
}

pub(crate) fn regexp_compile(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let pat = expect_str(args, 0, "std.regexp.compile")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_regexp_compile(cvalue_str(pat.as_bytes()), &mut err) };
    // `zz_regexp_compile` returns TAG_RESULT_OK (handle id) or TAG_RESULT_ERR
    // (error message); `err` is only set for non-string input, so inspect the
    // tag to distinguish a rejected pattern from a compiled one.
    if cv.tag != TAG_RESULT_OK {
        unsafe { zz_vbox_release(cv.payload as *mut CValue) };
        return Ok(Value::Result(Box::new(Err(Value::Str(Arc::new(
            "std.regexp.compile: invalid pattern".to_string(),
        ))))));
    }
    // payload points to a boxed CValue holding the u64 handle id (from zz_variant_ok).
    let id = unsafe { (*(cv.payload as *mut CValue)).payload as u64 };
    // SAFETY: balances the boxed variant inner value.
    unsafe { zz_vbox_release(cv.payload as *mut CValue) };
    Ok(Value::Result(Box::new(Ok(Value::Opaque(Box::new(
        zz_native_rt::Handle {
            tag: "regexp".to_string(),
            id,
        },
    ))))))
}

pub(crate) fn regexp_is_match(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let h = expect_regexp(args, 0, "std.regexp.is_match", span)?;
    let s = expect_str(args, 1, "std.regexp.is_match")?;
    let mut err: c_int = 0;
    let cv =
        unsafe { zz_regexp_is_match(CValue::int(h as i64), cvalue_str(s.as_bytes()), &mut err) };
    if err != 0 {
        return Err(EvalError::new(
            "std.regexp.is_match: regexp handle is no longer valid".to_string(),
            span,
        ));
    }
    Ok(Value::Bool(cv.payload != 0))
}

pub(crate) fn regexp_find(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let h = expect_regexp(args, 0, "std.regexp.find", span)?;
    let s = expect_str(args, 1, "std.regexp.find")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_regexp_find(CValue::int(h as i64), cvalue_str(s.as_bytes()), &mut err) };
    if err != 0 {
        return Err(EvalError::new(
            "std.regexp.find: regexp handle is no longer valid".to_string(),
            span,
        ));
    }
    // `zz_regexp_find` returns TAG_OPTION_SOME(inner str) on match or
    // TAG_OPTION_NONE on no match; unwrap the variant into a ZZ Option.
    match cv.tag {
        TAG_OPTION_SOME => {
            let inner_ptr = cv.payload as *mut CValue;
            if inner_ptr.is_null() {
                Ok(Value::Option(None))
            } else {
                let inner = unsafe { inner_ptr.read_unaligned() };
                let s = cvalue_to_string(inner).unwrap_or_default();
                unsafe { zz_vbox_release(inner_ptr) };
                Ok(Value::Option(Some(Box::new(Value::Str(Arc::new(s))))))
            }
        }
        TAG_OPTION_NONE => Ok(Value::Option(None)),
        _ => Ok(Value::Option(None)),
    }
}

pub(crate) fn regexp_replace_all(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let h = expect_regexp(args, 0, "std.regexp.replace_all", span)?;
    let s = expect_str(args, 1, "std.regexp.replace_all")?;
    let rep = expect_str(args, 2, "std.regexp.replace_all")?;
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_regexp_replace_all(
            CValue::int(h as i64),
            cvalue_str(s.as_bytes()),
            cvalue_str(rep.as_bytes()),
            &mut err,
        )
    };
    if err != 0 {
        return Err(EvalError::new(
            "std.regexp.replace_all: regexp handle is no longer valid".to_string(),
            span,
        ));
    }
    Ok(Value::Str(cvalue_to_string(cv).unwrap_or_default().into()))
}

pub(crate) fn regexp_captures(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let h = expect_regexp(args, 0, "std.regexp.captures", span)?;
    let s = expect_str(args, 1, "std.regexp.captures")?;
    let mut err: c_int = 0;
    let cv =
        unsafe { zz_regexp_captures(CValue::int(h as i64), cvalue_str(s.as_bytes()), &mut err) };
    if err != 0 {
        return Err(EvalError::new(
            "std.regexp.captures: regexp handle is no longer valid".to_string(),
            span,
        ));
    }
    // captures returns an array of strings.
    let n = unsafe { zz_array_len(cv.as_array_ptr().expect("captures returned non-array")) };
    let mut out = Vec::with_capacity(n.min(1_000_000));
    for i in 0..n.min(1_000_000) {
        let mut err: c_int = 0;
        let item = unsafe { zz_array_at(cv, i, &mut err) };
        debug_assert_eq!(err, 0, "in-range array read must not set err");
        let s = cvalue_to_string(item).unwrap_or_default();
        unsafe { zz_value_release(item) };
        out.push(Value::Str(Arc::new(s)));
    }
    Ok(Value::Array(Arc::new(out)))
}

fn expect_regexp(
    args: &mut Vec<Value>,
    i: usize,
    name: &str,
    span: Span,
) -> Result<u64, EvalError> {
    match arg(args, i, name)? {
        Value::Opaque(h) => Ok(h.id),
        other => Err(EvalError::new(
            format!("`{name}` expects a regexp handle, found `{other}`"),
            span,
        )),
    }
}
