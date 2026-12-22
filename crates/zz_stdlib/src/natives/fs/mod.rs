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

use std::ffi::c_int;

use zz_native_rt::cabi::{
    cvalue_str, cvalue_to_bytes, cvalue_to_string, zz_vbox_release, CValue, TAG_ARRAY, TAG_BOOL,
    TAG_BYTES, TAG_DICT, TAG_INT, TAG_RESULT_ERR, TAG_RESULT_OK, TAG_STR, TAG_UNIT,
};
use zz_runtime::{BytesData, EvalError, Interp, Span, Value};

use crate::natives::expect_str;

mod cache;
mod dir_cache;
pub(crate) mod path;
pub mod vfs;

pub(crate) const FILE_TAG: &str = "file";

/// Decode a C result variant into `Option<Result<Value, Value>>`.
/// Mirrors `net/tls.rs::decode_result` but also handles arrays, dicts, bytes.
fn decode_result(cv: CValue) -> Option<Result<Value, Value>> {
    match cv.tag {
        TAG_RESULT_OK => {
            let inner_ptr = cv.payload as *mut CValue;
            if inner_ptr.is_null() {
                return None;
            }
            let inner = unsafe { inner_ptr.read_unaligned() };
            let v = decode_inner(inner);
            unsafe { zz_vbox_release(inner_ptr) };
            v.map(Ok)
        }
        TAG_RESULT_ERR => {
            let inner_ptr = cv.payload as *mut CValue;
            if inner_ptr.is_null() {
                return None;
            }
            let inner = unsafe { inner_ptr.read_unaligned() };
            let msg = cvalue_to_string(inner).unwrap_or_default();
            unsafe { zz_vbox_release(inner_ptr) };
            Some(Err(Value::Str(msg.into())))
        }
        _ => None,
    }
}

/// Decode a plain (non-variant) CValue into a Value (may return None for
/// unsupported tags).
fn decode_inner(cv: CValue) -> Option<Value> {
    match cv.tag {
        TAG_UNIT => Some(Value::Unit),
        TAG_INT => Some(Value::Int(cv.payload as i64)),
        TAG_BOOL => Some(Value::Bool(cv.payload != 0)),
        TAG_STR => Some(Value::Str(cvalue_to_string(cv).unwrap_or_default().into())),
        TAG_BYTES => {
            let b = cvalue_to_bytes(cv).unwrap_or_default();
            Some(Value::Bytes(Box::new(BytesData::from_vec(b))))
        }
        TAG_ARRAY => {
            let mut out = Vec::new();
            if let Some(ptr) = cv.as_array_ptr() {
                let len = unsafe { zz_native_rt::cabi::zz_array_len(ptr) };
                for i in 0..len {
                    let mut err: c_int = 0;
                    let item = unsafe { zz_native_rt::cabi::zz_array_at(cv, i, &mut err) };
                    if let Some(v) = decode_inner(item) {
                        unsafe { zz_native_rt::cabi::zz_value_release(item) };
                        out.push(v);
                    }
                }
            }
            Some(Value::Array(std::sync::Arc::new(out)))
        }
        TAG_DICT => {
            let mut err_out: c_int = 0;
            let entries_cv = unsafe { zz_native_rt::cabi::zz_dict_entries(cv, &mut err_out) };
            let mut pairs = Vec::new();
            if let Some(Value::Array(items)) = decode_inner(entries_cv) {
                unsafe { zz_native_rt::cabi::zz_value_release(entries_cv) };
                let items = std::sync::Arc::try_unwrap(items).unwrap_or_else(|a| (*a).clone());
                for kv in items {
                    if let Value::Array(kvs) = kv {
                        if kvs.len() >= 2 {
                            pairs.push((kvs[0].clone(), kvs[1].clone()));
                        }
                    }
                }
            } else {
                unsafe { zz_native_rt::cabi::zz_value_release(entries_cv) };
                return None;
            }
            Some(Value::Dict(std::sync::Arc::new(
                zz_runtime::DictData::from_entries(pairs),
            )))
        }
        _ => None,
    }
}

/// Call a `zz_fs_*` FFI function returning a result variant; map err/closed.
fn call_fs(name: &str, span: Span, cv: CValue, err: c_int) -> Result<Value, EvalError> {
    if err != 0 {
        return Err(EvalError::new(format!("{name}: native call failed"), span));
    }
    match decode_result(cv) {
        Some(Ok(v)) => Ok(Value::Result(Box::new(Ok(v)))),
        Some(Err(Value::Str(msg))) => Ok(Value::Result(Box::new(Err(Value::Str(msg.clone()))))),
        Some(Err(_)) => Err(EvalError::new(
            format!("`{name}`: unexpected error value from fs FFI"),
            span,
        )),
        None => Err(EvalError::new(
            format!("`{name}`: unexpected result from fs FFI"),
            span,
        )),
    }
}

extern "C" {
    /// Canonical C implementation shared with AOT (single source of truth).
    fn zz_fs_read(path: CValue, err: *mut c_int) -> CValue;
    fn zz_fs_read_bytes(path: CValue, err: *mut c_int) -> CValue;
    fn zz_fs_write(path: CValue, data: CValue, err: *mut c_int) -> CValue;
    fn zz_fs_append(path: CValue, data: CValue, err: *mut c_int) -> CValue;
    fn zz_fs_copy(src: CValue, dst: CValue, err: *mut c_int) -> CValue;
    fn zz_fs_move(src: CValue, dst: CValue, err: *mut c_int) -> CValue;
    fn zz_fs_exists(path: CValue, err: *mut c_int) -> CValue;
    fn zz_fs_is_file(path: CValue, err: *mut c_int) -> CValue;
    fn zz_fs_is_dir(path: CValue, err: *mut c_int) -> CValue;
    fn zz_fs_remove(path: CValue, err: *mut c_int) -> CValue;
    fn zz_fs_mkdir(path: CValue, err: *mut c_int) -> CValue;
    fn zz_fs_mkdir_all(path: CValue, err: *mut c_int) -> CValue;
    fn zz_fs_readdir(path: CValue, err: *mut c_int) -> CValue;
    fn zz_fs_remove_dir_all(path: CValue, err: *mut c_int) -> CValue;
    fn zz_fs_walk_dir(path: CValue, err: *mut c_int) -> CValue;
    fn zz_fs_stat(path: CValue, err: *mut c_int) -> CValue;
    fn zz_fs_scan_counts(
        path: CValue,
        markers: CValue,
        bstart: CValue,
        bend: CValue,
        nested: CValue,
        whole: CValue,
        err: *mut c_int,
    ) -> CValue;
    fn zz_fs_is_generated(path: CValue, markers: CValue, err: *mut c_int) -> CValue;
}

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

/// `std.fs.read_file(path) -> Result<str>`.
/// Canonical implementation lives in C (`zz_fs_read`); the VM calls it via FFI.
pub(crate) fn fs_read_file(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.read_file")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_fs_read(cvalue_str(path.as_bytes()), &mut err) };
    call_fs("std.fs.read_file", Span::new(0, 0), cv, err)
}

/// `std.fs.read_bytes(path) -> Result<bytes>`.
/// Canonical implementation lives in C (`zz_fs_read_bytes`).
pub(crate) fn fs_read_bytes(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.read_bytes")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_fs_read_bytes(cvalue_str(path.as_bytes()), &mut err) };
    call_fs("std.fs.read_bytes", Span::new(0, 0), cv, err)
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

/// `std.fs.scan_counts(path, markers, bstart, bend, nested, whole) -> Result<[lines, code, comments, blanks, binary]>`.
/// Canonical implementation lives in C (`zz_fs_scan_counts`).
pub(crate) fn fs_scan_counts(
    _interp: &mut Interp,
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
    let markers_cv = markers_array(&markers);
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_fs_scan_counts(
            cvalue_str(path.as_bytes()),
            markers_cv,
            cvalue_str(bstart.as_bytes()),
            cvalue_str(bend.as_bytes()),
            CValue::boolean(nested),
            CValue::boolean(whole),
            &mut err,
        )
    };
    call_fs(OP, span, cv, err)
}

/// `std.fs.is_generated(path, markers) -> Result<bool>`.
/// Canonical implementation lives in C (`zz_fs_is_generated`).
pub(crate) fn fs_is_generated(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    const OP: &str = "std.fs.is_generated";
    let path = crate::natives::expect_str(args, 0, OP)?;
    let raw_markers = crate::natives::expect_array(args, 1, OP)?;
    let markers: Vec<String> = parse_markers(&raw_markers, OP)?;
    let markers_cv = markers_array(&markers);
    let mut err: c_int = 0;
    let cv = unsafe { zz_fs_is_generated(cvalue_str(path.as_bytes()), markers_cv, &mut err) };
    call_fs(OP, span, cv, err)
}

/// Build a `ZZ_ARRAY` of `ZZ_STR` values from Rust strings.
fn markers_array(markers: &[String]) -> CValue {
    let arr = unsafe { zz_native_rt::cabi::zz_array_new() };
    for m in markers {
        zz_native_rt::cabi::array_push_str(arr, m);
    }
    CValue {
        tag: TAG_ARRAY,
        _pad: 0,
        payload: arr.as_array_ptr().map_or(0, |p| p as u64),
    }
}

/// `std.fs.write_file(path, contents) -> Result<unit>`.
/// Canonical implementation lives in C (`zz_fs_write`).
pub(crate) fn fs_write_file(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.write_file")?;
    let contents = expect_str(args, 1, "std.fs.write_file")?;
    cache::invalidate(&path);
    dir_cache::invalidate(&path);
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_fs_write(
            cvalue_str(path.as_bytes()),
            cvalue_str(contents.as_bytes()),
            &mut err,
        )
    };
    call_fs("std.fs.write_file", span, cv, err)
}

/// `std.fs.append(path, contents) -> Result<unit>`.
/// Canonical implementation lives in C (`zz_fs_append`).
pub(crate) fn fs_append(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.append")?;
    let contents = expect_str(args, 1, "std.fs.append")?;
    cache::invalidate(&path);
    dir_cache::invalidate(&path);
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_fs_append(
            cvalue_str(path.as_bytes()),
            cvalue_str(contents.as_bytes()),
            &mut err,
        )
    };
    call_fs("std.fs.append", span, cv, err)
}

/// `std.fs.copy(src, dst) -> Result<unit>`.
/// Canonical implementation lives in C (`zz_fs_copy`).
pub(crate) fn fs_copy(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let src = expect_str(args, 0, "std.fs.copy")?;
    let dst = expect_str(args, 1, "std.fs.copy")?;
    cache::invalidate(&dst);
    dir_cache::invalidate(&dst);
    dir_cache::invalidate(&src);
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_fs_copy(
            cvalue_str(src.as_bytes()),
            cvalue_str(dst.as_bytes()),
            &mut err,
        )
    };
    call_fs("std.fs.copy", span, cv, err)
}

/// `std.fs.move(src, dst) -> Result<unit>`.
/// Canonical implementation lives in C (`zz_fs_move`).
pub(crate) fn fs_move(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let src = expect_str(args, 0, "std.fs.move")?;
    let dst = expect_str(args, 1, "std.fs.move")?;
    cache::invalidate(&src);
    cache::invalidate(&dst);
    dir_cache::invalidate(&src);
    dir_cache::invalidate(&dst);
    let mut err: c_int = 0;
    let cv = unsafe {
        zz_fs_move(
            cvalue_str(src.as_bytes()),
            cvalue_str(dst.as_bytes()),
            &mut err,
        )
    };
    call_fs("std.fs.move", span, cv, err)
}

/// `std.fs.exists(path) -> bool`.
/// Canonical implementation lives in C (`zz_fs_exists`).
pub(crate) fn fs_exists(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.exists")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_fs_exists(cvalue_str(path.as_bytes()), &mut err) };
    Ok(match decode_inner(cv) {
        Some(Value::Bool(b)) => Value::Bool(b),
        _ => Value::Bool(false),
    })
}

/// `std.fs.is_file(path) -> bool`.
/// Canonical implementation lives in C (`zz_fs_is_file`).
pub(crate) fn fs_is_file(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.is_file")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_fs_is_file(cvalue_str(path.as_bytes()), &mut err) };
    Ok(match decode_inner(cv) {
        Some(Value::Bool(b)) => Value::Bool(b),
        _ => Value::Bool(false),
    })
}

/// `std.fs.is_dir(path) -> bool`.
/// Canonical implementation lives in C (`zz_fs_is_dir`).
pub(crate) fn fs_is_dir(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.is_dir")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_fs_is_dir(cvalue_str(path.as_bytes()), &mut err) };
    Ok(match decode_inner(cv) {
        Some(Value::Bool(b)) => Value::Bool(b),
        _ => Value::Bool(false),
    })
}

/// `std.fs.remove_file(path) -> Result<unit>`.
/// Canonical implementation lives in C (`zz_fs_remove`).
pub(crate) fn fs_remove_file(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.remove_file")?;
    cache::invalidate(&path);
    dir_cache::invalidate(&path);
    let mut err: c_int = 0;
    let cv = unsafe { zz_fs_remove(cvalue_str(path.as_bytes()), &mut err) };
    call_fs("std.fs.remove_file", span, cv, err)
}

// ── Directory management ───────────────────────────────────────────────────

/// `std.fs.mkdir(path) -> Result<unit>`.
/// Canonical implementation lives in C (`zz_fs_mkdir`).
pub(crate) fn fs_mkdir(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.mkdir")?;
    cache::invalidate(&path);
    dir_cache::invalidate(&path);
    let mut err: c_int = 0;
    let cv = unsafe { zz_fs_mkdir(cvalue_str(path.as_bytes()), &mut err) };
    call_fs("std.fs.mkdir", span, cv, err)
}

/// `std.fs.mkdir_all(path) -> Result<unit>`.
/// Canonical implementation lives in C (`zz_fs_mkdir_all`).
pub(crate) fn fs_mkdir_all(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.mkdir_all")?;
    cache::invalidate(&path);
    dir_cache::invalidate(&path);
    let mut err: c_int = 0;
    let cv = unsafe { zz_fs_mkdir_all(cvalue_str(path.as_bytes()), &mut err) };
    call_fs("std.fs.mkdir_all", span, cv, err)
}

/// `std.fs.read_dir(path) -> Result<[str]>`.
/// Canonical implementation lives in C (`zz_fs_readdir`).
pub(crate) fn fs_read_dir(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.read_dir")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_fs_readdir(cvalue_str(path.as_bytes()), &mut err) };
    call_fs("std.fs.read_dir", span, cv, err)
}

/// `std.fs.remove_dir_all(path) -> Result<unit>`.
/// Canonical implementation lives in C (`zz_fs_remove_dir_all`).
pub(crate) fn fs_remove_dir_all(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.remove_dir_all")?;
    cache::invalidate_prefix(&path);
    dir_cache::invalidate_prefix(&path);
    let mut err: c_int = 0;
    let cv = unsafe { zz_fs_remove_dir_all(cvalue_str(path.as_bytes()), &mut err) };
    call_fs("std.fs.remove_dir_all", span, cv, err)
}

/// `std.fs.walk_dir(path) -> Result<[str]>`.
/// Canonical implementation lives in C (`zz_fs_walk_dir`).
pub(crate) fn fs_walk_dir(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.walk_dir")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_fs_walk_dir(cvalue_str(path.as_bytes()), &mut err) };
    call_fs("std.fs.walk_dir", span, cv, err)
}

// ── Metadata ───────────────────────────────────────────────────────────────

#[allow(dead_code)]
fn ms_since_epoch(t: std::time::SystemTime) -> String {
    t.duration_since(UNIX_EPOCH)
        .map(|d| (d.as_millis()).to_string())
        .unwrap_or_else(|_| "0".to_string())
}

/// `std.fs.stat(path) -> Result<{size, modified_ms, created_ms, is_file, is_dir, readonly}>`.
/// Canonical implementation lives in C (`zz_fs_stat`).
pub(crate) fn fs_stat(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let path = expect_str(args, 0, "std.fs.stat")?;
    let mut err: c_int = 0;
    let cv = unsafe { zz_fs_stat(cvalue_str(path.as_bytes()), &mut err) };
    call_fs("std.fs.stat", span, cv, err)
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
