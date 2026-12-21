//! `std.process` natives (VM side).
//!
//! Thin adapters between [`Value`] and the shared implementation in
//! `zz_native_rt::process` (which also backs the AOT `zz_process_*`
//! FFI). Results cross as `[status, stdout, stderr]` arrays wrapped in
//! `Result`; spawned children are [`Value::Opaque`] handles under tag
//! `"process"`.

use std::ffi::c_int;

use zz_native_rt::cabi::CValue;
use zz_runtime::{EvalError, Interp, Span, Value};

use crate::natives::{arg, expect_int, expect_str};

extern "C" {
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_process_pid(_unit: CValue, err: *mut c_int) -> CValue;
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

fn triple_value(status: i64, stdout: String, stderr: String) -> Value {
    Value::Array(std::sync::Arc::new(vec![
        Value::Int(status),
        Value::Str(stdout.into()),
        Value::Str(stderr.into()),
    ]))
}

fn ok_wrap(v: Value) -> Value {
    Value::Result(Box::new(Ok(v)))
}

fn err_wrap(msg: String) -> Value {
    Value::Result(Box::new(Err(Value::Str(msg.into()))))
}

pub(crate) fn process_run(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let cmd = expect_str(args, 0, "std.process.run")?;
    let argv = expect_argv(args, 1, "std.process.run", _span)?;
    match zz_native_rt::process::run(&cmd, &argv, &[]) {
        Ok((st, out, err_s)) => Ok(ok_wrap(triple_value(st, out, err_s))),
        Err(e) => Ok(err_wrap(e)),
    }
}

pub(crate) fn process_run_with_env(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let cmd = expect_str(args, 0, "std.process.run_with_env")?;
    let argv = expect_argv(args, 1, "std.process.run_with_env", span)?;
    let env = expect_argv(args, 2, "std.process.run_with_env", span)?;
    let mut overlays = Vec::with_capacity(env.len());
    for e in &env {
        match e.split_once('=') {
            Some((k, v)) => overlays.push((k.to_string(), v.to_string())),
            None => {
                return Err(EvalError::new(
                    format!("`std.process.run_with_env`: env entry `{e}` is not K=V"),
                    span,
                ));
            }
        }
    }
    match zz_native_rt::process::run(&cmd, &argv, &overlays) {
        Ok((st, out, err_s)) => Ok(ok_wrap(triple_value(st, out, err_s))),
        Err(e) => Ok(err_wrap(e)),
    }
}

pub(crate) fn process_spawn(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let cmd = expect_str(args, 0, "std.process.spawn")?;
    let argv = expect_argv(args, 1, "std.process.spawn", _span)?;
    match zz_native_rt::process::spawn(&cmd, &argv) {
        Ok(h) => Ok(ok_wrap(Value::Opaque(Box::new(h)))),
        Err(e) => Ok(err_wrap(e)),
    }
}

/// `std.process.spawn_pty(cmd, argv, slave_fd) -> Result<int, str>`.
///
/// Spawns `cmd` inside the pseudo-terminal whose slave fd is `slave_fd`:
/// the child calls `setsid`, acquires the slave as its controlling terminal
/// (`TIOCSCTTY`), dup2s the slave onto stdio, closes the master, then
/// `execvp`s. The parent keeps the master fd and gets back the child pid;
/// `std.process.wait(pid)` reaps it.
pub(crate) fn process_spawn_pty(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let cmd = expect_str(args, 0, "std.process.spawn_pty")?;
    let argv = expect_argv(args, 1, "std.process.spawn_pty", span)?;
    let slave_fd = match args.get(2) {
        Some(Value::Int(n)) => *n as i32,
        other => {
            return Err(EvalError::new(
                format!(
                    "std.process.spawn_pty: expects `int` slave_fd at arg 2, found `{}`",
                    other
                        .map(|v| v.type_name())
                        .unwrap_or_else(|| "nothing".to_string())
                ),
                span,
            ))
        }
    };
    match zz_native_rt::process::spawn_pty(&cmd, &argv, slave_fd) {
        Ok(pid) => Ok(ok_wrap(Value::Int(pid as i64))),
        Err(e) => Ok(err_wrap(e)),
    }
}

pub(crate) fn process_wait(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let id = match arg(args, 0, "std.process.wait")? {
        Value::Opaque(h) if h.tag == zz_native_rt::process::TAG => h.id,
        Value::Int(n) if *n > 0 => *n as u64,
        other => {
            return Err(EvalError::new(
                format!("`std.process.wait` expects a process handle, found `{other}`"),
                span,
            ));
        }
    };
    match zz_native_rt::process::wait(id) {
        Ok((st, out, err_s)) => Ok(ok_wrap(triple_value(st, out, err_s))),
        Err(e) => Ok(err_wrap(e.to_string())),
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
