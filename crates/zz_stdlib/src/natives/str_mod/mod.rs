use std::ffi::c_int;

use crate::natives::{arg, expect_array, expect_int, expect_str};
use zz_native_rt::cabi::{
    array_push_str, cvalue_bytes, cvalue_str, cvalue_to_flat_str_vec, cvalue_to_int_vec,
    cvalue_to_string, CValue,
};
use zz_runtime::{EvalError, Interp, Span, Value};

extern "C" {
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/strings.c`).
    fn zz_str_length(s: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/strings.c`).
    fn zz_str_split(s: CValue, sep: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/strings.c`).
    fn zz_str_contains(s: CValue, sub: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/strings.c`).
    fn zz_str_find(s: CValue, sub: CValue, from: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/strings.c`).
    fn zz_str_rfind(s: CValue, sub: CValue, from: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/strings.c`).
    fn zz_str_count(s: CValue, sub: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/strings.c`).
    fn zz_str_bytes(s: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/strings.c`).
    fn zz_str_byte_len(s: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/strings.c`).
    fn zz_bytes_to_ints(b: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/strings.c`).
    fn zz_str_find_in(
        s: CValue,
        sub: CValue,
        start: CValue,
        end: CValue,
        err: *mut c_int,
    ) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/strings.c`).
    fn zz_str_rfind_in(
        s: CValue,
        sub: CValue,
        start: CValue,
        end: CValue,
        err: *mut c_int,
    ) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/strings.c`).
    fn zz_str_count_in(
        s: CValue,
        sub: CValue,
        start: CValue,
        end: CValue,
        err: *mut c_int,
    ) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/strings.c`).
    fn zz_str_starts_with_at(s: CValue, sub: CValue, pos: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/strings.c`).
    fn zz_str_ends_with_at(s: CValue, sub: CValue, pos: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/strings.c`).
    fn zz_str_trim_span(s: CValue, start: CValue, end: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/strings.c`).
    fn zz_str_trim(s: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/strings.c`).
    fn zz_str_upper(s: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/strings.c`).
    fn zz_str_lower(s: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/strings.c`).
    fn zz_str_replace(s: CValue, old: CValue, new: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/strings.c`).
    fn zz_str_startswith(s: CValue, prefix: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/strings.c`).
    fn zz_str_endswith(s: CValue, suffix: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/strings.c`).
    fn zz_str_join(items: CValue, sep: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/strings.c`).
    fn zz_str_trim_start(s: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/strings.c`).
    fn zz_str_trim_end(s: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth
    /// in `zz_codegen_runtime/src/runtime/strings.c`).
    fn zz_str_classify(
        text: CValue,
        markers: CValue,
        bstart: CValue,
        bend: CValue,
        nested: CValue,
        whole: CValue,
        err: *mut c_int,
    ) -> CValue;
    /// Empty array constructor.
    fn zz_array_new() -> CValue;
}

/// `std.str.length(s) -> int`.
///
/// Canonical implementation lives in C (`zz_str_length` in
/// `zz_codegen_runtime`); the VM calls it via FFI so there is exactly one
/// source of truth. AOT binaries reach the same symbol through
/// `native_impl` (`crates/zz_stdlib_meta/src/c_impl.rs`).
pub(crate) fn str_length(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.str.length")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_str_length(cvalue_str(s.as_bytes()), &mut err) };
    if err != 0 {
        return Err(EvalError::new(
            "std.str.length: failed to get length",
            _span,
        ));
    }
    Ok(Value::Int(cv.as_i64().unwrap_or(0)))
}

/// `std.str.split(s, sep) -> [str]`.
///
/// Canonical C implementation (`zz_str_split` in strings.c).
pub(crate) fn str_split(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.str.split")?;
    let sep = expect_str(args, 1, "std.str.split")?;
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_str_split(
            cvalue_str(s.as_bytes()),
            cvalue_str(sep.as_bytes()),
            &mut err,
        )
    };
    if err != 0 {
        return Err(EvalError::new("std.str.split: failed to split", _span));
    }
    let parts = cvalue_to_flat_str_vec(cv)
        .unwrap_or_default()
        .into_iter()
        .map(|s| Value::Str(s.into()))
        .collect::<Vec<_>>();
    Ok(Value::Array(std::sync::Arc::new(parts)))
}

/// `std.str.contains(s, sub) -> bool`.
///
/// Canonical C implementation (`zz_str_contains` in strings.c).
pub(crate) fn str_contains(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.str.contains")?;
    let sub = expect_str(args, 1, "std.str.contains")?;
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_str_contains(
            cvalue_str(s.as_bytes()),
            cvalue_str(sub.as_bytes()),
            &mut err,
        )
    };
    if err != 0 {
        return Err(EvalError::new("std.str.contains: failed", _span));
    }
    Ok(Value::Bool(cv.as_bool().unwrap_or(false)))
}

/// `std.str.find(s, sub, from) -> int`.
///
/// Canonical C implementation (`zz_str_find` in strings.c).
pub(crate) fn str_find(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.str.find")?;
    let sub = expect_str(args, 1, "std.str.find")?;
    let from = expect_int(args, 2, "std.str.find")?;
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_str_find(
            cvalue_str(s.as_bytes()),
            cvalue_str(sub.as_bytes()),
            CValue::int(from),
            &mut err,
        )
    };
    if err != 0 {
        return Err(EvalError::new("std.str.find: failed", _span));
    }
    Ok(Value::Int(cv.as_i64().unwrap_or(-1)))
}

/// `std.str.rfind(s, sub, from) -> int`.
///
/// Canonical C implementation (`zz_str_rfind` in strings.c).
pub(crate) fn str_rfind(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.str.rfind")?;
    let sub = expect_str(args, 1, "std.str.rfind")?;
    let from = expect_int(args, 2, "std.str.rfind")?;
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_str_rfind(
            cvalue_str(s.as_bytes()),
            cvalue_str(sub.as_bytes()),
            CValue::int(from),
            &mut err,
        )
    };
    if err != 0 {
        return Err(EvalError::new("std.str.rfind: failed", _span));
    }
    Ok(Value::Int(cv.as_i64().unwrap_or(-1)))
}

// str.bytes(s) — UTF-8 bytes as plain ints. One O(n) copy; the
// result composes with every [int] API (indexing, snapshots, the
// bytes.* builder vocabulary). The bridge find/rfind/trim_span need.

/// `std.str.count(s, sub) -> int`.
///
/// Canonical C implementation (`zz_str_count` in strings.c).
pub(crate) fn str_count(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.str.count")?;
    let sub = expect_str(args, 1, "std.str.count")?;
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_str_count(
            cvalue_str(s.as_bytes()),
            cvalue_str(sub.as_bytes()),
            &mut err,
        )
    };
    if err != 0 {
        return Err(EvalError::new("std.str.count: failed", _span));
    }
    Ok(Value::Int(cv.as_i64().unwrap_or(0)))
}

// str.classify(text, markers, bstart, bend, nested, whole) —
// comment-aware line classification in one native call: returns
// [lines, code, comments, blanks]. Byte-oriented with ASCII-4 trim,
// mirroring the split/trim/starts_with native semantics exactly.
// `markers` is the line-comment list, `bstart`/`bend` the block pair
// ("" = none), `nested` enables Rust-style nesting depth, `whole`
// selects whole-line blocks (Ruby =begin / Perl =cut).
/// `std.str.classify(text, markers, bstart, bend, nested, whole) -> [int, int, int, int]`.
///
/// Canonical C implementation (`zz_str_classify` in strings.c).
pub(crate) fn str_classify(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let text = expect_str(args, 0, "std.str.classify")?;
    let raw_markers = super::expect_array(args, 1, "std.str.classify")?;
    let bstart = expect_str(args, 2, "std.str.classify")?;
    let bend = expect_str(args, 3, "std.str.classify")?;
    let nested = match super::arg(args, 4, "std.str.classify")? {
        Value::Bool(b) => *b,
        other => {
            return Err(EvalError::new(
                format!("`std.str.classify` expects booleans, found `{other}`"),
                zz_runtime::Span::new(0, 0),
            ));
        }
    };
    let whole = match super::arg(args, 5, "std.str.classify")? {
        Value::Bool(b) => *b,
        other => {
            return Err(EvalError::new(
                format!("`std.str.classify` expects booleans, found `{other}`"),
                zz_runtime::Span::new(0, 0),
            ));
        }
    };
    let mut err: c_int = 0;
    // Build a flat array of marker strings for the C twin.
    let markers_cv = unsafe { zz_array_new() };
    for m in &*raw_markers {
        match m {
            Value::Str(s) => array_push_str(markers_cv, s),
            other => {
                return Err(EvalError::new(
                    format!("`std.str.classify` expects marker strings, found `{other}`"),
                    _span,
                ))
            }
        }
    }
    let cv = unsafe {
        zz_str_classify(
            cvalue_str(text.as_bytes()),
            markers_cv,
            cvalue_str(bstart.as_bytes()),
            cvalue_str(bend.as_bytes()),
            CValue::boolean(nested),
            CValue::boolean(whole),
            &mut err,
        )
    };
    if err != 0 {
        return Err(EvalError::new("std.str.classify: failed", _span));
    }
    let ints = cvalue_to_int_vec(cv)
        .unwrap_or_default()
        .into_iter()
        .map(Value::Int)
        .collect::<Vec<_>>();
    Ok(Value::Array(std::sync::Arc::new(ints)))
}

/// `std.str.bytes(s) -> [int]`.
///
/// Canonical C implementation (`zz_str_bytes` in strings.c).
pub(crate) fn str_bytes(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.str.bytes")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_str_bytes(cvalue_str(s.as_bytes()), &mut err) };
    if err != 0 {
        return Err(EvalError::new("std.str.bytes: failed", _span));
    }
    let ints = cvalue_to_int_vec(cv)
        .unwrap_or_default()
        .into_iter()
        .map(Value::Int)
        .collect::<Vec<_>>();
    Ok(Value::Array(std::sync::Arc::new(ints)))
}

/// `std.str.byte_len(s) -> int`.
///
/// Canonical C implementation (`zz_str_byte_len` in strings.c).
pub(crate) fn str_byte_len(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.str.byte_len")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_str_byte_len(cvalue_str(s.as_bytes()), &mut err) };
    if err != 0 {
        return Err(EvalError::new("std.str.byte_len: failed", _span));
    }
    Ok(Value::Int(cv.as_i64().unwrap_or(0)))
}

// ord(ch) — codepoint of a single-character string (#276, #263).
// Empty and multi-character inputs are hard errors (a programming bug,
// like a negative shift count — not routine input like bytes.to_str).
pub(crate) fn str_ord(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "ord")?;
    let mut chars = s.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Ok(Value::Int(c as i64)),
        (None, _) => Err(EvalError::new(
            "`ord` expects a single-character string, found an empty string",
            span,
        )),
        _ => Err(EvalError::new(
            format!(
                "`ord` expects a single-character string, found {} characters",
                s.chars().count()
            ),
            span,
        )),
    }
}

// chr(cp) — 1-char string for a Unicode scalar value (#263). Surrogates,
// negatives, and values above 0x10FFFF are hard errors on both backends.
pub(crate) fn str_chr(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let cp = expect_int(args, 0, "chr")?;
    match u32::try_from(cp).ok().and_then(char::from_u32) {
        Some(c) => Ok(Value::Str(std::sync::Arc::new(c.to_string()))),
        None => Err(EvalError::new(
            format!(
                "`chr` expects a Unicode scalar value (0-0x10FFFF, no surrogates), found `{cp}`"
            ),
            span,
        )),
    }
}

// bytes.to_str(vs) — strict UTF-8 decode; invalid sequences and
// out-of-range values are .err (identical on VM and AOT).
pub(crate) fn bytes_to_str(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let vs = expect_array(args, 0, "bytes.to_str")?;
    let mut buf = Vec::with_capacity(vs.len());
    for v in &vs {
        match v {
            Value::Int(n) => {
                if !(0..=255).contains(n) {
                    return Ok(Value::Result(Box::new(Err(Value::Str(
                        std::sync::Arc::new(format!("bytes.to_str: value {n} out of range 0-255")),
                    )))));
                }
                buf.push(*n as u8);
            }
            other => {
                return Err(EvalError::new(
                    format!("`bytes.to_str` expects an array of integers, found `{other}`"),
                    zz_runtime::Span::new(0, 0),
                ));
            }
        }
    }
    match String::from_utf8(buf) {
        Ok(s) => Ok(Value::Result(Box::new(Ok(Value::Str(
            std::sync::Arc::new(s),
        ))))),
        Err(_) => Ok(Value::Result(Box::new(Err(Value::Str(
            std::sync::Arc::new("bytes.to_str: invalid UTF-8".to_string()),
        ))))),
    }
}

/// `bytes.to_ints(b) -> [int]`.
///
/// Canonical C implementation (`zz_bytes_to_ints` in strings.c).
pub(crate) fn bytes_to_ints(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let b = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument for bytes.to_ints", _span))?;
    let b = match b {
        Value::Bytes(b) => b.as_slice().to_vec(),
        other => {
            return Err(EvalError::new(
                format!("`bytes.to_ints` expects bytes, found `{other}`"),
                _span,
            ))
        }
    };
    let mut err: c_int = 0;
    let cv = unsafe { zz_bytes_to_ints(cvalue_bytes(&b), &mut err) };
    if err != 0 {
        return Err(EvalError::new("bytes.to_ints: failed", _span));
    }
    Ok(Value::Array(std::sync::Arc::new(
        cvalue_to_int_vec(cv)
            .unwrap_or_default()
            .into_iter()
            .map(Value::Int)
            .collect::<Vec<_>>(),
    )))
}

// bytes.finish(vs) — assemble [int] (0-255) into an opaque byte buffer.
// The missing bridge: builders collect ints, only natives mint `bytes`.
// Out-of-range values are `.err` (never silently clamped); over 64 MiB
// is `.err` (same cap as read_exact — a hostile length cannot OOM).
pub(crate) fn bytes_finish(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    use crate::natives::expect_array;
    let vs = expect_array(args, 0, "bytes.finish")?;
    if vs.len() > 64 * 1024 * 1024 {
        return Ok(Value::Result(Box::new(Err(Value::Str(
            std::sync::Arc::new(format!(
                "bytes.finish: length {} exceeds 67108864",
                vs.len()
            )),
        )))));
    }
    let mut buf = Vec::with_capacity(vs.len());
    for v in &vs {
        match v {
            Value::Int(n) => {
                if !(0..=255).contains(n) {
                    return Ok(Value::Result(Box::new(Err(Value::Str(
                        std::sync::Arc::new(format!("bytes.finish: value {n} out of range 0-255")),
                    )))));
                }
                buf.push(*n as u8);
            }
            other => {
                return Err(EvalError::new(
                    format!("`bytes.finish` expects an array of integers, found `{other}`"),
                    zz_runtime::Span::new(0, 0),
                ));
            }
        }
    }
    Ok(Value::Result(Box::new(Ok(Value::Bytes(Box::new(
        zz_runtime::BytesData::from_vec(buf),
    ))))))
}

/// `std.str.find_in(s, sub, start, end) -> int`.
///
/// Canonical C implementation (`zz_str_find_in` in strings.c).
pub(crate) fn str_find_in(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.str.find_in")?;
    let sub = expect_str(args, 1, "std.str.find_in")?;
    let start = expect_int(args, 2, "std.str.find_in")?;
    let end = expect_int(args, 3, "std.str.find_in")?;
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_str_find_in(
            cvalue_str(s.as_bytes()),
            cvalue_str(sub.as_bytes()),
            CValue::int(start),
            CValue::int(end),
            &mut err,
        )
    };
    if err != 0 {
        return Err(EvalError::new("std.str.find_in: failed", _span));
    }
    Ok(Value::Int(cv.as_i64().unwrap_or(-1)))
}

/// `std.str.rfind_in(s, sub, start, end) -> int`.
///
/// Canonical C implementation (`zz_str_rfind_in` in strings.c).
pub(crate) fn str_rfind_in(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.str.rfind_in")?;
    let sub = expect_str(args, 1, "std.str.rfind_in")?;
    let start = expect_int(args, 2, "std.str.rfind_in")?;
    let end = expect_int(args, 3, "std.str.rfind_in")?;
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_str_rfind_in(
            cvalue_str(s.as_bytes()),
            cvalue_str(sub.as_bytes()),
            CValue::int(start),
            CValue::int(end),
            &mut err,
        )
    };
    if err != 0 {
        return Err(EvalError::new("std.str.rfind_in: failed", _span));
    }
    Ok(Value::Int(cv.as_i64().unwrap_or(-1)))
}

/// `std.str.count_in(s, sub, start, end) -> int`.
///
/// Canonical C implementation (`zz_str_count_in` in strings.c).
pub(crate) fn str_count_in(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.str.count_in")?;
    let sub = expect_str(args, 1, "std.str.count_in")?;
    let start = expect_int(args, 2, "std.str.count_in")?;
    let end = expect_int(args, 3, "std.str.count_in")?;
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_str_count_in(
            cvalue_str(s.as_bytes()),
            cvalue_str(sub.as_bytes()),
            CValue::int(start),
            CValue::int(end),
            &mut err,
        )
    };
    if err != 0 {
        return Err(EvalError::new("std.str.count_in: failed", _span));
    }
    Ok(Value::Int(cv.as_i64().unwrap_or(0)))
}

/// `std.str.starts_with_at(s, sub, pos) -> bool`.
///
/// Canonical C implementation (`zz_str_starts_with_at` in strings.c).
pub(crate) fn str_starts_with_at(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.str.starts_with_at")?;
    let sub = expect_str(args, 1, "std.str.starts_with_at")?;
    let pos = expect_int(args, 2, "std.str.starts_with_at")?;
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_str_starts_with_at(
            cvalue_str(s.as_bytes()),
            cvalue_str(sub.as_bytes()),
            CValue::int(pos),
            &mut err,
        )
    };
    if err != 0 {
        return Err(EvalError::new("std.str.starts_with_at: failed", _span));
    }
    Ok(Value::Bool(cv.as_bool().unwrap_or(false)))
}

/// `std.str.ends_with_at(s, sub, pos) -> bool`.
///
/// Canonical C implementation (`zz_str_ends_with_at` in strings.c).
pub(crate) fn str_ends_with_at(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.str.ends_with_at")?;
    let sub = expect_str(args, 1, "std.str.ends_with_at")?;
    let pos = expect_int(args, 2, "std.str.ends_with_at")?;
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_str_ends_with_at(
            cvalue_str(s.as_bytes()),
            cvalue_str(sub.as_bytes()),
            CValue::int(pos),
            &mut err,
        )
    };
    if err != 0 {
        return Err(EvalError::new("std.str.ends_with_at: failed", _span));
    }
    Ok(Value::Bool(cv.as_bool().unwrap_or(false)))
}

/// `std.str.trim_span(s, start, end) -> [int, int]`.
///
/// Canonical C implementation (`zz_str_trim_span` in strings.c).
pub(crate) fn str_trim_span(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.str.trim_span")?;
    let start = expect_int(args, 1, "std.str.trim_span")?;
    let end = expect_int(args, 2, "std.str.trim_span")?;
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_str_trim_span(
            cvalue_str(s.as_bytes()),
            CValue::int(start),
            CValue::int(end),
            &mut err,
        )
    };
    if err != 0 {
        return Err(EvalError::new("std.str.trim_span: failed", _span));
    }
    let ints = cvalue_to_int_vec(cv)
        .unwrap_or_default()
        .into_iter()
        .map(Value::Int)
        .collect::<Vec<_>>();
    Ok(Value::Array(std::sync::Arc::new(ints)))
}

/// `std.str.trim(s) -> str`.
///
/// Canonical C implementation (`zz_str_trim` in strings.c).
pub(crate) fn str_trim(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.str.trim")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_str_trim(cvalue_str(s.as_bytes()), &mut err) };
    if err != 0 {
        return Err(EvalError::new("std.str.trim: failed", _span));
    }
    match cvalue_to_string(cv) {
        Some(s) => Ok(Value::Str(s.into())),
        None => Ok(Value::Str(String::new().into())),
    }
}

/// `std.str.to_upper(s) -> str`.
///
/// Canonical C implementation (`zz_str_upper` in strings.c).
pub(crate) fn str_to_upper(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.str.to_upper")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_str_upper(cvalue_str(s.as_bytes()), &mut err) };
    if err != 0 {
        return Err(EvalError::new("std.str.to_upper: failed", _span));
    }
    match cvalue_to_string(cv) {
        Some(s) => Ok(Value::Str(s.into())),
        None => Ok(Value::Str(String::new().into())),
    }
}

/// `std.str.to_lower(s) -> str`.
///
/// Canonical C implementation (`zz_str_lower` in strings.c).
pub(crate) fn str_to_lower(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.str.to_lower")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_str_lower(cvalue_str(s.as_bytes()), &mut err) };
    if err != 0 {
        return Err(EvalError::new("std.str.to_lower: failed", _span));
    }
    match cvalue_to_string(cv) {
        Some(s) => Ok(Value::Str(s.into())),
        None => Ok(Value::Str(String::new().into())),
    }
}

/// `std.str.replace(s, old, new) -> str`.
///
/// Canonical C implementation (`zz_str_replace` in strings.c).
pub(crate) fn str_replace(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.str.replace")?;
    let old = expect_str(args, 1, "std.str.replace")?;
    let new = expect_str(args, 2, "std.str.replace")?;
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_str_replace(
            cvalue_str(s.as_bytes()),
            cvalue_str(old.as_bytes()),
            cvalue_str(new.as_bytes()),
            &mut err,
        )
    };
    if err != 0 {
        return Err(EvalError::new("std.str.replace: failed", _span));
    }
    match cvalue_to_string(cv) {
        Some(s) => Ok(Value::Str(s.into())),
        None => Ok(Value::Str(String::new().into())),
    }
}

/// `std.str.starts_with(s, prefix) -> bool`.
///
/// Canonical C implementation (`zz_str_startswith` in strings.c).
pub(crate) fn str_starts_with(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.str.starts_with")?;
    let prefix = expect_str(args, 1, "std.str.starts_with")?;
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_str_startswith(
            cvalue_str(s.as_bytes()),
            cvalue_str(prefix.as_bytes()),
            &mut err,
        )
    };
    if err != 0 {
        return Err(EvalError::new("std.str.starts_with: failed", _span));
    }
    Ok(Value::Bool(cv.as_bool().unwrap_or(false)))
}

/// `std.str.ends_with(s, suffix) -> bool`.
///
/// Canonical C implementation (`zz_str_endswith` in strings.c).
pub(crate) fn str_ends_with(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.str.ends_with")?;
    let suffix = expect_str(args, 1, "std.str.ends_with")?;
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_str_endswith(
            cvalue_str(s.as_bytes()),
            cvalue_str(suffix.as_bytes()),
            &mut err,
        )
    };
    if err != 0 {
        return Err(EvalError::new("std.str.ends_with: failed", _span));
    }
    Ok(Value::Bool(cv.as_bool().unwrap_or(false)))
}

/// `std.str.join(items, sep) -> str`.
///
/// Canonical C implementation (`zz_str_join` in strings.c).
pub(crate) fn str_join(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let items = match arg(args, 0, "std.str.join")?.clone() {
        Value::Array(arr) => arr,
        other => {
            return Err(EvalError::new(
                format!("`str.join` expects an array, found `{other}`"),
                _span,
            ));
        }
    };
    let sep = expect_str(args, 1, "std.str.join")?;
    let mut err: c_int = 0;
    // Build a flat array of the string items for the C twin.
    let arr_cv = unsafe { zz_array_new() };
    for v in &*items {
        match v {
            Value::Str(s) => array_push_str(arr_cv, s),
            other => array_push_str(arr_cv, &other.to_display_string()),
        }
    }
    let cv = unsafe { zz_str_join(arr_cv, cvalue_str(sep.as_bytes()), &mut err) };
    if err != 0 {
        return Err(EvalError::new("std.str.join: failed", _span));
    }
    match cvalue_to_string(cv) {
        Some(s) => Ok(Value::Str(s.into())),
        None => Ok(Value::Str(String::new().into())),
    }
}

/// `std.str.trim_start(s) -> str`.
///
/// Canonical C implementation (`zz_str_trim_start` in strings.c).
pub(crate) fn str_trim_start(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.str.trim_start")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_str_trim_start(cvalue_str(s.as_bytes()), &mut err) };
    if err != 0 {
        return Err(EvalError::new("std.str.trim_start: failed", _span));
    }
    match cvalue_to_string(cv) {
        Some(s) => Ok(Value::Str(s.into())),
        None => Ok(Value::Str(String::new().into())),
    }
}

/// `std.str.trim_end(s) -> str`.
///
/// Canonical C implementation (`zz_str_trim_end` in strings.c).
pub(crate) fn str_trim_end(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "std.str.trim_end")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_str_trim_end(cvalue_str(s.as_bytes()), &mut err) };
    if err != 0 {
        return Err(EvalError::new("std.str.trim_end: failed", _span));
    }
    match cvalue_to_string(cv) {
        Some(s) => Ok(Value::Str(s.into())),
        None => Ok(Value::Str(String::new().into())),
    }
}
