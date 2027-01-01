//! Channel concurrency primitives for ZZ.
//!
//! Provides `chan()`, `chan.send()`, `chan.send_batch()`,
//! `chan.recv()`, `chan.recv_batch()`, `chan.try_recv()`,
//! `spawn()`, `task.join()`, and `task.try_join()`.
//!
//! Tasks are *green threads*: `spawn` builds an owned task (VM +
//! interpreter + chunk, ~microseconds) and hands it to the [`executor`]
//! (one parked OS thread per CPU). Tasks run until they complete or yield
//! at a blocking call; the executor parks and resumes them as other tasks
//! (or the main thread) make progress. Green threads therefore multiplex
//! onto a few OS threads and never block them on ZZ synchronization.
//!
//! `chan.send` takes an mpsc fast path: it enqueues lock-free into the
//! ring and skips the mutex when no waiter can exist, so a burst of
//! sends from many producers pays ~zero uncontended lock overhead.
//! `chan.send_batch`/`chan.recv_batch` amortize one mutex over N messages
//! for fan-in workloads (many workers → one collector).

pub(crate) mod executor;

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex};

use zz_runtime::{EvalError, Interp, Span, Value};

use crate::natives::expect_int;
use executor::Executor;
use zz_runtime::env::EnvLink;
use zz_runtime::value::snapshot_env_cow;
use zz_runtime::value::{ChanInner, ChanState};

/// `chan()` — create a new unbounded channel.
/// Hard cap on channel spill queue depth. Prevents a fast producer +
/// slow/no consumer from causing unbounded memory growth (OOM).
/// Each spill entry is one `Value` (16 bytes), so 1_000_000 ≈ 16 MiB.
pub(crate) const CHAN_SPILL_CAP: usize = 1_000_000;

pub(crate) fn chan_new(
    _interp: &mut Interp,
    _args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use zz_runtime::lf_chan::LfRing;
    #[allow(clippy::arc_with_non_send_sync)]
    let state = Arc::new(ChanState {
        ring: LfRing::new(),
        spill: AtomicUsize::new(0),
        spill_cap: AtomicUsize::new(CHAN_SPILL_CAP),
        green_parked: AtomicBool::new(false),
        cvar_waiters: AtomicUsize::new(0),
        send_parked: AtomicBool::new(false),
        inner: Mutex::new(ChanInner {
            queue: VecDeque::new(),
            green_waiters: Vec::new(),
            send_waiters: Vec::new(),
        }),
        senders: AtomicUsize::new(1),
        closed: AtomicBool::new(false),
        cvar: Condvar::new(),
    });

    Ok(Value::Chan(state))
}

/// `chan.send(ch, v)` — push a value into the channel (blocking default).
///
/// MPS fast path: the value is enqueued lock-free into the ring. If no
/// waiter can exist (`green_parked` clear and `cvar_waiters` zero) the
/// mutex is skipped entirely — one uncontended lock (~25ns) saved per
/// send. If the ring is full, the value spills to the bounded spill queue
/// under the mutex. Once `spill >= spill_cap`, the sender parks: on an
/// executor thread at interp depth 0 it yields (`ChanSendWait`) and the
/// executor requeues it to retry; on the main thread / nested frames it
/// blocks on the condvar until a receive drains the spill below the cap.
/// Returns `Unit` on success (may park/yield first).
pub(crate) fn chan_send_blocking(
    interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let ch = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument `ch` for chan.send", span))?;
    let v = args
        .get(1)
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument `v` for chan.send", span))?;

    match ch {
        Value::Chan(state) => {
            use std::sync::atomic::Ordering;
            // A closed channel accepts no new sends.
            if state.closed.load(Ordering::Acquire) {
                return Err(EvalError::new("chan.send: channel closed", span));
            }
            // Fast path: lock-free enqueue, skip mutex when no waiters.
            match state.ring.try_enqueue(v) {
                Ok(()) => {
                    if !state.green_parked.load(Ordering::Acquire)
                        && state.cvar_waiters.load(Ordering::Acquire) == 0
                        && !state.send_parked.load(Ordering::Acquire)
                    {
                        // No waiter can be racing: the value sits in the
                        // ring and the next recv pops it lock-free.
                        return Ok(Value::Unit);
                    }
                    // A waiter may be racing: serve it under the mutex.
                    // The value is already published in the ring, so the
                    // waiter will dequeue it on wakeup.
                    let guard = state.inner.lock().map_err(|e| {
                        EvalError::new(format!("chan.send: lock poisoned: {e}"), span)
                    })?;
                    service_chan_waiters(&state, guard, span);
                    Ok(Value::Unit)
                }
                Err(back) => {
                    // Ring full — spill under the mutex. The spill queue is
                    // bounded by `spill_cap`; once it fills, park the sender
                    // instead of growing RSS without bound.
                    if state.spill.load(Ordering::Acquire)
                        >= state.spill_cap.load(Ordering::Acquire)
                    {
                        return park_or_block_send(interp, &state, back, span);
                    }
                    let mut guard = state.inner.lock().map_err(|e| {
                        EvalError::new(format!("chan.send: lock poisoned: {e}"), span)
                    })?;
                    guard.queue.push_back(back);
                    state.spill.fetch_add(1, Ordering::Release);
                    service_chan_waiters(&state, guard, span);
                    Ok(Value::Unit)
                }
            }
        }
        other => Err(EvalError::new(
            format!("chan.send: expected a channel, found `{other}`"),
            span,
        )),
    }
}

/// `chan.try_send(ch, v)` — non-blocking send. Returns `Unit` when the
/// value was enqueued (ring or spill), or an `EvalError` when the spill
/// queue is full. Never parks or yields: the explicit opt-in for callers
/// that must not block.
pub(crate) fn chan_try_send(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let ch = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument `ch` for chan.try_send", span))?;
    let v = args
        .get(1)
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument `v` for chan.try_send", span))?;

    match ch {
        Value::Chan(state) => {
            use std::sync::atomic::Ordering;
            // A closed channel accepts no new sends.
            if state.closed.load(Ordering::Acquire) {
                return Err(EvalError::new("chan.try_send: channel closed", span));
            }
            match state.ring.try_enqueue(v) {
                Ok(()) => {
                    if !state.green_parked.load(Ordering::Acquire)
                        && state.cvar_waiters.load(Ordering::Acquire) == 0
                        && !state.send_parked.load(Ordering::Acquire)
                    {
                        return Ok(Value::Unit);
                    }
                    let guard = state.inner.lock().map_err(|e| {
                        EvalError::new(format!("chan.try_send: lock poisoned: {e}"), span)
                    })?;
                    service_chan_waiters(&state, guard, span);
                    Ok(Value::Unit)
                }
                Err(back) => {
                    if state.spill.load(Ordering::Acquire)
                        >= state.spill_cap.load(Ordering::Acquire)
                    {
                        return Err(EvalError::new(
                            format!(
                                "chan.try_send: channel spill queue full (cap {})",
                                state.spill_cap.load(Ordering::Acquire)
                            ),
                            span,
                        ));
                    }
                    let mut guard = state.inner.lock().map_err(|e| {
                        EvalError::new(format!("chan.try_send: lock poisoned: {e}"), span)
                    })?;
                    guard.queue.push_back(back);
                    state.spill.fetch_add(1, Ordering::Release);
                    service_chan_waiters(&state, guard, span);
                    Ok(Value::Unit)
                }
            }
        }
        other => Err(EvalError::new(
            format!("chan.try_send: expected a channel, found `{other}`"),
            span,
        )),
    }
}
/// `chan.close(ch)` — mark the channel closed and drop the logical sender.
/// Idempotent: a second `close` is a no-op. When the sender count hits 0
/// and the queue/ring drain, parked receivers are woken so they observe
/// `.none`. Returns `Unit`.
pub(crate) fn chan_close(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let ch = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument `ch` for chan.close", span))?;

    match ch {
        Value::Chan(state) => {
            use std::sync::atomic::Ordering;
            // Idempotent: only the first close decrements the sender count.
            let was_closed = state.closed.swap(true, Ordering::AcqRel);
            if was_closed {
                return Ok(Value::Unit);
            }
            // Decrement sender count; guard against underflow.
            let prev = state.senders.fetch_sub(1, Ordering::Release);
            if prev == 0 {
                // Underflow — restore, no-op.
                state.senders.fetch_add(1, Ordering::Release);
                return Ok(Value::Unit);
            }
            let now = prev - 1;
            if now == 0 {
                let queue_empty = {
                    let guard = state.inner.lock().map_err(|e| {
                        EvalError::new(format!("chan.close: lock poisoned: {e}"), span)
                    })?;
                    guard.queue.is_empty()
                };
                let ring_empty = state.ring.len_estimate() == 0;
                if queue_empty && ring_empty {
                    // Wake all waiters so parked receivers observe closed+empty.
                    let mut guard = state.inner.lock().map_err(|e| {
                        EvalError::new(format!("chan.close: lock poisoned: {e}"), span)
                    })?;
                    let waiters = std::mem::take(&mut guard.green_waiters);
                    state.green_parked.store(false, Ordering::Release);
                    drop(guard);
                    for wid in waiters {
                        Executor::wake_chan_waiter(&state, wid);
                    }
                    if state.cvar_waiters.load(Ordering::Acquire) > 0 {
                        state.cvar.notify_all();
                    }
                }
            }
            Ok(Value::Unit)
        }
        other => Err(EvalError::new(
            format!("chan.close: expected a channel, found `{other}`"),
            span,
        )),
    }
}

/// Park (green thread) or block (main thread / nested) a sender whose
/// spill queue is full. On the executor at depth 0, yield `ChanSendWait`
/// so the executor parks the task and requeues it to retry; elsewhere
/// block on the condvar until `spill < spill_cap`, then spill `back` and
/// return `Unit`.
fn park_or_block_send(
    _interp: &mut Interp,
    state: &Arc<ChanState>,
    back: Value,
    span: Span,
) -> Result<Value, EvalError> {
    use std::sync::atomic::Ordering;
    use zz_runtime::value::{interp_depth, on_executor, request_yield, YieldReason};

    if on_executor() && interp_depth() == 0 {
        // Green task: yield; the executor parks via park_chan_send and
        // requeues on wake, which re-runs chan_send_blocking → retries.
        request_yield(YieldReason::ChanSendWait {
            chan: Arc::clone(state),
        });
        return Ok(Value::Unit);
    }
    // Main thread or nested interpreter: block on the condvar under the
    // lock until a recv drains the spill below the cap.
    let mut guard = state
        .inner
        .lock()
        .map_err(|e| EvalError::new(format!("chan.send: lock poisoned: {e}"), span))?;
    loop {
        if state.spill.load(Ordering::Acquire) < state.spill_cap.load(Ordering::Acquire) {
            guard.queue.push_back(back);
            state.spill.fetch_add(1, Ordering::Release);
            service_chan_waiters(state, guard, span);
            return Ok(Value::Unit);
        }
        // Announce then wait: sends that drain signal only when sleepers
        // are counted, so no wakeup is lost.
        state.cvar_waiters.fetch_add(1, Ordering::AcqRel);
        let waited = state.cvar.wait_while(guard, |_inner| {
            state.spill.load(Ordering::Acquire) >= state.spill_cap.load(Ordering::Acquire)
        });
        state.cvar_waiters.fetch_sub(1, Ordering::AcqRel);
        guard = waited
            .map_err(|e| EvalError::new(format!("chan.send: condvar wait failed: {e}"), span))?;
    }
}
/// `chan.send_batch(ch, arr)` — push every element of `arr` into the
/// channel in one operation. One mutex at most (only when the ring fills
/// or a waiter exists), amortizing the lock over N sends for fan-in.
pub(crate) fn chan_send_batch(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let ch = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument `ch` for chan.send_batch", span))?;
    let arr = args
        .get(1)
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument `arr` for chan.send_batch", span))?;

    let values = match arr {
        Value::Array(a) => std::sync::Arc::try_unwrap(a).unwrap_or_else(|a| (*a).clone()),
        other => {
            return Err(EvalError::new(
                format!("chan.send_batch: expected an array, found `{other}`"),
                span,
            ))
        }
    };

    match ch {
        Value::Chan(state) => {
            use std::sync::atomic::Ordering;
            let mut spilled: Vec<Value> = Vec::with_capacity(values.len());
            for v in values {
                match state.ring.try_enqueue(v) {
                    Ok(()) => {}
                    Err(back) => spilled.push(back),
                }
            }
            if spilled.is_empty()
                && !state.green_parked.load(Ordering::Acquire)
                && state.cvar_waiters.load(Ordering::Acquire) == 0
            {
                // All enqueued lock-free, no waiter can be racing.
                return Ok(Value::Unit);
            }
            // Mutex path: spill the overflow + serve any waiters.
            // The spill queue is bounded by `spill_cap`; reject when full
            // to prevent unbounded memory growth.
            let cap = state.spill_cap.load(Ordering::Acquire);
            let current = state.spill.load(Ordering::Acquire);
            if spilled.len() > cap.saturating_sub(current) {
                return Err(EvalError::new(
                    format!(
                        "chan.send_batch: channel spill queue full (cap {}, {} already used)",
                        cap, current
                    ),
                    span,
                ));
            }
            let mut guard = state.inner.lock().map_err(|e| {
                EvalError::new(format!("chan.send_batch: lock poisoned: {e}"), span)
            })?;
            for v in spilled {
                guard.queue.push_back(v);
                state.spill.fetch_add(1, Ordering::Release);
            }
            service_chan_waiters(&state, guard, span);
            Ok(Value::Unit)
        }
        other => Err(EvalError::new(
            format!("chan.send_batch: expected a channel, found `{other}`"),
            span,
        )),
    }
}

/// `chan.recv_batch(ch, n)` — receive up to `n` values from the channel,
/// returned as an array. Lock-free ring pops for the fast path, one mutex
/// at most to drain the spill for the rest.
pub(crate) fn chan_recv_batch(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let ch = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument `ch` for chan.recv_batch", span))?;
    let n = expect_int(args, 1, "chan.recv_batch")? as usize;

    match ch {
        Value::Chan(state) => {
            use std::sync::atomic::Ordering;
            let mut out: Vec<Value> = Vec::with_capacity(n);

            // Fast path: lock-free ring pops.
            while out.len() < n {
                match state.ring.try_dequeue() {
                    Some(v) => out.push(v),
                    None => break,
                }
            }

            if out.len() == n {
                return Ok(Value::Array(std::sync::Arc::new(out)));
            }

            // Slow path: drain spill (older values) then ring, under one
            // mutex.
            let mut guard = state.inner.lock().map_err(|e| {
                EvalError::new(format!("chan.recv_batch: lock poisoned: {e}"), span)
            })?;
            while out.len() < n && !guard.queue.is_empty() {
                out.push(guard.queue.pop_front().unwrap());
                state.spill.fetch_sub(1, Ordering::Release);
            }
            while out.len() < n {
                match state.ring.try_dequeue() {
                    Some(v) => out.push(v),
                    None => break,
                }
            }
            drop(guard);

            Ok(Value::Array(std::sync::Arc::new(out)))
        }
        other => Err(EvalError::new(
            format!("chan.recv_batch: expected a channel, found `{other}`"),
            span,
        )),
    }
}

/// Serve channel waiters after an enqueue (caller holds no lock on entry;
/// takes it): wake every parked green waiter (each takes one value at
/// park time or via its deliver slot) and notify main-thread sleepers.
/// Clears `green_parked` when the list drains empty — both directions
/// hold the mutex, so no registration slips between the take and the
/// clear. Called with the value already published (ring or spill), which
/// is what makes the wakeup sound.
///
/// Shared with the non-blocking `std.fs` bridge: I/O worker threads hand
/// results back through one-shot channels without an `Interp`.
pub(crate) fn service_chan_waiters(
    state: &Arc<ChanState>,
    mut guard: std::sync::MutexGuard<'_, ChanInner>,
    _span: Span,
) {
    use std::sync::atomic::Ordering;
    // The take empties the list while we hold the mutex, so no
    // registration slips between: the flag can go clear unconditionally.
    let waiters = std::mem::take(&mut guard.green_waiters);
    state.green_parked.store(false, Ordering::Release);
    drop(guard);
    for wid in waiters {
        Executor::wake_chan_waiter(state, wid);
    }
    // Notify main-thread sleepers only when some exist: an empty futex
    // wake is pure overhead on the fast path.
    if state.cvar_waiters.load(Ordering::Acquire) > 0 {
        state.cvar.notify_one();
    }
}

/// `chan.recv(ch)` — blocking receive. Waits until a value is available.
///
/// On an executor thread running compiled code, an empty channel suspends
/// the green task instead of parking the thread (the executor replaces the
/// dummy `Unit` below with the real value before resume). Everywhere else (main thread, nested interpreter frames) the
/// thread parks on the condvar as before; a replacement executor thread
/// keeps throughput up in the nested case.
pub(crate) fn chan_recv(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    use zz_runtime::value::{interp_depth, on_executor, request_yield, YieldReason};

    let ch = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument `ch` for chan.recv", span))?;

    match ch {
        Value::Chan(state) => {
            use std::sync::atomic::Ordering;
            // Closed and drained: receivers get `.none` instead of parking.
            if state.closed.load(Ordering::Acquire)
                && state.ring.len_estimate() == 0
                && state.spill.load(Ordering::Acquire) == 0
            {
                return Ok(Value::Option(None));
            }
            // Fast path: no waiter can exist and the spill is empty — pop
            // straight from the ring, zero locks. Sound because waiters
            // only register on empty (under the mutex), and every enqueue
            // after a registration wakes or notifies before returning: a
            // fast pop can never steal a waiter-promised value.
            if !state.green_parked.load(Ordering::Acquire)
                && state.cvar_waiters.load(Ordering::Acquire) == 0
                && state.spill.load(Ordering::Acquire) == 0
            {
                if let Some(v) = state.ring.try_dequeue() {
                    return Ok(v);
                }
            }
            let mut guard = state
                .inner
                .lock()
                .map_err(|e| EvalError::new(format!("chan.recv: lock poisoned: {e}"), span))?;
            // Slow loop: spill first (older than anything that arrived
            // while the ring was full), then the ring. A ring miss with
            // both tiers nominally non-empty is transient (a publisher
            // mid-claim) — loop and re-check rather than parking on a
            // value that is already on its way.
            loop {
                if let Some(v) = guard.queue.pop_front() {
                    state.spill.fetch_sub(1, Ordering::Release);
                    // A drained spill entry made room below the cap: wake one
                    // parked sender so it can retry its (blocked) send.
                    if state.spill.load(Ordering::Acquire) < state.spill_cap.load(Ordering::Acquire)
                        && state.send_parked.load(Ordering::Acquire)
                    {
                        let wid = guard.send_waiters.remove(0);
                        if guard.send_waiters.is_empty() {
                            state.send_parked.store(false, Ordering::Release);
                        }
                        drop(guard);
                        Executor::wake_chan_sender(&state, wid);
                        if state.cvar_waiters.load(Ordering::Acquire) > 0 {
                            state.cvar.notify_one();
                        }
                        return Ok(v);
                    }
                    return Ok(v);
                }
                if let Some(v) = state.ring.try_dequeue() {
                    return Ok(v);
                }
                if on_executor() && interp_depth() == 0 {
                    // Suspend: the executor re-checks under this same lock
                    // at park time, so no send can slip between the check
                    // above and the park. Dummy replaced before resume.
                    request_yield(YieldReason::ChanWait {
                        chan: Arc::clone(&state),
                    });
                    return Ok(Value::Unit);
                }
                // Main thread (or nested interpreter): spin briefly for a
                // value already on its way before paying a condvar sleep.
                // Same no-steal gate as the fast path — a concurrent green
                // registration aborts the spin into the locked path below.
                if let Some(v) = Executor::spin_for_value(|| {
                    if state.green_parked.load(Ordering::Acquire)
                        || state.cvar_waiters.load(Ordering::Acquire) != 0
                        || state.spill.load(Ordering::Acquire) != 0
                    {
                        return None;
                    }
                    state.ring.try_dequeue()
                }) {
                    return Ok(v);
                }
                // Legacy park. On an executor thread (nested interpreter
                // frames above us) top up a replacement so throughput
                // never collapses.
                if on_executor() {
                    Executor::top_up();
                }
                // Counted sleepers: sends notify the condvar only when
                // this is non-zero, so waiter-free traffic pays no futex
                // wake. Re-checked after every wake (spurious wakeups and
                // racing consumers just loop).
                state.cvar_waiters.fetch_add(1, Ordering::AcqRel);
                let waited = state.cvar.wait_while(guard, |inner| {
                    inner.queue.is_empty()
                        && state.ring.len_estimate() == 0
                        && !state.closed.load(Ordering::Acquire)
                });
                state.cvar_waiters.fetch_sub(1, Ordering::AcqRel);
                guard = waited.map_err(|e| {
                    EvalError::new(format!("chan.recv: condvar wait failed: {e}"), span)
                })?;
                // Woken on close: if the channel is closed and drained,
                // receivers observe `.none` instead of re-parking.
                if state.closed.load(Ordering::Acquire)
                    && state.ring.len_estimate() == 0
                    && state.spill.load(Ordering::Acquire) == 0
                    && guard.queue.is_empty()
                {
                    return Ok(Value::Option(None));
                }
            }
        }
        other => Err(EvalError::new(
            format!("chan.recv: expected a channel, found `{other}`"),
            span,
        )),
    }
}

/// `chan.try_recv(ch)` — non-blocking receive. Returns `.some(v)` or `.none`.
pub(crate) fn chan_try_recv(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let ch = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument `ch` for chan.try_recv", span))?;

    match ch {
        Value::Chan(state) => {
            use std::sync::atomic::Ordering;
            let mut guard = state
                .inner
                .lock()
                .map_err(|e| EvalError::new(format!("chan.try_recv: lock poisoned: {e}"), span))?;
            // Closed and drained: receivers observe `.none`.
            if state.closed.load(Ordering::Acquire)
                && state.ring.len_estimate() == 0
                && state.spill.load(Ordering::Acquire) == 0
                && guard.queue.is_empty()
            {
                return Ok(Value::Option(None));
            }
            // Spill first (older), then the ring — same order as recv.
            if let Some(v) = guard.queue.pop_front() {
                state.spill.fetch_sub(1, Ordering::Release);
                return Ok(Value::Option(Some(Box::new(v))));
            }
            Ok(match state.ring.try_dequeue() {
                Some(v) => Value::Option(Some(Box::new(v))),
                None => Value::Option(None),
            })
        }
        other => Err(EvalError::new(
            format!("chan.try_recv: expected a channel, found `{other}`"),
            span,
        )),
    }
}

// ── TaskJoin methods ────────────────────────────────────────────────────────

/// `spawn(closure)` — spawn a closure on a new OS thread.
///
/// The closure's captured environment is deep-cloned (snapshot) so the
/// spawned thread gets its own independent copy of all captured variables.
/// Returns a `TaskJoin` handle whose `.recv()` method blocks until the
/// task completes and yields the closure's return value.
pub(crate) fn spawn(
    interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    // Borrow the closure's pieces instead of cloning the whole FuncValue
    // (Box + params Vec + drops): the args Vec is dropped by the caller
    // right after we return, so cloning it here is pure waste (~0.3µs).
    // Only the chunk `Arc` (shared code) and env `Rc` (snapshot source)
    // escape; the param count is read out.
    let (chunk, param_count, env) = match args.first() {
        Some(Value::Func(f)) => (
            f.chunk.clone().ok_or_else(|| {
                EvalError::new(
                    "spawn: closure has no compiled chunk (`Interp`-created closures cannot be spawned)",
                    span,
                )
            })?,
            f.params.len(),
            // Freeze the captured env before crossing the thread boundary.
            // `FuncValue.env` may be `Owned` (mutable, same-thread) or
            // `Frozen` (immutable, cross-thread). Spawning always sends the
            // closure to a worker thread, so we must freeze first to make
            // the `unsafe impl Send for Value` sound.
            EnvLink::Frozen(f.env.freeze_arc()),
        ),
        Some(other) => {
            return Err(EvalError::new(
                format!("spawn: expected a closure, found `{other}`"),
                span,
            ))
        }
        None => {
            return Err(EvalError::new(
                "spawn: expected a closure, found nothing",
                span,
            ))
        }
    };

    spawn_from_parts(interp, chunk, param_count, env, span)
}

/// Fused-spawn entry point for the `SpawnClosure` VM op (see
/// [`zz_runtime::SpawnHook`]): identical to `spawn` except the chunk,
/// params, and creation env arrive directly — no `FuncValue` box is ever
/// built. The creation env is the spawner's current env, exactly what
/// `MakeClosure` would have captured.
pub(crate) fn spawn_hook(
    interp: &mut Interp,
    chunk: &Arc<zz_runtime::Chunk>,
    params: &[zz_frontend::ast::Param],
    _chunk_defaults: &[Option<Arc<zz_runtime::Chunk>>],
    span: Span,
) -> Result<Value, EvalError> {
    let env = EnvLink::Frozen(interp.env.freeze_arc());
    spawn_from_parts(interp, Arc::clone(chunk), params.len(), env, span)
}

/// Task construction shared by the `task.spawn` native and the fused
/// `SpawnClosure` op: snapshot the captured env, build the worker
/// interpreter, hand the task to the executor.
fn spawn_from_parts(
    interp: &mut Interp,
    chunk: Arc<zz_runtime::Chunk>,
    param_count: usize,
    env: zz_runtime::env::EnvLink,
    _span: Span,
) -> Result<Value, EvalError> {
    // Debug aid: ZZ_SPAWN_PROFILE=1 prints per-spawn timing breakdowns.
    // Used by perf investigations (W2); no production code depends on it.
    let profiling = executor::profiling();
    let t_all = profiling.then(std::time::Instant::now);
    // 1. Snapshot captured env → self-contained flat map.
    // Reachability is computed first (it only needs the table for
    // membership, not a snapshot) so prunable function entries — same
    // object the table slice carries, or never referenced — are dropped
    // before cloning.
    let t0 = profiling.then(std::time::Instant::now);
    // Reachability is cached per spawn-site chunk (the same `Arc` serves
    // every loop iteration): steady state skips the op walk + table scan.
    // The entry holds the chunk `Arc` (address reuse impossible) and the
    // table version (new runtime functions invalidate).
    let chunk_key = Arc::as_ptr(&chunk) as *const () as usize;
    let (reachable, loads) = match interp.reach_cache.get(&chunk_key) {
        Some(e) if e.version == interp.funcs_version && Arc::ptr_eq(&e.chunk, &chunk) => {
            // Arc clones: steady state shares the sets, never recopies
            // (deref coercion passes them as `&HashSet` below).
            (Arc::clone(&e.reachable), Arc::clone(&e.loads))
        }
        _ => {
            if interp.reach_cache.len() >= 64 {
                interp.reach_cache.clear();
            }
            let (reachable, loads) = zz_runtime::value::reachable_refs(&chunk, &interp.funcs);
            let (reachable, loads) = (Arc::new(reachable), Arc::new(loads));
            interp.reach_cache.insert(
                chunk_key,
                zz_runtime::value::ReachCacheEntry {
                    chunk: Arc::clone(&chunk),
                    version: interp.funcs_version,
                    reachable: Arc::clone(&reachable),
                    loads: Arc::clone(&loads),
                },
            );
            (reachable, loads)
        }
    };
    let dt_reach = t0.map(|t| t.elapsed());
    let t0 = profiling.then(std::time::Instant::now);
    let snapshot = snapshot_env_cow(
        &env,
        &interp.funcs,
        &reachable,
        &loads,
        &mut interp.spawn_keep_cache,
    );
    let n_snapshot = snapshot.leaf.len();
    let dt_env = t0.map(|t| t.elapsed());
    let t0 = profiling.then(std::time::Instant::now);

    // 2. Clone read-only globals + snapshot the ZZ function table so
    // workers can call ordinary ZZ functions (not just natives).
    // `snapshot_funcs` flattens every captured env into a fresh copy;
    // moving those across threads is covered by `Send for FuncValue`.
    //
    // Versioned cache: the table only changes when a function is defined
    // (`MakeFunc` bumps `funcs_version`). The cached base grows by the
    // missing reachable subset per spawn, so steady-state spawn cost is
    // one detach-clone of (usually few) functions instead of a full
    // re-snapshot. Each worker still receives fully independent envs —
    // the cache itself is never mutated or shared.
    let natives = interp.natives.clone();
    let n_natives = natives.len();
    let dt_natives = t0.map(|t| t.elapsed());
    let t0 = profiling.then(std::time::Instant::now);
    // `Arc` clone (atomic inc): the map itself is shared copy-on-write.
    let structs = Arc::clone(&interp.structs);
    let dt_structs = t0.map(|t| t.elapsed());
    let t0 = profiling.then(std::time::Instant::now);
    // Reachable-only table slice: the worker carries just the functions
    // its chunk (transitively) references. Env entries pruned above fall
    // through to these table copies; shadowing definitions were kept.
    //
    // Incremental base cache: the cached base holds every func snapshotted
    // so far at the current table version and grows by the missing subset
    // per spawn. The first spawn therefore pays only for its own reachable
    // set (often empty) instead of a full-table snapshot, and later spawns
    // with new reachability extend rather than rebuild. A version change
    // (runtime-defined function) resets the base.
    // Empty-reachable fast path: no table entries can be referenced, so
    // the detached subset is empty — skip the version check, the
    // per-spawn `missing` set allocation, and the detach walk.
    let funcs = if reachable.is_empty() {
        HashMap::new()
    } else {
        if interp.spawn_funcs_cache.as_ref().map(|(v, _)| *v) != Some(interp.funcs_version) {
            interp.spawn_funcs_cache = Some((interp.funcs_version, HashMap::new()));
        }
        {
            let base = &mut interp.spawn_funcs_cache.as_mut().expect("just reset").1;
            let missing: std::collections::HashSet<String> = reachable
                .iter()
                .filter(|n| !base.contains_key(n.as_str()))
                .cloned()
                .collect();
            if !missing.is_empty() {
                let extra = zz_runtime::value::snapshot_funcs_subset(&interp.funcs, &missing);
                base.extend(extra);
            }
        }
        zz_runtime::value::detach_cached_subset(
            &interp.spawn_funcs_cache.as_ref().expect("reset above").1,
            &reachable,
        )
    };
    let dt_funcs = t0.map(|t| t.elapsed());
    if profiling {
        let mut loads_sorted: Vec<&String> = loads.iter().collect();
        loads_sorted.sort();
        eprintln!(
            "[spawn] nfuncs={} reach={} loads={loads_sorted:?} snap_entries={} natives={} reach_tm={:?} env={:?} natives_tm={:?} structs_tm={:?} funcs_tm={:?} total={:?}",
            interp.funcs.len(),
            reachable.len(),
            n_snapshot,
            n_natives,
            dt_reach,
            dt_env,
            dt_natives,
            dt_structs,
            dt_funcs,
            t_all.map(|t| t.elapsed()),
        );
    }

    // 3. Shared result state: checked out from the join-state pool when
    // available (see `checkout_join_state`). The executor publishes the
    // outcome here on completion and wakes every waiter (green waiters
    // via the ready queue, main-thread joiners via the condvar).
    let state = Executor::checkout_join_state();

    // 4. Build the green task: an owned VM + task-mode interpreter seeded
    // from the snapshots, then hand it to the executor. The snapshots are
    // fully detached, so no state is shared with the spawner or other
    // tasks (`Send` rests on that construction — see `GreenTask`).
    let mut new_interp = Interp::with_natives_shared_env(natives, Executor::checkout_env());
    // Share the spawner's state registry so all tasks read/write the same
    // `state` bindings (D9: one shared storage in every context).
    new_interp.state_registry = interp.state_registry.clone();
    new_interp.structs = structs;
    new_interp.funcs = zz_runtime::value::shared_funcs(funcs);
    new_interp.task_mode = true;

    // Seat one Unit arg per closure param at the stack bottom:
    // slot-indexed locals address base+slot, so base must precede
    // the seated args (running on an empty stack shifts every slot
    // and corrupts locals or panics out of bounds). `spawn` takes
    // no inputs by contract, so Unit is the only sane default;
    // `|_|` closures ignore it. The shell comes from the VM pool
    // (warmed buffers) when available.
    let mut vm = Executor::checkout_vm();
    for _ in 0..param_count {
        vm.push(Value::Unit);
    }

    // Seed env from snapshot: fresh owned leaf for the worker, parented
    // at the shared frozen ancestors (copy-on-write — no per-value
    // clones above the leaf). Leaf bindings shadow frozen ancestors on
    // ties, matching resolution order.
    new_interp.env.set_parent(snapshot.parent);
    for (name, val) in snapshot.leaf {
        new_interp.env.define(&name, val);
    }

    Executor::spawn_task(vm, new_interp, chunk, Arc::clone(&state));

    #[allow(clippy::arc_with_non_send_sync)]
    Ok(Value::TaskJoin(state))
}

/// `task.join(handle)` — blocking receive on a task join handle.
/// Returns the task's result, or `.err(msg)` if the task panicked.
///
/// Green tasks suspend instead of parking (same protocol as `chan.recv`);
/// everywhere else the thread parks on the condvar, topping up the
/// executor when nested on one of its threads.
pub(crate) fn task_join(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    use zz_runtime::value::{interp_depth, on_executor, request_yield, YieldReason};

    let handle = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument `handle` for task.join", span))?;

    match handle {
        Value::TaskJoin(state) => {
            let mut guard = state
                .result
                .lock()
                .map_err(|e| EvalError::new(format!("task.join: lock poisoned: {e}"), span))?;
            if let Some(outcome) = guard.result.take() {
                guard.released = true;
                return Ok(executor::outcome_to_value(outcome));
            }
            if on_executor() && interp_depth() == 0 {
                request_yield(YieldReason::JoinWait {
                    handle: Arc::clone(&state),
                });
                return Ok(Value::Unit);
            }
            if on_executor() {
                Executor::top_up();
            }
            // Wait for completion (not just result presence): a consumed
            // result (`try_join` took it) never comes back, and waiting on
            // it would hang forever. Counted sleepers let completions
            // skip the condvar notify when nobody waits (same protocol
            // as channel sleepers).
            use std::sync::atomic::Ordering;
            state.cvar_waiters.fetch_add(1, Ordering::AcqRel);
            let waited = state
                .cvar
                .wait_while(guard, |inner| inner.result.is_none() && !inner.completed);
            state.cvar_waiters.fetch_sub(1, Ordering::AcqRel);
            let mut guard = waited.map_err(|e| {
                EvalError::new(format!("task.join: condvar wait failed: {e}"), span)
            })?;
            match guard.result.take() {
                Some(Ok(v)) => {
                    guard.released = true;
                    Ok(v)
                }
                Some(Err(msg)) => {
                    guard.released = true;
                    Ok(Value::Result(Box::new(Err(Value::Str(
                        std::sync::Arc::new(msg),
                    )))))
                }
                None => Err(EvalError::new(
                    "task.join: result already consumed (try_join took it)",
                    span,
                )),
            }
        }
        other => Err(EvalError::new(
            format!("task.join: expected a task join handle, found `{other}`"),
            span,
        )),
    }
}

/// `task.try_join(handle)` — non-blocking check on a task join handle.
/// Returns `.some(result)` or `.none`. Never blocks or yields, and never
/// consumes: any number of `try_join` calls (plus one taking `task.join`)
/// resolve from a single completion.
pub(crate) fn task_try_join(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    span: Span,
) -> Result<Value, EvalError> {
    let handle = args
        .first()
        .cloned()
        .ok_or_else(|| EvalError::new("missing argument `handle` for task.try_join", span))?;

    match handle {
        Value::TaskJoin(state) => {
            let guard = state
                .result
                .lock()
                .map_err(|e| EvalError::new(format!("task.try_join: lock poisoned: {e}"), span))?;
            if guard.released {
                return Err(EvalError::new(
                    "task.try_join: handle already consumed (use task.join once)",
                    span,
                ));
            }
            match guard.result.clone() {
                Some(Ok(v)) => Ok(Value::Option(Some(Box::new(Value::Result(Box::new(Ok(
                    v,
                ))))))),
                Some(Err(msg)) => Ok(Value::Option(Some(Box::new(Value::Result(Box::new(Err(
                    Value::Str(std::sync::Arc::new(msg)),
                ))))))),
                None => Ok(Value::Option(None)),
            }
        }
        other => Err(EvalError::new(
            format!("task.try_join: expected a task join handle, found `{other}`"),
            span,
        )),
    }
}
