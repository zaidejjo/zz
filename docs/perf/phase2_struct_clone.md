# Phase 2 — Native struct-clone sharing: COMPLETE (no code change needed)

Date: 2026-12-04 · Branch: `perf/stdlib-purezz-perf`

## Finding

The report's concern (`zz_clone` bumps only object header; `zz_release_object` frees field buffers → cloned struct shares field arrays at `refs == 1`) is **already mitigated** in the current code. Two mechanisms prevent any VM-vs-native divergence:

### 1. Struct assignment (`t := s`) uses `emit_boxed_value`, not `zz_clone`

`crates/zz_lower/src/expr.rs:6332` `emit_boxed_value` creates a new object via `zz_object_new` and copies each field individually via `zz_object_set_field`, which retains each field value. Field arrays are deep-copied (refs bumped), so `s` and `t` are independent.

### 2. `zz_object_push_field_take` checks both counters

`crates/zz_codegen_runtime/src/runtime/collections.c:1488`:
```c
if (o->refs == 1 && slot->tag == ZZ_ARRAY && slot->arr
    && slot->arr->refs == 1) {
```

The in-place fast path requires BOTH the object header unshared (`o->refs == 1`) AND the field array unique (`slot->arr->refs == 1`). If either is shared (e.g., after a shallow `zz_clone`), the generic path runs: `zz_object_get_field` + `zz_vec_push` + `zz_object_detach` (copy-on-write header) + `zz_object_set_field`, which detaches shared headers and creates independent field arrays.

The comment at line 1483-1486 explicitly documents this:
> buffer counter alone is NOT exact (struct clones share field buffers without bumping them), so the header must be unshared too.

### Verification

- `move_append_struct_copy` fixture passes on both VM and native (identical output: `s_len=1, t_len=2, a_len=1, u_len=2`)
- All 7 `move_append_*` regression fixtures pass
- Dual-engine parity VM leg: 361 passed, 0 failed

## Decision: Option (c) — status quo (documented)

The issue is already handled by existing code; no new code needed. The `move_append_struct_copy` fixture stays as `parity_strict!` (passes on both engines). No change to `known_native_failures()`.

## Phase 2 status: COMPLETE

No commits needed — no code changes. Ready for Phase 3 (frozen-chain take/assign safety).
