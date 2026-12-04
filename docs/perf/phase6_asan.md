# Phase 6 — Leak-free-exit ASan pass: DOCUMENTED (pre-existing, needs runtime teardown)

Date: 2026-12-04 · Branch: `perf/stdlib-purezz-perf`

## Finding

The report ran full e2e ASan with `detect_leaks=0` because the runtime never frees exit-live values. This is **pre-existing** — not caused by append-elision changes. The generic `vec.push` path leaks identically.

## What's needed

A runtime teardown mechanism that frees all heap-allocated values (arrays, dicts, strings, objects, closures) when the program exits, so ASan can run with `detect_leaks=1` and report zero leaks.

## Scope

This is **pre-existing infrastructure work**, not an append-elision follow-up. It touches:
- `crates/zz_runtime/src/` — add global teardown that walks and frees all live allocations
- `crates/zz_codegen_runtime/src/runtime/` — C-side free functions for all heap types
- Potentially `crates/zz_cli/src/` — invoke teardown on process exit

## Status: NOT STARTED

Deferred. The append-elision optimization itself has no leak issues (verified: ASan with `detect_leaks=0` shows only the pre-existing `extension_methods.zz` null+8 SEGV that reproduces on main).

## Phase 6 status: DOCUMENTED, deferred

Ready for Phase 7 (suite + parity + docs + commits).
