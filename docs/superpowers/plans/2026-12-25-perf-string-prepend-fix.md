# String Prepend O(n²) — Full Fix Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Eliminate O(n²) behavior from string prepend (`s = "lit" + s` in loops) on both ZZ engines by adding in-place prepend fast paths. Also reduce append per-iteration overhead by removing unnecessary freeze/thaw cycles.

**Architecture:** Two engines need changes:
- **VM**: Add `Op::StrPrependTake` — when `s = "lit" + s` and `s` is uniquely owned, memmove `s` content right by `lit_len`, copy `lit` to front. Eliminates clone+append of entire accumulator.
- **AOT**: Already added `zz_str_prepend_mut_lit` (memmove prepend) via `try_emit_str_append_chain`. Verify it's actually firing and producing correct results.
- **Append**: Remove unnecessary freeze/thaw cycle inside loops — keep `s` as `ZZ_MUTABLE_STR` across iterations, freeze only when read.

**Tech Stack:** Rust workspace (`zz_lower`, `zz_runtime`, `zz_cli`), embedded C runtime (`zz_codegen_runtime`), ZZ fixtures + `performance_check_regression.rs`.

**Spec:** This conversation's root-cause analysis. Out of scope: rope/deque data structure (true O(1) prepend — major future work).

## Global Constraints

- Branch `perf/string-prepend-fix` off `dev`; PR to `dev`; never push to `dev`/`main` directly.
- Present-tense commits, small reviewable units (`feat(scope): ...`, `test(scope): ...`).
- `cargo fmt` and `cargo clippy --all-targets -- -D warnings` green before **every** commit.
- Tests order-independent.
- `cargo run -p zz_stdlib_meta --bin regen -- --check` stays green.
- Dogfooding: `cargo build -p zz_cli` then `./target/debug/zz`.
- zsh: never `echo ===`, never bare `==`.

## Review Focus

Five failure modes pinned by tests:

1. **VM prepend O(n²)** — `s = "x" + s` in loop clones entire accumulator each iteration → O(n²). → VM `StrPrependTake` test with linear-time assert.
2. **AOT prepend O(n²)** — `s = "x" + s` in loop allocates+copies both operands → O(n²). → AOT `zz_str_prepend_mut_lit` test with linear-time assert.
3. **Alias independence** — `t := s; s = "x" + s` must leave `t` unchanged. → alias case in fixture.
4. **Non-literal rhs prepend** — `s = v + s` where `v` is a string variable. → must not use lit fast path, fall back to `zz_binop_cat`.
5. **Empty literal prepend** — `s = "" + s` must be no-op. → empty-lhs case in fixture.

---

### Phase 1 — VM: Add `StrPrependTake` operation

#### Task 1: Add `Op::StrPrependTake` to VM IR

**Files:**
- Modify: `crates/zz_runtime/src/vm/op.rs` — add `StrPrependTake { home: TakeHome, span: Span }` variant
- Modify: `crates/zz_runtime/src/vm/runtime.rs` — add runtime handler (memmove + copy)
- Modify: `crates/zz_runtime/src/vm/compiler.rs` — add `try_emit_str_prepend_take` method
- Modify: `crates/zz_runtime/src/vm/op.rs` — add display, op class, stack effect

**Interfaces:**
- Consumes: existing `StrConcatTake` pattern as template.
- Produces: new VM op that prepends `rhs` to `home` in place when `s` is uniquely owned (`Arc::get_mut` succeeds), falls back to clone+prepend otherwise.

- [ ] **Step 1: Add `StrPrependTake` variant to `Op` enum in `vm/op.rs`**

- [ ] **Step 2: Add display name and op class in `vm/op.rs`**

- [ ] **Step 3: Add runtime handler in `vm/runtime.rs`** — memmove `s` right by `lit_len`, copy `lit` to front when `s` uniquely owned; clone+prepend otherwise.

- [ ] **Step 4: Add stack effect in `vm/compiler.rs`**

- [ ] **Step 5: Add `try_emit_str_prepend_take` method** — classify `s = "lit" + s` pattern, emit `StrPrependTake`.

- [ ] **Step 6: Wire into call emission** — call `try_emit_str_prepend_take` before generic `eval_binary` for `+` on strings.

- [ ] **Step 7: Build and verify** — `cargo build -p zz_runtime` passes.

- [ ] **Step 8: Commit**

---

### Phase 2 — AOT: Verify and improve prepend hoisting

#### Task 2: Verify AOT prepend hoisting works correctly

**Files:**
- Modify: `crates/zz_lower/src/stmt.rs` — current prepend hoisting code
- Create: `tests/fixtures/stdlib/str_concat_prepend_loop_test.zz` — already exists from earlier work
- Modify: `crates/zz_cli/tests/e2e.rs`, `crates/zz_cli/tests/dual_engine_parity.rs`, `crates/zz_cli/tests/batch_lists.rs` — registrations

**Interfaces:**
- Consumes: existing `try_emit_str_append_chain` prepend code.
- Produces: verified that `s = "x" + s` in loop uses `zz_str_prepend_mut_lit` on both VM and AOT.

- [ ] **Step 1: Verify generated C contains `zz_str_prepend_mut_lit`** — build a test fixture and inspect generated C.

- [ ] **Step 2: Run e2e fixture on both engines** — `cargo test -p zz_cli --test e2e e2e_stdlib_str_concat_prepend_loop`.

- [ ] **Step 3: Run strict parity on both engines** — `ZZ_PARITY_VM_ONLY=1 cargo test -p zz_cli --test dual_engine_parity parity_stdlib_str_concat_prepend_loop`.

- [ ] **Step 4: Run batch inventory** — `cargo test -p zz_cli --test batched_parity inventory`.

- [ ] **Step 5: Commit** (if not already committed).

---

### Phase 3 — AOT: Remove unnecessary freeze/thaw in append loops

#### Task 3: Optimize append hoisting — defer freeze until after loop

**Files:**
- Modify: `crates/zz_lower/src/stmt.rs` — `try_emit_str_append_chain` — keep `s` as `ZZ_MUTABLE_STR` across loop iterations, freeze only once after loop.

**Interfaces:**
- Consumes: existing append hoisting code (`emit_ensure_mutable`, `zz_str_append_mut_str`, `zz_str_freeze`).
- Produces: `s = s + x` in loop keeps `s` mutable across iterations, freezes once at loop exit.

- [ ] **Step 1: Analyze current freeze/thaw pattern** — read `try_emit_str_append_chain` emission code (lines 2616-2685).

- [ ] **Step 2: Modify emission** — move `zz_str_freeze` outside the loop (after all appends), remove per-iteration freeze.

- [ ] **Step 3: Add fixture** — `tests/fixtures/stdlib/str_concat_append_loop_test.zz` — append in loop, verify correctness.

- [ ] **Step 4: Register fixture** — e2e, parity, batch_lists.

- [ ] **Step 5: Run verification** — e2e + parity on both engines.

- [ ] **Step 6: Gates + commit** — `cargo fmt`, `cargo clippy`, full test suite.

---

### Phase 4 — Benchmarks and regression tests

#### Task 4: Add regression benchmarks for prepend and append

**Files:**
- Modify: `crates/zz_cli/tests/performance_check_regression.rs` — add prepend benchmarks.

**Interfaces:**
- Consumes: `build_inline`/`run_meas_live` harness.
- Produces: benchmarks that fail if prepend is O(n²) (wall time scales superlinearly) or if append regresses.

- [ ] **Step 1: Add `regression_stdlib_str_prepend_stays_linear`** — prepend 50k chars, assert wall time < threshold.

- [ ] **Step 2: Add `regression_stdlib_str_append_stays_linear`** — append 500k chars, assert wall time < threshold (already have this, verify).

- [ ] **Step 3: Run benchmarks** — `cargo test -p zz_cli --test performance_check_regression str_`.

- [ ] **Step 4: Commit**.

---

### Phase 5 — Full verification and PR

#### Task 5: Full test suite + PR prep

**Files:** none

- [ ] **Step 1: Full fast gate** — `cargo test -p zz_lower`, `cargo test -p zz_cli --test e2e str_concat`, `ZZ_PARITY_VM_ONLY=1 cargo test -p zz_cli --test dual_engine_parity str_concat`, `cargo test -p zz_cli --test performance_check_regression str_`, `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`.

- [ ] **Step 2: Dogfood** — `cargo build -p zz_cli`, run prepend fixtures with `./target/debug/zz` both engines.

- [ ] **Step 3: Open PR to `dev`** — Title: `feat(perf): O(n) string prepend via in-place mutating append`.

---

## Self-review notes

- **Spec coverage:** Both root causes addressed: VM prepend (StrPrependTake), AOT prepend (zz_str_prepend_mut_lit already done), append optimization (freeze/thaw removal).
- **Step scan:** Every step names concrete files/signatures/tests/commands.
- **Type consistency:** `Op::StrPrependTake` variant matches existing `Op::StrConcatTake` pattern. `zz_str_prepend_mut_lit` signature matches declaration in strings.h.
- **Review Focus:** All five classes pinned by tests.
- **Proportion:** Plan is task/step granularity, not a transcript.

---

## Execution handoff

Plan complete and saved to `docs/superpowers/plans/2026-12-25-perf-string-prepend-fix.md`. Please review the plan. Which execution approach would you prefer?

- **Subagent-driven** — fresh subagent per task + fresh reviewer, whole-branch review at end.
- **Native** — I implement every task myself, one fresh reviewer at end.

For this plan I recommend **native**, because the tasks are narrow, well-scoped changes to specific files (`vm/op.rs`, `vm/runtime.rs`, `vm/compiler.rs`, `stmt.rs`, `strings.c`), and the plan already carries exact interfaces and tests.