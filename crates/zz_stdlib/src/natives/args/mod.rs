//! `std.args` natives (VM side).
//!
//! Thin adapters between [`Value`] and the shared implementation in
//! `zz_native_rt::args` (which also backs the AOT `zz_args_*` FFI).
//! Parsers are [`Value::Opaque`] handles under tag `"args"`, so
//! `p.parse(argv)` method syntax works through the standard tag-based
//! dispatch. Raw argv comes from `interp.args` (same source the AOT
//! `zz_env_args` reads from the C globals).

use std::ffi::c_int;

use zz_native_rt::cabi::{
    cvalue_str, cvalue_to_string, zz_array_new, zz_array_push, zz_value_release, zz_vbox_release,
    CValue, TAG_OPTION_NONE, TAG_OPTION_SOME,
};
use zz_runtime::{EvalError, Interp, Span, Value};

use crate::natives::{arg, expect_int, expect_str};

extern "C" {
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_args_parser(_unit: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_args_str_flag(h: CValue, name: CValue, default: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_args_int_flag(h: CValue, name: CValue, default: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_args_bool_flag(h: CValue, name: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_args_parse(h: CValue, argv: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_args_get_str(h: CValue, name: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_args_get_int(h: CValue, name: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_args_get_bool(h: CValue, name: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_args_positional(h: CValue, i: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_args_subcommand(h: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_args_help(h: CValue, prog: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_args_error(h: CValue, err: *mut c_int) -> CValue;
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_args_was_help(h: CValue, err: *mut c_int) -> CValue;
}

pub(crate) fn args_get_raw(
    interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    Ok(Value::Array(std::sync::Arc::new(
        interp
            .args
            .iter()
            .map(|s| Value::Str(s.clone().into()))
            .collect(),
    )))
}

fn expect_parser(
    args: &mut Vec<Value>,
    i: usize,
    name: &str,
    span: Span,
) -> Result<u64, EvalError> {
    match arg(args, i, name)? {
        Value::Opaque(h) => Ok(h.id),
        other => Err(EvalError::new(
            format!("`{name}` expects an args parser handle, found `{other}`"),
            span,
        )),
    }
}

fn expect_argv(
    args: &mut Vec<Value>,
    i: usize,
    name: &str,
    span: Span,
) -> Result<Vec<String>, EvalError> {
    match arg(args, i, name)? {
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for v in items.iter() {
                match v {
                    Value::Str(s) => out.push(s.to_string()),
                    other => {
                        return Err(EvalError::new(
                            format!("`{name}` argv must be `[str]`, found `{other}`"),
                            span,
                        ));
                    }
                }
            }
            Ok(out)
        }
        other => Err(EvalError::new(
            format!("`{name}` expects `[str]`, found `{other}`"),
            span,
        )),
    }
}

pub(crate) fn args_parser(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let mut err: c_int = 0;
    let cv = unsafe { zz_args_parser(CValue::unit(), &mut err) };
    if err != 0 {
        return Err(EvalError::new(
            "`std.args.parser`: failed to create parser".to_string(),
            span,
        ));
    }
    // `cv.payload` holds the u64 parser id directly (not a boxed pointer).
    let id = cv.payload as u64;
    Ok(Value::Opaque(Box::new(zz_native_rt::Handle {
        tag: "args".to_string(),
        id,
    })))
}

pub(crate) fn args_str_flag(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let h = expect_parser(args, 0, "std.args.str_flag", span)?;
    let name = expect_str(args, 1, "std.args.str_flag")?;
    let default = expect_str(args, 2, "std.args.str_flag")?;
    let mut err: c_int = 0;
    let _cv = unsafe {
        zz_args_str_flag(
            CValue::int(h as i64),
            cvalue_str(name.as_bytes()),
            cvalue_str(default.as_bytes()),
            &mut err,
        )
    };
    if err != 0 {
        return Err(EvalError::new(
            "`std.args.str_flag`: parser handle is no longer valid".to_string(),
            span,
        ));
    }
    Ok(Value::Unit)
}

pub(crate) fn args_int_flag(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let h = expect_parser(args, 0, "std.args.int_flag", span)?;
    let name = expect_str(args, 1, "std.args.int_flag")?;
    let default = expect_int(args, 2, "std.args.int_flag")?;
    let mut err: c_int = 0;
    let _cv = unsafe {
        zz_args_int_flag(
            CValue::int(h as i64),
            cvalue_str(name.as_bytes()),
            CValue::int(default),
            &mut err,
        )
    };
    if err != 0 {
        return Err(EvalError::new(
            "`std.args.int_flag`: parser handle is no longer valid".to_string(),
            span,
        ));
    }
    Ok(Value::Unit)
}

pub(crate) fn args_bool_flag(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let h = expect_parser(args, 0, "std.args.bool_flag", span)?;
    let name = expect_str(args, 1, "std.args.bool_flag")?;
    let mut err: c_int = 0;
    let _cv =
        unsafe { zz_args_bool_flag(CValue::int(h as i64), cvalue_str(name.as_bytes()), &mut err) };
    if err != 0 {
        return Err(EvalError::new(
            "`std.args.bool_flag`: parser handle is no longer valid".to_string(),
            span,
        ));
    }
    Ok(Value::Unit)
}

pub(crate) fn args_parse(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let h = expect_parser(args, 0, "std.args.parse", span)?;
    let argv = expect_argv(args, 1, "std.args.parse", span)?;
    // Build a C array of C string values from the argv strings.
    let arr = unsafe { zz_array_new() };
    for s in &argv {
        unsafe { zz_array_push(arr.as_array_ptr().unwrap(), cvalue_str(s.as_bytes())) };
    }
    let mut err: c_int = 0;
    let cv = unsafe { zz_args_parse(CValue::int(h as i64), arr, &mut err) };
    unsafe { zz_value_release(arr) };
    if err != 0 {
        return Err(EvalError::new(
            "`std.args.parse`: parser handle is no longer valid".to_string(),
            span,
        ));
    }
    Ok(Value::Bool(cv.payload != 0))
}

pub(crate) fn args_get_str(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let h = expect_parser(args, 0, "std.args.get_str", span)?;
    let name = expect_str(args, 1, "std.args.get_str")?;
    let mut err: c_int = 0;
    let cv =
        unsafe { zz_args_get_str(CValue::int(h as i64), cvalue_str(name.as_bytes()), &mut err) };
    if err != 0 {
        return Err(EvalError::new(
            "`std.args.get_str`: parser handle is no longer valid".to_string(),
            span,
        ));
    }
    Ok(Value::Str(cvalue_to_string(cv).unwrap_or_default().into()))
}

pub(crate) fn args_get_int(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let h = expect_parser(args, 0, "std.args.get_int", span)?;
    let name = expect_str(args, 1, "std.args.get_int")?;
    let mut err: c_int = 0;
    let cv =
        unsafe { zz_args_get_int(CValue::int(h as i64), cvalue_str(name.as_bytes()), &mut err) };
    if err != 0 {
        return Err(EvalError::new(
            "`std.args.get_int`: parser handle is no longer valid".to_string(),
            span,
        ));
    }
    Ok(Value::Int(cv.as_i64().unwrap_or(0)))
}

pub(crate) fn args_get_bool(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let h = expect_parser(args, 0, "std.args.get_bool", span)?;
    let name = expect_str(args, 1, "std.args.get_bool")?;
    let mut err: c_int = 0;
    let cv =
        unsafe { zz_args_get_bool(CValue::int(h as i64), cvalue_str(name.as_bytes()), &mut err) };
    if err != 0 {
        return Err(EvalError::new(
            "`std.args.get_bool`: parser handle is no longer valid".to_string(),
            span,
        ));
    }
    Ok(Value::Bool(cv.payload != 0))
}

pub(crate) fn args_positional(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let h = expect_parser(args, 0, "std.args.positional", span)?;
    let i = expect_int(args, 1, "std.args.positional")?;
    if i < 0 {
        return Err(EvalError::new(
            "`std.args.positional`: index must be >= 0".to_string(),
            span,
        ));
    }
    let mut err: c_int = 0;
    let cv = unsafe { zz_args_positional(CValue::int(h as i64), CValue::int(i), &mut err) };
    if err != 0 {
        return Err(EvalError::new(
            "`std.args.positional`: parser handle is no longer valid".to_string(),
            span,
        ));
    }
    // `zz_args_positional` returns a TAG_OPTION_SOME(TAG_STR) variant —
    // unwrap the boxed inner payload rather than treating the variant tag as
    // a bare string (that always yields `None` → empty string).
    match cv.tag {
        TAG_OPTION_NONE => Ok(Value::Option(None)),
        TAG_OPTION_SOME => {
            let inner_ptr = cv.payload as *mut CValue;
            if inner_ptr.is_null() {
                Ok(Value::Option(None))
            } else {
                let inner = unsafe { inner_ptr.read_unaligned() };
                let val = cvalue_to_string(inner).unwrap_or_default().into();
                unsafe { zz_vbox_release(inner_ptr) };
                Ok(Value::Option(Some(Box::new(Value::Str(val)))))
            }
        }
        _ => Ok(Value::Option(None)),
    }
}

pub(crate) fn args_subcommand(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let h = expect_parser(args, 0, "std.args.subcommand", span)?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_args_subcommand(CValue::int(h as i64), &mut err) };
    if err != 0 {
        return Err(EvalError::new(
            "`std.args.subcommand`: parser handle is no longer valid".to_string(),
            span,
        ));
    }
    Ok(Value::Str(cvalue_to_string(cv).unwrap_or_default().into()))
}

pub(crate) fn args_help(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let h = expect_parser(args, 0, "std.args.help", span)?;
    let prog = expect_str(args, 1, "std.args.help")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_args_help(CValue::int(h as i64), cvalue_str(prog.as_bytes()), &mut err) };
    if err != 0 {
        return Err(EvalError::new(
            "`std.args.help`: parser handle is no longer valid".to_string(),
            span,
        ));
    }
    Ok(Value::Str(cvalue_to_string(cv).unwrap_or_default().into()))
}

pub(crate) fn args_error(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let h = expect_parser(args, 0, "std.args.error", span)?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_args_error(CValue::int(h as i64), &mut err) };
    if err != 0 {
        return Err(EvalError::new(
            "`std.args.error`: parser handle is no longer valid".to_string(),
            span,
        ));
    }
    Ok(Value::Str(cvalue_to_string(cv).unwrap_or_default().into()))
}

pub(crate) fn args_was_help(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let h = expect_parser(args, 0, "std.args.was_help", span)?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_args_was_help(CValue::int(h as i64), &mut err) };
    if err != 0 {
        return Err(EvalError::new(
            "`std.args.was_help`: parser handle is no longer valid".to_string(),
            span,
        ));
    }
    Ok(Value::Bool(cv.payload != 0))
}
