//! `std.fs` — comprehensive, non-blocking filesystem module.
//!
//! # Architecture
//!
//! Every operation looks synchronous to ZZ code (`fs.read_to_string(path)`
//! returns its `Result` directly) but never blocks a green-thread executor
//! thread. When called on an executor thread with no interpreter frames above
//! the native (`on_executor() && interp_depth() == 0`), the blocking
//! syscall is submitted to a dedicated I/O worker pool and the task yields
//! via the existing channel-wait protocol (`YieldReason::ChanWait`): the
//! executor parks the task and resumes it when the I/O thread hands the
//! result back through a one-shot channel. Main-thread calls and nested
//! interpreter calls run the syscall inline (topping up the executor when
//! nested so scheduler throughput never collapses). A content-cache hit on
//! a green task also stays inline: it is one `stat` plus an `Arc` bump, and
//! spawning a replacement worker for that would cost more than the probe.
//!
//! # Errors
//!
//! All failures surface as `.err(str)` with a unified, platform-independent
//! shape — `fs:<op>:<code>: <path>` — instead of raw OS `errno` text, so the
//! VM and the AOT C runtime produce identical diagnostics. `<code>` is one
//! of `not_found`, `permission_denied`, `already_exists`, `invalid_input`,
//! `not_empty`, `closed`, or `io_error`.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Condvar, Mutex, OnceLock,
};
use std::time::UNIX_EPOCH;

use zz_runtime::{EvalError, Interp, Span, Value};

use crate::natives::expect_str;

mod cache;
mod dir_cache;
pub(crate) mod path;
pub mod vfs;

// ── Unified error codes ────────────────────────────────────────────────────

/// Map an I/O error to a stable, platform-independent code.
fn fs_code(e: &std::io::Error) -> &'static str {
    use std::io::ErrorKind as K;
    match e.kind() {
        K::NotFound => "not_found",
        K::PermissionDenied => "permission_denied",
        K::AlreadyExists => "already_exists",
        K::InvalidInput | K::InvalidData | K::UnexpectedEof => "invalid_input",
        K::DirectoryNotEmpty => "not_empty",
        // BrokenPipe / Connection* never occur for fs; الجديد IsADirectory /
        // NotADirectory (stable since 1.83 as `IsADirectory`/`NotADirectory`)
        // fall through to `io_error` on older toolchains via the catch-all.
        _ => {
            let msg = e.to_string();
            // `remove_dir_all` on a non-empty dir and friends surface here on
            // some platforms; keep the raw-code contract stable anyway.
            if msg.contains("Directory not empty") {
                "not_empty"
            } else {
                "io_error"
            }
        }
    }
}

/// Build the unified `.err` payload: `fs:<op>:<code>: <path>`.
fn fs_err(op: &str, path: &str, e: &std::io::Error) -> Value {
    err_str(format!("fs:{op}:{}: {path}", fs_code(e)))
}

/// Unified error for two-path ops: `fs:<op>:<code>: <src> -> <dst>`.
fn fs_err2(op: &str, src: &str, dst: &str, e: &std::io::Error) -> Value {
    err_str(format!("fs:{op}:{}: {src} -> {dst}", fs_code(e)))
}

fn ok_unit() -> Value {
    Value::Result(Box::new(Ok(Value::Unit)))
}

fn ok_str(s: String) -> Value {
    Value::Result(Box::new(Ok(Value::Str(std::sync::Arc::new(s)))))
}

fn err_str(msg: String) -> Value {
    Value::Result(Box::new(Err(Value::Str(std::sync::Arc::new(msg)))))
}

fn ok_value(v: Value) -> Value {
    Value::Result(Box::new(Ok(v)))
}

fn ok_str_arc(s: Arc<String>) -> Value {
    Value::Result(Box::new(Ok(Value::Str(s))))
}

/// `fs.read` result from a cached file (shared text on hit).
fn text_result_for(file: &cache::CachedFile, path: &str) -> Value {
    match file.text() {
        Some(s) => ok_str_arc(s),
        None => err_str(format!("fs:read:invalid_input: {path}")),
    }
}

fn bytes_result(file: &cache::CachedFile) -> Value {
    ok_value(Value::Bytes(Box::new(zz_runtime::BytesData::from_shared(
        Arc::clone(file.bytes()),
    ))))
}

// ── I/O worker pool ────────────────────────────────────────────────────────
///
/// Fixed pool of OS threads (one per CPU, capped at 8) draining a shared job
/// queue. Blocking syscalls run here; green tasks yield while they do. Zero
/// third-party dependencies — plain `std::sync::mpsc` + `std::thread`.
type Job = Box<dyn FnOnce() + Send + 'static>;

struct FsPool {
    tx: std::sync::mpsc::Sender<Job>,
}

impl FsPool {
    fn global() -> &'static FsPool {
        static POOL: OnceLock<FsPool> = OnceLock::new();
        POOL.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel::<Job>();
            let rx = Arc::new(Mutex::new(rx));
            let n = std::thread::available_parallelism()
                .map(|n| n.get().clamp(2, 8))
                .unwrap_or(4);
            for _ in 0..n {
                let rx = Arc::clone(&rx);
                std::thread::Builder::new()
                    .name("zz-fs-io".into())
                    .spawn(move || loop {
                        let job = rx.lock().unwrap().recv();
                        match job {
                            Ok(j) => j(),
                            Err(_) => break, // sender dropped: shut down
                        }
                    })
                    .expect("zz-fs-io thread spawn failed");
            }
            FsPool { tx }
        })
    }

    fn submit(job: Job) {
        // The pool lives for the process; a failed send means every worker
        // is gone (only via panics, which are caught per-job below) — run
        // inline so the caller never hangs on a lost job.
        if let Err(std::sync::mpsc::SendError(job)) = Self::global().tx.send(job) {
            job();
        }
    }
}

// ── Green / nested detection ───────────────────────────────────────────────

fn is_green_task() -> bool {
    zz_runtime::value::on_executor() && zz_runtime::value::interp_depth() == 0
}

// ── One-shot channel bridge ────────────────────────────────────────────────
//
// The I/O thread hands the computed `Value` back through a fresh channel;
// the task side reuses the tested `chan.recv` path (fast value or
// `ChanWait` yield). The low-level send below mirrors `chan.send` without
// needing an `Interp` on the I/O thread.

fn fresh_chan() -> Arc<zz_runtime::value::ChanState> {
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    Arc::new(zz_runtime::value::ChanState {
        ring: zz_runtime::lf_chan::LfRing::new(),
        spill: AtomicUsize::new(0),
        spill_cap: AtomicUsize::new(super::concurrency::CHAN_SPILL_CAP),
        green_parked: AtomicBool::new(false),
        cvar_waiters: AtomicUsize::new(0),
        send_parked: AtomicBool::new(false),
        inner: Mutex::new(zz_runtime::value::ChanInner {
            queue: std::collections::VecDeque::new(),
            green_waiters: Vec::new(),
            send_waiters: Vec::new(),
        }),
        senders: AtomicUsize::new(1),
        closed: AtomicBool::new(false),

        cvar: Condvar::new(),
    })
}

fn chan_send_from_io(state: &Arc<zz_runtime::value::ChanState>, v: Value) {
    use std::sync::atomic::Ordering;
    if let Err(back) = state.ring.try_enqueue(v) {
        if state.spill.load(Ordering::Acquire) >= state.spill_cap.load(Ordering::Acquire) {
            // Spill queue full: drop the value rather than grow RSS.
            // (One-shot I/O channel — dropping is acceptable; the task
            // side will time out or fail its recv.)
            return;
        }
        let guard = state.inner.lock().unwrap();
        // `ChanInner.queue` is a VecDeque in this workspace version.
        let mut guard = guard;
        guard.queue.push_back(back);
        state.spill.fetch_add(1, Ordering::Release);
        super::concurrency::service_chan_waiters(state, guard, Span::new(0, 0));
        return;
    }
    let guard = state.inner.lock().unwrap();
    super::concurrency::service_chan_waiters(state, guard, Span::new(0, 0));
}

/// Content-cache probe for a read fast path.
///
/// The probe is one `stat`. A green task runs it inline (spawning a
/// replacement worker per cache hit would cost more than the stat); a
/// nested executor call tops up exactly like `run_fs` does before it
/// blocks inline. Main-thread calls (the common compiler path) do
/// neither.
pub(super) fn probe_cached(path: &str) -> Option<Arc<cache::CachedFile>> {
    if !cache::enabled() {
        return None;
    }
    if !is_green_task() && zz_runtime::value::on_executor() {
        super::concurrency::executor::Executor::top_up();
    }
    cache::probe(path)
}

/// Run `op` to a `Value` without blocking the scheduler.
///
/// - Green task: submit to the I/O pool, then `chan.recv` the one-shot
///   (yields the task until the I/O thread delivers).
/// - Nested on an executor thread: top up a replacement, run inline.
/// - Main thread: run inline.
fn run_fs(
    interp: &mut Interp,
    span: Span,
    op: impl FnOnce() -> Value + Send + 'static,
) -> Result<Value, EvalError> {
    if is_green_task() {
        let state = fresh_chan();
        let tx_state = Arc::clone(&state);
        FsPool::submit(Box::new(move || {
            // A panicking op must never strand the parked task: resume it
            // with a loud `io_error` instead of hanging the scheduler.
            let v =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(op)).unwrap_or_else(|_| {
                    err_str("fs:io_error: worker panic during file operation".to_string())
                });
            chan_send_from_io(&tx_state, v);
        }));
        let mut args = vec![Value::Chan(state)];
        return super::concurrency::chan_recv(interp, &mut args, span);
    }
    if zz_runtime::value::on_executor() {
        super::concurrency::executor::Executor::top_up();
    }
    Ok(op())
}

// ── Streaming file handles ─────────────────────────────────────────────────
//
// Open handles live in a process-wide pool under tag `"file"` (selecting the
// `file.*` method namespace). The pool owns an `Arc<FsFile>` each; `close`
// shuts the OS file and removes the entry so later uses report `closed`.

/// Pool tag for open file handles. Selects the `file.*` method namespace.
pub(crate) const FILE_TAG: &str = "file";

/// An open streaming file: the OS handle plus its origin path.
pub(crate) struct FsFile {
    file: Mutex<Option<std::fs::File>>,
    path: String,
    /// Only writable handles can change the file, so only they need to
    /// invalidate the content cache on flush/close.
    writable: bool,
}

static FILE_POOL: OnceLock<Mutex<HashMap<u64, Arc<FsFile>>>> = OnceLock::new();
static NEXT_FILE_ID: AtomicU64 = AtomicU64::new(1);

/// Cap on file pool entries so tests that open many files cannot grow RSS
/// without bound across the single-process test suite.
const MAX_FILE_ENTRIES: usize = 4096;

fn file_pool() -> &'static Mutex<HashMap<u64, Arc<FsFile>>> {
    FILE_POOL.get_or_init(|| Mutex::new(HashMap::new()))
}

fn file_alloc(file: std::fs::File, path: String, writable: bool) -> u64 {
    let mut pool = file_pool().lock().unwrap();
    if pool.len() >= MAX_FILE_ENTRIES {
        pool.clear();
    }
    drop(pool);
    let id = NEXT_FILE_ID.fetch_add(1, Ordering::SeqCst);
    assert!(id != 0, "fs file id counter exhausted");
    file_pool().lock().unwrap().insert(
        id,
        Arc::new(FsFile {
            file: Mutex::new(Some(file)),
            path,
            writable,
        }),
    );
    id
}

fn file_lookup(id: u64) -> Option<Arc<FsFile>> {
    file_pool().lock().unwrap().get(&id).cloned()
}

fn file_drop(id: u64) -> bool {
    file_pool().lock().unwrap().remove(&id).is_some()
}

fn expect_file(
    args: &mut Vec<Value>,
    i: usize,
    op: &str,
    name: &str,
) -> Result<Result<(u64, Arc<FsFile>), Value>, EvalError> {
    let handle = match args.get(i) {
        Some(Value::Opaque(h)) if h.tag == FILE_TAG => h.clone(),
        Some(other) => {
            return Err(EvalError::new(
                format!("`{name}` expects a file handle, found `{other}`"),
                Span::new(0, 0),
            ));
        }
        None => {
            return Err(EvalError::new(
                format!("missing argument for `{name}`"),
                Span::new(0, 0),
            ));
        }
    };
    match file_lookup(handle.id) {
        Some(f) => Ok(Ok((handle.id, f))),
        // Unknown or already-closed ids are soft unified `.err` values
        // (`fs:<op>:closed`, no handle ids — ids differ across engines and
        // must never leak into compared output), never hard errors.
        None => Ok(Err(err_str(format!("fs:{op}:closed")))),
    }
}

fn file_value(id: u64) -> Value {
    ok_value(Value::Opaque(Box::new(zz_native_rt::Handle {
        tag: FILE_TAG.to_string(),
        id,
    })))
}

// ── Basic operations ───────────────────────────────────────────────────────

pub(crate) fn fs_read_file(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.read_file")?;
    // Hot path: unchanged file already in the content cache. One stat +
    // Arc bump instead of open/read/validate, on the caller's thread.
    if let Some(file) = probe_cached(&path) {
        return Ok(text_result_for(&file, &path));
    }
    // Inline read: avoids I/O-pool hop + channel round-trip (~10-50µs
    // saved per file). Local FS reads complete in microseconds; blocking
    // an executor thread briefly is far cheaper than the pool hop.
    match std::fs::read(&path) {
        Ok(bytes) => Ok(match String::from_utf8(bytes) {
            Ok(text) => ok_str(text),
            Err(_) => err_str(format!("fs:read:invalid_input: {path}")),
        }),
        Err(e) => Ok(fs_err("read", &path, &e)),
    }
}

pub(crate) fn fs_read_bytes(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.read_bytes")?;
    if let Some(file) = probe_cached(&path) {
        return Ok(bytes_result(&file));
    }
    // Inline read: avoids I/O-pool hop + channel round-trip.
    match std::fs::read(&path) {
        Ok(bytes) => Ok(bytes_result_bytes(&bytes)),
        Err(e) => Ok(fs_err("read_bytes", &path, &e)),
    }
}

/// Build a bytes result from raw bytes without cache lookup.
fn bytes_result_bytes(bytes: &[u8]) -> Value {
    ok_value(Value::Bytes(Box::new(zz_runtime::BytesData::from_shared(
        Arc::new(bytes.to_vec()),
    ))))
}

// std.fs.scan_counts(path, markers, bstart, bend, nested, whole) —
// fused read + binary-sniff + line classification in one native call:
// one interpreter-boundary crossing per file instead of read + NUL
// check + classify. Returns `Result<[lines, code, comments, blanks,
// binary]>`: `binary` is 1 when a NUL byte is present (counts zeroed,
// caller skips — mirrors the `read_to_string` + `has_nul` + `classify`
// composition). Missing/unreadable files and invalid UTF-8 are `.err`
// (`fs:scan_counts:<code>: <path>`, same codes as `read_to_string`).
/// Owned marker strings for the fused file natives (`scan_counts`,
/// `is_generated`): parsed up front so the `run_fs` closure owns
/// everything it touches (`Send + 'static`).
fn parse_markers(raw: &[Value], op: &str) -> Result<Vec<String>, EvalError> {
    let mut markers: Vec<String> = Vec::with_capacity(raw.len());
    for m in raw {
        match m {
            Value::Str(s) => markers.push((**s).clone()),
            other => {
                return Err(EvalError::new(
                    format!("`{op}` expects marker strings, found `{other}`"),
                    Span::new(0, 0),
                ));
            }
        }
    }
    Ok(markers)
}

pub(crate) fn fs_scan_counts(
    interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    const OP: &str = "std.fs.scan_counts";
    let path = crate::natives::expect_str(args, 0, OP)?;
    let raw_markers = crate::natives::expect_array(args, 1, OP)?;
    let bstart = crate::natives::expect_str(args, 2, OP)?;
    let bend = crate::natives::expect_str(args, 3, OP)?;
    let nested = match crate::natives::arg(args, 4, OP)? {
        Value::Bool(b) => *b,
        other => {
            return Err(EvalError::new(
                format!("`{OP}` expects booleans, found `{other}`"),
                Span::new(0, 0),
            ));
        }
    };
    let whole = match crate::natives::arg(args, 5, OP)? {
        Value::Bool(b) => *b,
        other => {
            return Err(EvalError::new(
                format!("`{OP}` expects booleans, found `{other}`"),
                Span::new(0, 0),
            ));
        }
    };
    let markers: Vec<String> = parse_markers(&raw_markers, OP)?;
    // Cache hit: the classify pass is pure CPU, so run it on the caller's
    // thread instead of paying an I/O-pool round-trip for no I/O.
    if let Some(file) = probe_cached(&path) {
        return Ok(scan_counts_from(
            &file, &path, &markers, &bstart, &bend, nested, whole,
        ));
    }
    run_fs(interp, span, move || match cache::read_uncached(&path) {
        Ok(file) => scan_counts_from(&file, &path, &markers, &bstart, &bend, nested, whole),
        Err(e) => fs_err("scan_counts", &path, &e),
    })
}

/// Classify one cached file. Shared by the synchronous cache-hit path and
/// the I/O-pool miss path so both produce byte-identical results.
fn scan_counts_from(
    file: &cache::CachedFile,
    path: &str,
    markers: &[String],
    bstart: &str,
    bend: &str,
    nested: bool,
    whole: bool,
) -> Value {
    // NUL is valid UTF-8 but marks binary (same skip as `has_nul`).
    // Both checks are memoized in the cache entry.
    if file.has_nul() {
        return ok_value(Value::Array(std::sync::Arc::new(vec![
            Value::Int(0),
            Value::Int(0),
            Value::Int(0),
            Value::Int(0),
            Value::Int(1),
        ])));
    }
    // Strict UTF-8 like `read_to_string`: non-UTF8 is unreadable.
    if !file.is_utf8() {
        return err_str(format!("fs:scan_counts:invalid_input: {path}"));
    }
    let bytes = file.bytes();
    let marker_refs: Vec<&[u8]> = markers.iter().map(|m| m.as_bytes()).collect();
    // `is_utf8` already validated this exact immutable buffer.
    let (lines, code, comments, blanks) = super::str_mod::classify_bytes(
        bytes,
        &marker_refs,
        bstart.as_bytes(),
        bend.as_bytes(),
        nested,
        whole,
    );
    ok_value(Value::Array(std::sync::Arc::new(vec![
        Value::Int(lines),
        Value::Int(code),
        Value::Int(comments),
        Value::Int(blanks),
        Value::Int(0),
    ])))
}

// Thresholds for the generated-content heuristic (mirror zcc's
// `walker.is_generated_content`, the spec): minified gate fires only
// on tiny files, header scan covers at most the first lines.
const GEN_MIN_LINE_LEN: usize = 2000;
const GEN_TINY_LINES: usize = 3;
const GEN_HEAD_LINES: usize = 5;

/// ASCII lowercase one byte (C twin does the same; equivalent to full
/// Unicode lowering for ASCII-only marker sets — see below).
fn ascii_lower_byte(c: u8) -> u8 {
    if c.is_ascii_uppercase() {
        c + 32
    } else {
        c
    }
}

/// Char count of valid UTF-8 (continuation bytes skipped).
fn utf8_char_count(bytes: &[u8]) -> usize {
    bytes.iter().filter(|b| **b & 0xC0 != 0x80).count()
}

// std.fs.is_generated(path, markers) — whole-file generated-content
// heuristic in one native call: minified tiny files (longest line over
// the gate) and case-insensitive header markers in the first lines.
// Returns `Result<bool>`: unreadable files are `.err`
// (`fs:is_generated:<code>: <path>`, same codes as `read_to_string`);
// NUL bytes and invalid UTF-8 report `false` (callers check those via
// `scan_counts` first; both are deterministic here).
// Byte-exact port of zcc's `walker.is_generated_content`, including
// split_lines artifact-drop (trailing newline adds no line) and
// char-count longest lines. The markers are matched ASCII-lowercased:
// safe because the marker set is ASCII-only — non-ASCII bytes never
// equal ASCII marker bytes, and no casing pair unfolds a non-ASCII
// char into marker-continuing ASCII (pinned: İ/ﬁ/ß/Kelvin headers).
pub(crate) fn fs_is_generated(
    interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    const OP: &str = "std.fs.is_generated";
    let path = crate::natives::expect_str(args, 0, OP)?;
    let raw_markers = crate::natives::expect_array(args, 1, OP)?;
    let markers: Vec<String> = parse_markers(&raw_markers, OP)?;
    // Cache hit after `scan_counts` is pure CPU (checks memoized): stay on
    // the caller's thread instead of round-tripping through the I/O pool.
    if let Some(file) = probe_cached(&path) {
        return Ok(is_generated_from(&file, &markers));
    }
    run_fs(interp, span, move || match cache::read_uncached(&path) {
        Ok(file) => is_generated_from(&file, &markers),
        Err(e) => fs_err("is_generated", &path, &e),
    })
}

/// Whole-file heuristic on an immutable cached buffer. Shared by the
/// synchronous cache-hit path and the I/O-pool miss path.
fn is_generated_from(file: &cache::CachedFile, markers: &[String]) -> Value {
    // NUL / invalid UTF-8 / empty all report false. Checks are memoized,
    // so a repeat call after `scan_counts` does no I/O and no re-scan of
    // the buffer. `bytes` stays alive for the whole heuristic.
    let bytes = file.bytes();
    if file.has_nul() || !file.is_utf8() || bytes.is_empty() {
        return ok_value(Value::Bool(false));
    }
    // Line ends walked once (head gate needs at most GEN_HEAD_LINES).
    let mut eols: Vec<usize> = Vec::new();
    let mut pos = 0;
    while eols.len() < GEN_HEAD_LINES {
        match memchr::memmem::find(&bytes[pos..], b"\n") {
            Some(rel) => {
                pos += rel + 1;
                eols.push(pos - 1);
                if pos >= bytes.len() {
                    break;
                }
            }
            None => break,
        }
    }
    // Total lines with artifact-drop: trailing newline adds no line.
    // Fewer than GEN_HEAD_LINES newlines means the tail was seen, so
    // the count is exact; 5 found guarantees more than tiny either way.
    let mut tiny = false;
    let mut n = 0usize;
    if eols.len() < GEN_HEAD_LINES {
        n = if bytes.ends_with(b"\n") {
            eols.len()
        } else {
            eols.len() + 1
        };
        tiny = true;
    }
    if tiny && n <= GEN_TINY_LINES {
        // Longest line in chars (ZZ `len()` counts chars, and bytes
        // overcount multibyte text).
        let mut longest = 0usize;
        let mut prev = 0usize;
        for &e in &eols {
            longest = longest.max(utf8_char_count(&bytes[prev..e]));
            prev = e + 1;
        }
        longest = longest.max(utf8_char_count(&bytes[prev..]));
        if longest > GEN_MIN_LINE_LEN {
            return ok_value(Value::Bool(true));
        }
        // Tiny file: the head below covers all of its lines.
    }
    let head_end = if eols.len() == GEN_HEAD_LINES {
        eols[GEN_HEAD_LINES - 1] + 1
    } else {
        bytes.len()
    };
    let low: Vec<u8> = bytes[..head_end]
        .iter()
        .map(|b| ascii_lower_byte(*b))
        .collect();
    let hit = markers
        .iter()
        .any(|m| !m.is_empty() && memchr::memmem::find(&low, m.as_bytes()).is_some());
    ok_value(Value::Bool(hit))
}

pub(crate) fn fs_write_file(
    interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.write_file")?;
    let contents = expect_str(args, 1, "std.fs.write_file")?;
    cache::invalidate(&path);
    dir_cache::invalidate(&path);
    run_fs(interp, span, move || {
        match std::fs::write(&path, contents) {
            Ok(()) => ok_unit(),
            Err(e) => fs_err("write", &path, &e),
        }
    })
}

pub(crate) fn fs_append(
    interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.append")?;
    let contents = expect_str(args, 1, "std.fs.append")?;
    cache::invalidate(&path);
    dir_cache::invalidate(&path);
    run_fs(interp, span, move || {
        let res = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut f| f.write_all(contents.as_bytes()));
        match res {
            Ok(()) => ok_unit(),
            Err(e) => fs_err("append", &path, &e),
        }
    })
}

pub(crate) fn fs_copy(
    interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let src = expect_str(args, 0, "std.fs.copy")?;
    let dst = expect_str(args, 1, "std.fs.copy")?;
    cache::invalidate(&dst);
    dir_cache::invalidate(&dst);
    dir_cache::invalidate(&src);
    run_fs(interp, span, move || match std::fs::copy(&src, &dst) {
        Ok(_) => ok_unit(),
        Err(e) => fs_err2("copy", &src, &dst, &e),
    })
}

pub(crate) fn fs_move(
    interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let src = expect_str(args, 0, "std.fs.move")?;
    let dst = expect_str(args, 1, "std.fs.move")?;
    cache::invalidate(&src);
    cache::invalidate(&dst);
    dir_cache::invalidate(&src);
    dir_cache::invalidate(&dst);
    run_fs(interp, span, move || match std::fs::rename(&src, &dst) {
        Ok(()) => ok_unit(),
        Err(e) => fs_err2("move", &src, &dst, &e),
    })
}

pub(crate) fn fs_exists(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.exists")?;
    // Metadata probe: no pool hop needed (single stat syscall, no content).
    Ok(Value::Bool(std::path::Path::new(&path).exists()))
}

pub(crate) fn fs_is_file(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.is_file")?;
    Ok(Value::Bool(
        std::fs::metadata(&path).is_ok_and(|m| m.is_file()),
    ))
}

pub(crate) fn fs_is_dir(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.is_dir")?;
    Ok(Value::Bool(
        std::fs::metadata(&path).is_ok_and(|m| m.is_dir()),
    ))
}

pub(crate) fn fs_remove_file(
    interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.remove_file")?;
    cache::invalidate(&path);
    dir_cache::invalidate(&path);
    run_fs(interp, span, move || match std::fs::remove_file(&path) {
        Ok(()) => ok_unit(),
        Err(e) => fs_err("remove_file", &path, &e),
    })
}

// ── Directory management ───────────────────────────────────────────────────

pub(crate) fn fs_mkdir(
    interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.mkdir")?;
    cache::invalidate(&path);
    dir_cache::invalidate(&path);
    run_fs(interp, span, move || match std::fs::create_dir(&path) {
        Ok(()) => ok_unit(),
        Err(e) => fs_err("mkdir", &path, &e),
    })
}

pub(crate) fn fs_mkdir_all(
    interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.mkdir_all")?;
    cache::invalidate(&path);
    dir_cache::invalidate(&path);
    run_fs(interp, span, move || match std::fs::create_dir_all(&path) {
        Ok(()) => ok_unit(),
        Err(e) => fs_err("mkdir_all", &path, &e),
    })
}

fn sorted_dir_entries(path: &str) -> Result<Vec<String>, std::io::Error> {
    // Cache hit: one stat + clone instead of read_dir + per-entry stat + sort.
    if let Some(cached) = dir_cache::probe(path) {
        return Ok(cached.entries.iter().map(|(n, _)| n.clone()).collect());
    }
    let mut entries: Vec<(String, bool)> = Vec::new();
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let is_dir = entry.file_type()?.is_dir();
        entries.push((name, is_dir));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let out: Vec<String> = entries.iter().map(|(n, _)| n.clone()).collect();
    // Populate cache for repeat listings.
    if let Ok(meta) = std::fs::metadata(path) {
        if let Some(fp) = dir_cache::fingerprint(&meta) {
            let _ = dir_cache::insert(path, fp, entries);
        }
    }
    Ok(out)
}

pub(crate) fn fs_read_dir(
    interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.read_dir")?;
    run_fs(interp, span, move || match sorted_dir_entries(&path) {
        Ok(names) => ok_value(Value::Array(std::sync::Arc::new(
            names
                .into_iter()
                .map(|n| Value::Str(std::sync::Arc::new(n)))
                .collect(),
        ))),
        Err(e) => fs_err("read_dir", &path, &e),
    })
}

pub(crate) fn fs_remove_dir_all(
    interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.remove_dir_all")?;
    cache::invalidate_prefix(&path);
    dir_cache::invalidate_prefix(&path);
    run_fs(interp, span, move || match std::fs::remove_dir_all(&path) {
        Ok(()) => ok_unit(),
        Err(e) => fs_err("remove_dir_all", &path, &e),
    })
}

fn walk_sorted(root: &str) -> Result<Vec<String>, std::io::Error> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_string()];
    while let Some(dir) = stack.pop() {
        let entries: Vec<(String, bool)> = if let Some(cached) = dir_cache::probe(&dir) {
            // Cache stores basenames; construct full paths for traversal.
            cached
                .entries
                .iter()
                .map(|(name, is_dir)| (format!("{dir}/{name}"), *is_dir))
                .collect()
        } else {
            let mut entries: Vec<(String, bool)> = Vec::new();
            for entry in std::fs::read_dir(&dir)? {
                let entry = entry?;
                let p = entry.path();
                let s = p.to_string_lossy().into_owned();
                let is_dir = entry.file_type()?.is_dir();
                entries.push((s, is_dir));
            }
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            // Populate cache for repeat walk_dir scans.
            if let Ok(meta) = std::fs::metadata(&dir) {
                if let Some(fp) = dir_cache::fingerprint(&meta) {
                    let _ = dir_cache::insert(&dir, fp, entries.clone());
                }
            }
            entries
        };
        // Push dirs so traversal continues; final out.sort() below orders
        // everything globally, so per-directory ordering is unnecessary.
        for (s, is_dir) in entries.iter() {
            if *is_dir {
                stack.push(s.clone());
            }
        }
        for (s, _) in entries {
            out.push(s);
        }
    }
    // Single global sort: O(n log n) instead of per-dir sorts + final sort.
    out.sort();
    Ok(out)
}

pub(crate) fn fs_walk_dir(
    interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.walk_dir")?;
    run_fs(interp, span, move || match walk_sorted(&path) {
        Ok(paths) => ok_value(Value::Array(std::sync::Arc::new(
            paths
                .into_iter()
                .map(|p| Value::Str(std::sync::Arc::new(p)))
                .collect(),
        ))),
        Err(e) => fs_err("walk_dir", &path, &e),
    })
}

// ── Metadata ───────────────────────────────────────────────────────────────

fn ms_since_epoch(t: std::time::SystemTime) -> String {
    t.duration_since(UNIX_EPOCH)
        .map(|d| (d.as_millis()).to_string())
        .unwrap_or_else(|_| "0".to_string())
}

pub(crate) fn fs_stat(
    interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.stat")?;
    run_fs(interp, span, move || match std::fs::metadata(&path) {
        Ok(m) => {
            let modified = m
                .modified()
                .map(ms_since_epoch)
                .unwrap_or_else(|_| "0".into());
            let created = m
                .created()
                .map(ms_since_epoch)
                .unwrap_or_else(|_| "0".into());
            let pairs = vec![
                (
                    Value::Str(std::sync::Arc::new("size".to_string())),
                    Value::Str(std::sync::Arc::new(m.len().to_string())),
                ),
                (
                    Value::Str(std::sync::Arc::new("modified_ms".to_string())),
                    Value::Str(std::sync::Arc::new(modified)),
                ),
                (
                    Value::Str(std::sync::Arc::new("created_ms".to_string())),
                    Value::Str(std::sync::Arc::new(created)),
                ),
                (
                    Value::Str(std::sync::Arc::new("is_file".to_string())),
                    Value::Str(std::sync::Arc::new(m.is_file().to_string())),
                ),
                (
                    Value::Str(std::sync::Arc::new("is_dir".to_string())),
                    Value::Str(std::sync::Arc::new(m.is_dir().to_string())),
                ),
                (
                    Value::Str(std::sync::Arc::new("readonly".to_string())),
                    Value::Str(std::sync::Arc::new(m.permissions().readonly().to_string())),
                ),
            ];
            ok_value(Value::Dict(std::sync::Arc::new(
                zz_runtime::DictData::from_entries(pairs),
            )))
        }
        Err(e) => fs_err("stat", &path, &e),
    })
}

// ── Streaming handles ──────────────────────────────────────────────────────

pub(crate) fn fs_open(
    interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.open")?;
    let mode = expect_str(args, 1, "std.fs.open")?;
    if !matches!(mode.as_str(), "r" | "w" | "a") {
        return Ok(err_str(format!(
            "fs:open:invalid_input: {path} (mode must be one of r, w, a)"
        )));
    }
    if mode != "r" {
        cache::invalidate(&path);
    }
    run_fs(interp, span, move || {
        let opened = match mode.as_str() {
            "r" => std::fs::File::open(&path),
            "w" => std::fs::File::create(&path),
            _ => std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path),
        };
        let writable = mode != "r";
        match opened {
            Ok(f) => file_value(file_alloc(f, path, writable)),
            Err(e) => fs_err("open", &path, &e),
        }
    })
}

pub(crate) fn file_read_chunk(
    interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let (id, handle) = match expect_file(args, 0, "read_chunk", "file.read_chunk")? {
        Ok(open) => open,
        Err(closed) => return Ok(closed),
    };
    let n: usize = match args.get(1) {
        Some(Value::Int(n)) if *n >= 0 => (*n as usize).min(8 * 1024 * 1024),
        Some(other) => {
            return Err(EvalError::new(
                format!("`file.read_chunk` expects a non-negative int limit, found `{other}`"),
                span,
            ));
        }
        None => {
            return Err(EvalError::new(
                "missing argument `n` for `file.read_chunk`",
                span,
            ));
        }
    };
    let path = handle.path.clone();
    run_fs(interp, span, move || {
        let Some(f) = file_lookup(id) else {
            return err_str("fs:read_chunk:closed".to_string());
        };
        let mut guard = f.file.lock().unwrap();
        let Some(fp) = guard.as_mut() else {
            return err_str("fs:read_chunk:closed".to_string());
        };
        let mut buf = vec![0u8; n];
        match fp.read(&mut buf) {
            Ok(0) => ok_str(String::new()),
            Ok(k) => {
                buf.truncate(k);
                ok_str(String::from_utf8_lossy(&buf).into_owned())
            }
            Err(e) => err_str(format!("fs:read_chunk:{}: {path}", fs_code(&e))),
        }
    })
}

pub(crate) fn file_write_chunk(
    interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let (id, handle) = match expect_file(args, 0, "write_chunk", "file.write_chunk")? {
        Ok(open) => open,
        Err(closed) => return Ok(closed),
    };
    let data = expect_str(args, 1, "file.write_chunk")?;
    let path = handle.path.clone();
    if handle.writable {
        cache::invalidate(&path);
    }
    run_fs(interp, span, move || {
        let Some(f) = file_lookup(id) else {
            return err_str("fs:write_chunk:closed".to_string());
        };
        let mut guard = f.file.lock().unwrap();
        let Some(fp) = guard.as_mut() else {
            return err_str("fs:write_chunk:closed".to_string());
        };
        match fp.write_all(data.as_bytes()) {
            Ok(()) => ok_value(Value::Int(data.len() as i64)),
            Err(e) => err_str(format!("fs:write_chunk:{}: {path}", fs_code(&e))),
        }
    })
}

pub(crate) fn file_seek(
    interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let (id, handle) = match expect_file(args, 0, "seek", "file.seek")? {
        Ok(open) => open,
        Err(closed) => return Ok(closed),
    };
    let pos: u64 = match args.get(1) {
        Some(Value::Int(n)) if *n >= 0 => *n as u64,
        Some(other) => {
            return Err(EvalError::new(
                format!("`file.seek` expects a non-negative int offset, found `{other}`"),
                span,
            ));
        }
        None => {
            return Err(EvalError::new(
                "missing argument `pos` for `file.seek`",
                span,
            ));
        }
    };
    let path = handle.path.clone();
    run_fs(interp, span, move || {
        let Some(f) = file_lookup(id) else {
            return err_str("fs:seek:closed".to_string());
        };
        let mut guard = f.file.lock().unwrap();
        let Some(fp) = guard.as_mut() else {
            return err_str("fs:seek:closed".to_string());
        };
        match fp.seek(SeekFrom::Start(pos)) {
            Ok(p) => ok_value(Value::Int(p as i64)),
            Err(e) => err_str(format!("fs:seek:{}: {path}", fs_code(&e))),
        }
    })
}

pub(crate) fn file_flush(
    interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let (id, handle) = match expect_file(args, 0, "flush", "file.flush")? {
        Ok(open) => open,
        Err(closed) => return Ok(closed),
    };
    let path = handle.path.clone();
    if handle.writable {
        cache::invalidate(&path);
    }
    run_fs(interp, span, move || {
        let Some(f) = file_lookup(id) else {
            return err_str("fs:flush:closed".to_string());
        };
        let mut guard = f.file.lock().unwrap();
        let Some(fp) = guard.as_mut() else {
            return err_str("fs:flush:closed".to_string());
        };
        match fp.flush() {
            Ok(()) => ok_unit(),
            Err(e) => err_str(format!("fs:flush:{}: {path}", fs_code(&e))),
        }
    })
}

pub(crate) fn file_close(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    // Idempotent: closing an already-closed handle is a soft `.ok` (both
    // engines agree — close never fails the program).
    let Ok((id, handle)) = expect_file(args, 0, "close", "file.close")? else {
        return Ok(ok_unit());
    };
    if handle.writable {
        cache::invalidate(&handle.path);
    }
    // Flush best-effort, take the OS handle (dropping closes the fd), and
    // remove the pool entry.
    if let Ok(mut guard) = handle.file.lock() {
        if let Some(mut fp) = guard.take() {
            let _ = fp.flush();
        }
    }
    file_drop(id);
    Ok(ok_unit())
}

// ── Binary-safe chunked read ───────────────────────────────────────────────
//
// `file.read_chunk` returns UTF-8 text (lossy on arbitrary bytes by
// construction — `String` cannot hold them). `read_chunk_bytes` is the
// binary twin: raw bytes as `[int]`, mirroring `fs.read_bytes`. Empty
// array at EOF, same 8MB clamp, same `closed` diagnostics.

pub(crate) fn file_read_chunk_bytes(
    interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let (id, handle) = match expect_file(args, 0, "read_chunk_bytes", "file.read_chunk_bytes")? {
        Ok(open) => open,
        Err(closed) => return Ok(closed),
    };
    let n: usize = match args.get(1) {
        Some(Value::Int(n)) if *n >= 0 => (*n as usize).min(8 * 1024 * 1024),
        Some(other) => {
            return Err(EvalError::new(
                format!(
                    "`file.read_chunk_bytes` expects a non-negative int limit, found `{other}`"
                ),
                span,
            ));
        }
        None => {
            return Err(EvalError::new(
                "missing argument `n` for `file.read_chunk_bytes`",
                span,
            ));
        }
    };
    let path = handle.path.clone();
    run_fs(interp, span, move || {
        let Some(f) = file_lookup(id) else {
            return err_str("fs:read_chunk_bytes:closed".to_string());
        };
        let mut guard = f.file.lock().unwrap();
        let Some(fp) = guard.as_mut() else {
            return err_str("fs:read_chunk_bytes:closed".to_string());
        };
        let mut buf = vec![0u8; n];
        match fp.read(&mut buf) {
            Ok(k) => {
                buf.truncate(k);
                ok_value(Value::Bytes(Box::new(zz_runtime::BytesData::from_vec(buf))))
            }
            Err(e) => err_str(format!("fs:read_chunk_bytes:{}: {path}", fs_code(&e))),
        }
    })
}

// ── Cross-platform path lexing ─────────────────────────────────────────────
//
// Pure string operations (no I/O): safe to run inline, never touch the I/O
// pool. Style resolves dynamically from `sys.os()` (`"windows"` →
// backslash) so behavior follows the execution host, not the build host.

fn path_style() -> path::Style {
    path::style_for_os(zz_native_rt::sys::os())
}

pub(crate) fn fs_normalize(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let p = expect_str(args, 0, "std.fs.normalize")?;
    Ok(Value::Str(std::sync::Arc::new(path::normalize(
        &p,
        path_style(),
    ))))
}

pub(crate) fn fs_join(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let a = expect_str(args, 0, "std.fs.join")?;
    let b = expect_str(args, 1, "std.fs.join")?;
    Ok(Value::Str(std::sync::Arc::new(path::join(
        &a,
        &b,
        path_style(),
    ))))
}

pub(crate) fn fs_basename(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let p = expect_str(args, 0, "std.fs.basename")?;
    Ok(Value::Str(std::sync::Arc::new(path::basename(
        &p,
        path_style(),
    ))))
}

pub(crate) fn fs_dirname(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let p = expect_str(args, 0, "std.fs.dirname")?;
    Ok(Value::Str(std::sync::Arc::new(path::dirname(
        &p,
        path_style(),
    ))))
}

pub(crate) fn fs_is_absolute(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let p = expect_str(args, 0, "std.fs.is_absolute")?;
    Ok(Value::Bool(path::is_absolute(&p, path_style())))
}

pub(crate) fn fs_extension(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let p = expect_str(args, 0, "std.fs.extension")?;
    Ok(Value::Str(std::sync::Arc::new(path::extension(
        &p,
        path_style(),
    ))))
}
