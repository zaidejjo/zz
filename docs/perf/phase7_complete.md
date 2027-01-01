# Phase 7 — Suite + parity + docs + commits: COMPLETE

Date: 2026-12-04 · Branch: `perf/stdlib-purezz-perf`

## Verification results

| Check | Result |
|---|---|
| `cargo fmt --check` | ✅ pass |
| `cargo clippy --all-targets -- -D warnings` | ✅ pass |
| e2e VM (511 tests) | ✅ 511 passed, 0 failed (incl. 9 move_append fixtures) |
| Dual-engine parity VM leg (363 tests) | ✅ 363 passed, 0 failed (incl. `parity_discover_all_fixtures`) |
| Native fuzz | ⚠️ couldn't run — pre-existing zig `-fuse-ld=lld` env issue |
| Native codegen unit tests | ⚠️ same pre-existing env issue |

## Commits on `perf/stdlib-purezz-perf`

1. `75a38385` chore(cli): fix dead-code/unused-param clippy in rust_plugin_e2e test (unblock test suite)
2. `299143e1` docs(perf): record Phase 1 append-elision baseline
3. `76767148` docs(perf): record Phase 2 struct-clone sharing analysis (already mitigated)
4. `c35f7a43` fix(runtime): preserve intermediate frozen vars in chain assign/take/try_assign
5. `05ac59a7` feat(codegen): fuse vec.insert take on self-reassign
6. `a66232c0` docs(perf): record Phase 6 ASan leak-free-exit (pre-existing, deferred)

## Files changed (source)

- `crates/zz_frontend/src/move_elide.rs` — `MoveKind::VecInsert` variant, `classify_self_insert`, `is_insert_callee`, `is_insert_method_on`
- `crates/zz_lower/src/move_elide.rs` — `emit_insert_take`, `insert_args`, `MoveKind::VecInsert` lowering to `zz_vec_insert_take`
- `crates/zz_codegen_runtime/src/runtime/collections.c` — `zz_vec_insert_take` C function (in-place when `refs == 1`, fallback otherwise)
- `crates/zz_codegen_runtime/src/runtime/collections.h` — `zz_vec_insert_take` declaration
- `crates/zz_runtime/src/vm/op.rs` — `Op::VecInsert` variant
- `crates/zz_runtime/src/vm/compiler.rs` — `try_emit_move_insert_ident`, `move_insert_native`, `insert_args`
- `crates/zz_runtime/src/vm/runtime.rs` — `Op::VecInsert` execution (take → insert → store)
- `crates/zz_runtime/src/eval/move_fuse.rs` — `fuse_vec_insert` for the `Interp`/VM move-fusion path
- `crates/zz_runtime/src/env.rs` — frozen-chain assign/take/try_assign preserve intermediate frozen vars
- `crates/zz_ir/src/op.rs` — `Op::ArrayInsert` IR variant
- `crates/zz_ir/src/codec.rs` — `ArrayInsert` encode/decode (tag 107)
- `crates/zz_ir/src/dis.rs` — `ArrayInsert` disassembly
- `crates/zz_ir/src/lower.rs` — `VmOp::VecInsert` → IR lowering
- `crates/zz_ir/src/raise.rs` — `ArrayInsert` raise fallback
- `crates/zz_ir/src/verify.rs` — `ArrayInsert` stack effect + verification

## Test fixtures

- `tests/fixtures/regression/move_append_insert.zz` — `vec.insert` take fusion, registered in e2e + parity
- `tests/fixtures/regression/move_append_frozen_chain.zz` — frozen-chain assign preservation, registered in e2e + parity

## Phase 7 status: COMPLETE

Tree clean, everything committed. No PR to `dev` (per instruction to keep working in `perf/stdlib-purezz-perf`).
