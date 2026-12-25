# String Concat Performance — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make string self-concat (`s = s + rhs`) linear-time on both ZZ engines by extending the in-place append fast path to nested loops and straight-line take-assign, guarded by a regression test that fails if O(n²) realloc+copy returns.

**Architecture:** Two engines already have an in-place fast path (VM `Op::StrConcatTake` → `Arc::get_mut`+`push_str` at `vm/runtime.rs:3511`; AOT `zz_binop_cat` in-place at `strings.c:1531` requiring `refs==1`). The AOT lowering misses two shapes: (1) nested-loop `s = s + x` — hoisting only fires at `loop_depth >= 1` (`stmt.rs:553`), and (2) straight-line `s = s + x` — AOT's move-take path excludes StrConcat (`move_elide.rs:89`). Fix both: extend hoisting to nested loop depths, add an AOT take-path emitter for StrConcat that emits the in-place `zz_binop_cat` call when the receiver is uniquely owned, plus regression benchmarks and a strict-parity fixture.

**Tech Stack:** Rust workspace (`zz_lower`, `zz_codegen_runtime`, `zz_cli` test harness), embedded C runtime (`zz_codegen_runtime`), ZZ fixtures + `performance_check_regression.rs` benchmark harness.

**Spec:** This conversation's design decisions recorded under Decisions below (regression-first measurement, nested-loop hoisting, AOT take-path, emitted-C assertions). Out of scope: FlatArray widening, CRuntime→FfiStaticlib migration, VM-side changes (VM already linear).

## Global Constraints

- Branch `perf/string-concat-loops` off `dev`; PR to `dev`; never push to `dev`/`main` directly.
- Present-tense commits, small reviewable units (`feat(scope): ...`, `test(scope): ...`).
- `cargo fmt` and `cargo clippy --all-targets -- -D warnings` green before **every** commit.
- Tests order-independent (libtest runs in parallel).
- `cargo run -p zz_stdlib_meta --bin regen -- --check` stays green.
- Dogfooding gate (user convention): `cargo build -p zz_cli` then run `./target/debug/zz` — NOT `cargo install` (times out).
- zsh: never `echo ===`, never bare `==` in commands.
- Per-task test legs: `cargo test -p zz_lower`, `cargo test -p zz_cli --test e2e str_concat`, `ZZ_PARITY_VM_ONLY=1 cargo test -p zz_cli --test dual_engine_parity str_concat`, `cargo test -p zz_cli --test performance_check_regression`.

## Decisions

1. **Measure before fixing** — write regression benchmarks for straight-line and nested-loop self-concat; confirm O(n²) before changing code.
2. **Extend hoisting to nested loops** — `stmt.rs` hoisting currently gated on `loop_depth >= 1`; raise/remove the depth gate so nested loops also build a mutable builder.
3. **Add AOT take-path for StrConcat** — `move_elide.rs` currently returns `false` for StrConcat (`move_elide.rs:89`); add an emitter that lowers `s = s + x` to `zz_binop_cat(&s, x)` with an in-place fast path when `s` is uniquely owned, mirroring the vec insert take recipe.
4. **Verification = emitted-C assertions + benchmarks** — no timing-only tests; benchmarks use `performance_check_regression` pattern (`build_inline` + `run_meas_live`).

## Review Focus

Five failure modes pinned by tests in owning tasks:

1. **Nested-loop self-concat is O(n²)** — `s = s + x` inside a `for` inside a `for` rebuilds the string per iteration. → nested-loop hoisting test with a linear-time assert.
2. **Straight-line self-concat is O(n²)** — `s = s + x` at module top-level clones the receiver per statement. → straight-line benchmark + emitted-C assertion that no clone happens.
3. **Alias independence** — `t := s; s = s + \"x\"` must leave `t` unchanged. → alias case in fixture.
4. **Non-literal rhs** — `s = s + \" \" + \"world\"` must stay linear. → chained concat case in fixture.
5. **Empty rhs is a no-op** — `s = s + \"\"` must not realloc. → empty-rhs case in fixture.

---

### Task 1: Benchmark current behavior (regression first)

**Files:**
- Create: `crates/zz_cli/tests/performance_check_regression.rs` — add `regression_stdlib_str_concat_stays_linear` (straight-line) and `regression_stdlib_str_concat_nested_stays_linear` (nested loop).

**Interfaces:**
- Consumes: existing `build_inline`/`run_meas_live` harness (see `regression_module_global_vec_insert_stays_linear` at line 243).
- Produces: benchmarks that fail if wall time scales quadratically with input size (linear-time assert), and confirm the current O(n²) state before any code change.

- [ ] **Step 1: Write the failing benchmark**

`regression_stdlib_str_concat_stays_linear`: build a ZZ program doing `s = s + "x"` N times at top-level (straight-line), assert wall time < linear threshold (e.g. N iterations completes in < 60s). `regression_stdlib_str_concat_nested_stays_linear`: same but inside nested loops.

- [ ] **Step 2: Run to confirm current state**

Run: `cargo test -p zz_cli --test performance_check_regression str_concat`
Expected: FAIL (wall time exceeds threshold → confirms O(n²) on both engines today).

- [ ] **Step 3: Record baseline**

Record the measured wall times as the pre-fix baseline in the ledger.

- [ ] **Step 4: Commit** (benchmark only, no code change)

```bash
git add crates/zz_cli/tests/performance_check_regression.rs
git commit -m "test(perf): add string-concat linear-time regressions"
```

### Task 2: Extend AOT hoisting to nested loops

**Files:**
- Modify: `crates/zz_lower/src/stmt.rs` (the hoisting block at :553-555).

**Interfaces:**
- Consumes: existing hoisting mechanism (`emit_ensure_mutable`, `zz_str_append_mut_str`, `zz_str_freeze`, `accumulated_names`).
- Produces: nested-loop `s = s + x` builds a mutable builder before the outer loop, appends per inner iteration, freezes after — linear time.

- [ ] **Step 1: Write the failing test**

Fixture: nested loops building a string; assert output correct and wall time linear (e2e + emitted-C assertion that `zz_str_append_mut_str` appears, no per-iteration `zz_binop_cat`).

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test -p zz_cli --test e2e str_concat_nested`
Expected: FAIL (nested loop currently O(n²) / slow).

- [ ] **Step 3: Implement**

Remove or relax the `loop_depth.get() >= 1` gate so nested loops also trigger the mutable-builder hoisting. Ensure pre/post code is emitted once per enclosing loop level, not per iteration.

- [ ] **Step 4: Run to verify it passes**

Expected: nested-loop fixture green, linear wall time.

- [ ] **Step 5: Run full e2e + parity for str_concat**

`cargo test -p zz_cli --test e2e str_concat` and `ZZ_PARITY_VM_ONLY=1 cargo test -p zz_cli --test dual_engine_parity str_concat`.

- [ ] **Step 6: Gates + commit**

`cargo fmt && cargo clippy --all-targets -- -D warnings`, then commit.

### Task 3: Add AOT take-path for straight-line self-concat

**Files:**
- Modify: `crates/zz_lower/src/move_elide.rs` (the `MoveKind::StrConcat(_) => false` at :89).
- Modify: `crates/zz_lower/src/expr.rs` (if a new emit path is needed for the take call).
- Modify: `crates/zz_lower/src/units.rs` (emitted-C assertion pin).
- Create: `tests/fixtures/stdlib/str_concat_self_assign_test.zz`
- Modify: `crates/zz_cli/tests/e2e.rs`, `crates/zz_cli/tests/dual_engine_parity.rs`, `crates/zz_cli/tests/batch_lists.rs`.

**Interfaces:**
- Consumes: `move_elide::classify_self_concat` (returns `MoveKind::StrConcat(var)`).
- Produces: `s = s + x` at statement position lowers to `zz_binop_cat(&s, x)` with `s` loaded uniquely (refs==1 → in-place append), expression context keeps `zz_binop_cat` clone path (value semantics preserved).

- [ ] **Step 1: Probe current AOT emission**

Lower `s = s + x` at module top-level; check whether `zz_binop_cat` receives a cloned receiver (refs==2 → always copies) or a borrowed one (refs==1 → in-place). Record observed emission.

- [ ] **Step 2: Write emitted-C pin**

Assert that statement-position self-concat emits `zz_binop_cat(&{cid}, ...)` without `zz_clone(` on the receiver; expression context keeps exactly one clone.

- [ ] **Step 3: Implement**

Extend `move_elide.rs` `MoveKind::StrConcat` handling to emit the take path (`zz_binop_cat` on the borrowed receiver) instead of falling through to generic store.

- [ ] **Step 4: Flip the pin**

Assertion now passes (no receiver clone).

- [ ] **Step 5: Fixture + registrations**

`str_concat_self_assign_test.zz`: alias independence, expression context, non-literal rhs, empty rhs. Register success/e2e/parity/batch.

- [ ] **Step 6: Run full verification + gates + commit**

`cargo test -p zz_lower`, `cargo test -p zz_cli --test e2e str_concat`, `ZZ_PARITY_VM_ONLY=1 cargo test -p zz_cli --test dual_engine_parity str_concat`, `cargo test -p zz_cli --test performance_check_regression str_concat`, `cargo fmt`, `cargo clippy --all-targets -- -D warnings`.

### Task 4: Regression benchmarks pass + full gate

**Files:** none (verification + PR prep)

- [ ] **Step 1: Run the Task 1 benchmarks**

`cargo test -p zz_cli --test performance_check_regression str_concat`
Expected: PASS (linear, below threshold).

- [ ] **Step 2: Full fast gate**

```bash
cargo test -p zz_lower
cargo test -p zz_cli --test e2e str_concat
cargo test -p zz_cli --test dual_engine_parity str_concat
cargo test -p zz_cli --test batched_parity inventory
cargo fmt --check && cargo clippy --all-targets -- -D warnings
```
Expected: all green.

- [ ] **Step 3: Open PR to `dev`**

Title: `feat(perf): linear-time string self-concat`; body lists commits, Review Focus items, and confirms no VM change (VM already linear).

---

## Self-review notes

- Spec coverage: all four decisions (measure-first → Task 1, nested-loop hoisting → Task 2, AOT take-path → Task 3, out-of-scope named in Decisions) have owning tasks. No timing-only tests.
- Type consistency: fixture names used consistently across create/register steps; macro names (`e2e_success_test!`, `parity_strict!`, `batch_lists.rs` ELIGIBLE) match existing usage.
- Proportion: plan is task/step granularity, not a transcript; code bodies not written (AOT take-path algorithm mirrors the existing vec-insert take recipe already in-file).
- Known risk: if `move_elide::classify_self_concat` doesn't fire for the exact `s = s + x` shape (e.g. nested field or path receivers), Task 3 Step 1 surfaces it before any C/Rust edit; the alias and expression fixtures (Review Focus 1, 3-4) are the behavioral backstop, and strict parity is the cross-engine backstop.

---

## Execution handoff

Plan complete and saved to `docs/superpowers/plans/2026-12-25-perf-string-concat.md`. Please review the plan. Which execution approach would you prefer?

- **Subagent-driven** - A fresh subagent implements each task and a fresh reviewer checks it before the next one starts, then a whole-branch review at the end. Most thorough; costs a fresh context per task and per review.
- **Native** - I implement every task myself in this session, then one fresh reviewer on the most capable model checks the whole branch. Cheapest and fastest; no independent review until the end.

For this plan I recommend **native**, because the tasks are narrow probe/fix cycles touching narrow files (`stmt.rs`, `move_elide.rs`, fixtures), and the plan already carries the exact interfaces and tests. Does the plan capture what you want, and which approach should we use?
