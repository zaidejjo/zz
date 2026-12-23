use std::io::Write;

use crate::natives::expect_str;
use zz_runtime::{EvalError, Interp, Span, Value};

// Per-test stdout capture for `zz test` (thread-local: parallel tests
// each capture on their own worker thread).
//
// While active, `print`/`println`/`__zz_io_stdout_write` append to the
// buffer instead of the real stdout; the runner shows it only for failed
// tests (or live with `--nocapture`, which never activates capture).
// Outside tests the buffer is absent and output flows straight through,
// so `zz run` and the REPL are unaffected.
thread_local! {
    static TEST_CAPTURE: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

/// Start capturing stdout on this thread (idempotent overwrite).
pub fn test_capture_start() {
    TEST_CAPTURE.with(|c| *c.borrow_mut() = Some(String::new()));
}

/// Stop capture and return everything buffered since [`test_capture_start`].
/// Empty when capture was never started.
pub fn test_capture_take() -> String {
    TEST_CAPTURE.with(|c| c.borrow_mut().take().unwrap_or_default())
}

fn emit_stdout(text: &str) {
    TEST_CAPTURE.with(|c| {
        if let Some(buf) = c.borrow_mut().as_mut() {
            buf.push_str(text);
        } else {
            print!("{text}");
        }
    });
}

fn emit_stdout_line(text: &str) {
    TEST_CAPTURE.with(|c| {
        if let Some(buf) = c.borrow_mut().as_mut() {
            buf.push_str(text);
            buf.push('\n');
        } else {
            println!("{text}");
        }
    });
}

/// Unwrap consecutive `Result::Ok` / `Option::Some` layers for stdout
/// presentation.
///
/// `println(.ok(v))` prints `v` directly instead of `.ok(v)`, and
/// `println(.some(v))` prints `v` instead of `.some(v)`, so standard
/// execution output stays clean. A bare `.none` prints `none`.
/// String interpolation (`"{v}"`), `str(v)`, and `print`/`println`
/// nesting share the same display unwrapping (see
/// `Value::to_display_string`); only `dbg(...)` and explicit `:?` /
/// `:debug` specs keep the full `.ok(...)` / `.some(...)` / `.none`
/// debug representation.
fn for_stdout(mut v: Value, span: Span) -> Result<Value, EvalError> {
    loop {
        match v {
            Value::Result(r) => match *r {
                Ok(inner) => v = inner,
                Err(e) => return Err(err_to_throw(&e.to_string(), span)),
            },
            Value::Option(Some(inner)) => v = *inner,
            Value::Option(None) => return Ok(Value::Str("none".to_string().into())),
            Value::Native(nf) => {
                let mut e = EvalError::new(
                    format!(
                        "cannot print function `{}`: call it with arguments",
                        nf.name
                    ),
                    span,
                );
                e.notes.push(
                    "hint: a bare function name is the function itself, not its result".to_string(),
                );
                return Err(e);
            }
            other => return Ok(other),
        }
    }
}

/// Turn a printed `.err(payload)` into a readable, hinted error.
///
/// Structured `fs:<op>:<code>: <detail>` diagnostics become sentences like
/// `cannot read 'text.txt': no such file or directory` plus a `hint:` note;
/// anything else surfaces verbatim with a generic recovery hint. The CLI
/// renders the returned `EvalError` with span context and ANSI colors.
fn err_to_throw(payload: &str, span: Span) -> EvalError {
    let mut parts = payload.splitn(4, ':');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some("fs"), Some(op), Some(code), Some(detail)) => {
            let detail = detail.trim();
            let verb = match op.trim() {
                "read" | "read_bytes" => "read",
                "write" => "write to",
                "append" => "append to",
                "copy" => "copy",
                "move" | "rename" => "move",
                "remove" | "remove_file" => "remove",
                "mkdir" | "mkdir_all" => "create directory",
                "read_dir" | "readdir" => "list directory",
                "remove_dir_all" => "remove directory",
                "walk_dir" => "walk directory",
                "stat" => "stat",
                "open" => "open",
                "read_chunk" => "read from file",
                "write_chunk" => "write to file",
                "seek" => "seek in file",
                "flush" => "flush file",
                "close" => "close file",
                _ => op.trim(),
            };
            let reason = match code.trim() {
                "not_found" => "no such file or directory",
                "permission_denied" => "permission denied",
                "already_exists" => "file already exists",
                "invalid_input" => "invalid argument",
                "not_empty" => "directory is not empty",
                "closed" => "file handle is closed",
                _ => "input/output error",
            };
            let hint = match code.trim() {
                "not_found" => {
                    "check that the path is correct — relative paths resolve \
                     from the current working directory"
                }
                "permission_denied" => "check read/write permissions for the current user",
                "already_exists" => "remove the existing file first, or pick another path",
                "invalid_input" => {
                    "check the arguments (e.g. File.open mode must be one of r, w, a)"
                }
                "not_empty" => "remove the contents first, or use fs.remove_dir_all",
                "closed" => "the handle was already closed — open it again with File.open",
                _ => "check disk health and available space",
            };
            let mut e = EvalError::new(format!("cannot {verb} '{detail}': {reason}"), span);
            e.notes.push(format!("hint: {hint}"));
            e
        }
        _ => {
            let mut e = EvalError::new(format!("error value printed: {payload}"), span);
            e.notes.push(
                "hint: handle .err explicitly with match to recover instead of aborting"
                    .to_string(),
            );
            e
        }
    }
}

/// `print(v)` — render every argument for display and write to stdout.
/// Space-separated like Python/JS. Zero args renders empty string.
pub(crate) fn print(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    emit_stdout(&render_stdout_args(args, span)?);
    Ok(Value::Unit)
}

/// `println(v)` — like `print` but appends a newline and flushes.
pub(crate) fn println(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    emit_stdout_line(&render_stdout_args(args, span)?);
    Ok(Value::Unit)
}

/// Render every argument for `print`/`println` (#713), space-separated like
/// Python/JS. Zero args renders the empty string (`println()` = newline).
fn render_stdout_args(args: &[Value], span: Span) -> Result<String, EvalError> {
    let mut out = String::new();
    for (i, v) in args.iter().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(&for_stdout(v.clone(), span)?.to_display_string());
    }
    Ok(out)
}

/// `input(prompt?)` — optional prompt, then read a line from stdin.
pub(crate) fn read_line(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    // Optional prompt argument
    if !args.is_empty() {
        let prompt = expect_str(args, 0, "input")?;
        // Under test capture the prompt joins the buffer; otherwise behave
        // exactly as before.
        let capturing = TEST_CAPTURE.with(|c| c.borrow().is_some());
        if capturing {
            emit_stdout(&prompt);
        } else {
            print!("{prompt}");
            std::io::stdout()
                .flush()
                .map_err(|e| EvalError::new(format!("failed to flush stdout: {e}"), span))?;
        }
    }
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .map_err(|e| EvalError::new(format!("failed to read line: {e}"), span))?;
    // Strip the trailing newline (and CR for Windows line endings).
    Ok(Value::Str(
        line.trim_end_matches(['\n', '\r']).to_string().into(),
    ))
}

/// `__zz_io_stdout_write(s)` — raw, unbuffered write of the UTF-8 bytes of
/// `s` to stdout, looping on partial writes. Under `zz test` capture the
/// bytes are buffered instead of written to the real stdout.
pub(crate) fn io_stdout_write(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let s = expect_str(args, 0, "__zz_io_stdout_write")?;
    let captured = TEST_CAPTURE.with(|c| c.borrow().is_some());
    if captured {
        TEST_CAPTURE.with(|c| {
            if let Some(buf) = c.borrow_mut().as_mut() {
                buf.push_str(&s);
            }
        });
    } else {
        std::io::stdout()
            .write_all(s.as_bytes())
            .map_err(|e| EvalError::new(format!("failed to write stdout: {e}"), span))?;
    }
    Ok(Value::Unit)
}

/// `__zz_io_stdout_flush()` — flush the stdout buffer. No-op under test
/// capture (capture is flushed by the test runner).
pub(crate) fn io_stdout_flush(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let captured = TEST_CAPTURE.with(|c| c.borrow().is_some());
    if !captured {
        std::io::stdout()
            .flush()
            .map_err(|e| EvalError::new(format!("failed to flush stdout: {e}"), Span::new(0, 0)))?;
    }
    Ok(Value::Unit)
}

/// `__zz_io_stdin_read_line()` — read one line from stdin (dynamic buffer,
/// no truncation), stripping trailing `\n` and `\r\n`.
///
/// Returns `Result<Str, Str>`: `Ok(line)` on success, `Err("eof")` on EOF,
/// `Err("io")` on a read error.
pub(crate) fn io_stdin_read_line(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let mut buf = String::new();
    match std::io::stdin().read_line(&mut buf) {
        Ok(0) => Ok(Value::Result(Box::new(Err(Value::Str(
            "eof".to_string().into(),
        ))))),
        Ok(_) => {
            buf = buf.trim_end_matches(['\n', '\r']).to_string();
            Ok(Value::Result(Box::new(Ok(Value::Str(buf.into())))))
        }
        Err(_) => Ok(Value::Result(Box::new(Err(Value::Str(
            "io".to_string().into(),
        ))))),
    }
}

/// `__zz_io_format(v)` — render a value for display: unwrap `.ok`/`.some`,
/// print bare `.none` as `none`, keep `.err` as a throwable error.
pub(crate) fn io_format(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let mut v = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument for __zz_io_format", span))?;
    loop {
        match v {
            Value::Result(r) => match *r {
                Ok(inner) => v = inner,
                Err(e) => return Err(err_to_throw(&e.to_string(), span)),
            },
            Value::Option(Some(inner)) => v = *inner,
            Value::Option(None) => return Ok(Value::Str("none".to_string().into())),
            Value::Native(nf) => {
                let mut e = EvalError::new(
                    format!(
                        "cannot format function `{}`: call it with arguments",
                        nf.name
                    ),
                    span,
                );
                e.notes.push(
                    "hint: a bare function name is the function itself, not its result".to_string(),
                );
                return Err(e);
            }
            other => return Ok(Value::Str(other.to_display_string().into())),
        }
    }
}
