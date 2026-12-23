use std::io::Write;

use crate::natives::expect_str;
use zz_runtime::{EvalError, Interp, Span, Value};

// Per-test stdout capture for `zz test` (thread-local: parallel tests
// each capture on their own worker thread).
//
// While active, `__zz_io_stdout_write` (used by pure-ZZ
// `print`/`println`/`input`) appends to the buffer instead of the real
// stdout; the runner shows it only for failed tests (or live with
// `--nocapture`, which never activates capture). Outside tests the buffer
// is absent and output flows straight through, so `zz run` and the REPL are
// unaffected.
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
