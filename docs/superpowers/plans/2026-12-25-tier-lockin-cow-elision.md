# Tier Lock-in + COW Elision Extension — Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.
> On approval, save this plan to `docs/superpowers/plans/2026-12-25-tier-lockin-cow-elision.md` before executing.

**Goal:** Lock in the dual-engine tier policy (hard CI gate on the duplicated-semantics CRuntime tier + truth-sync AGENTS.md), then remove the remaining eager-copy COW taxes in the AOT lowering for the mutating vec natives — `insert` first (a verified gap), then `pop`/`remove` per the audit.

**Architecture:** The tier inventory (`zz_stdlib_meta::inventory`) already classifies every stdlib entry; we add a committed-baseline test so the CRuntime tier can only change through a visible diff. For COW: the AOT already mutates uniquely-owned receivers in place (`zz_vec_push` pattern: statement-position borrow + `refs == 1` in-place fast path), but `zz_vec_insert` (`collections.c:1699`) unconditionally dups (`zz_array_dup` at :1709) even at `refs == 1` — while the VM's `Op::VecInsert` is already in-place (`try_unwrap`, `vm/runtime.rs:1474`). We extend the proven push pattern to the remaining vec mutators, closing an AOT-vs-VM perf divergence with no VM change.

**Tech Stack:** Rust workspace (`zz_stdlib_meta`, `zz_lower`, `zz_cli` test harness), embedded C runtime (`zz_codegen_runtime`), ZZ fixtures + strict dual-engine parity.

**Spec:** This conversation's design decisions (recorded under Decisions below): hard CI gate; emitted-C assertions only (no timing harness); COW shapes cheapest-first with an audit-first task. Out of scope: FlatArray widening, CRuntime→FfiStaticlib migrations, string-builder runtime change, any VM-side change.

## Global Constraints

- Branch `feat/tier-lockin-cow-elision` off `dev`; PR to `dev`; never push to `dev`/`main` directly.
- Present-tense commits, small reviewable units (`feat(scope): ...`, `test(scope): ...`, `docs: ...`).
- `cargo fmt` and `cargo clippy --all-targets -- -D warnings` green before **every** commit (zero warnings enforced).
- Tests order-independent (libtest runs in parallel; never rely on another test's registration).
- Every strict parity fixture must be batched or listed in `EXCLUDED` with reason (inventory test in `batched_parity` enforces).
- `cargo run -p zz_stdlib_meta --bin regen -- --check` must stay green (drift gate).
- Dogfooding gate: `cargo install --path crates/zz_cli` before running `zz` on new compiler work.
- zsh: never `echo ===`, never bare `==` in commands.
- Per-task test legs: `cargo test -p zz_stdlib_meta`, `cargo test -p zz_lower`, `ZZ_PARITY_VM_ONLY=1 cargo test -p zz_cli --test dual_engine_parity`, `cargo test -p zz_cli --test batched_parity`, plus the touched e2e tests.

## Decisions (from design Q&A — the spec)

1. **Hard CI gate** for the CRuntime tier: exact set-equality against a committed baseline; any tier change requires editing the baseline in the same PR; growth fails with policy instructions.
2. **Verification = emitted-C assertions** (`units.rs` contains-pattern) + strict parity fixtures. No timing/bench harness in this plan.
3. **COW order: cheapest-first** — `vec.insert` (verified gap), then `vec.pop`/`vec.remove` as pinned by the audit task.
4. Explicitly skipped: FlatArray widening, CRuntime→FfiStaticlib migration, string building (needs a runtime change; strings immutable by design), VM-side work (VM already in-place).

## Review Focus

Five failure modes this plan's tasks must not let through — each pinned by a test in the owning task:

1. **Aliased receiver observes mutation** (`b := a; a.insert(0, x)` → `b` must be unchanged). Value semantics is the crown jewel; the in-place fast path may only fire at `refs == 1`. → alias case in Task 4 and Task 5 fixtures.
2. **Expression-context calls lose copy semantics** (`c := a.insert(0, x)` → `a` must be unchanged). → expression-context case in Task 4/5 fixtures + the un-flipped expression pin in `units.rs`.
3. **Negative-index wrap and out-of-bounds error behavior diverge across engines** (`zz_vec_insert` wraps negatives at `collections.c:1704`, errors OOB at `:1705-1708`). → happy-path negative index in success fixture (Task 4/5) + `e2e_error_test!` OOB fixture (exit 1, "error" on stderr).
4. **Magic-tag arrays (stack/literal/arena) get mutated in place**, corrupting loop arenas. The `refs == 1` guard must not fire for `ZZ_ARRAY_STACK_MAGIC`/`LIT`/`ARENA` (magic values ≠ 1 — verify, then rely on). → Task 4 C step documents the guard; fixture includes an array literal mutated inside a loop.
5. **Tier gate fails opaquely or docs drift again** (the bug this plan fixes: AGENTS.md claimed math twins were unwired when `c_impl.rs:131` wires them). → Task 1 failure message includes policy + fix instructions; Task 2 syncs sections; `regen --check` stays green everywhere.

---

### Task 1: CRuntime tier gate test

**Files:**
- Modify: `crates/zz_stdlib_meta/src/lib.rs` (extend the existing `#[cfg(test)] mod tests`, beside `inventory_covers_every_signature`)

**Interfaces:**
- Consumes: `crate::inventory::{rows, Tier}` (`inventory.rs:638` `rows() -> Vec<InventoryRow>` with `name: String, tier: Tier`).
- Produces: `const CRUNTIME_BASELINE: &[&str]` (sorted) and `#[test] cruntime_tier_matches_baseline` — later tasks and PR reviewers rely on this as the tier-change touchpoint.

- [ ] **Step 1: Write the failing test**

In the tests module, add `cruntime_tier_matches_baseline()`: collect `inventory::rows()` filtered to `tier == Tier::CRuntime`, map to names, sort; compare against a placeholder `CRUNTIME_BASELINE: &[&str] = &[]`. On mismatch, print the actual sorted list one-per-line plus instructions: new stdlib defaults to PureZz or FfiStaticlib; CRuntime duplicates semantics in Rust and C and needs a benchmark justification; to change this set, edit `CRUNTIME_BASELINE` in the same PR with a comment (shrinking encouraged, growth requires a stated reason).

- [ ] **Step 2: Run it to see the real list**

Run: `cargo test -p zz_stdlib_meta cruntime`
Expected: FAIL, printing the current CRuntime name list.

- [ ] **Step 3: Paste the printed list as the baseline**

Set `CRUNTIME_BASELINE` to the printed names (sorted). Assert exact set equality in BOTH directions: report names missing from the baseline (tier moved away — good, shrink the baseline) and names in the baseline but absent (growth — needs justification) — never `assert!(missing.is_empty())` alone.

- [ ] **Step 4: Verify green**

Run: `cargo test -p zz_stdlib_meta`
Expected: PASS (all crate tests).

- [ ] **Step 5: Verify the drift gate still holds**

Run: `cargo run -p zz_stdlib_meta --bin regen -- --check`
Expected: exit 0 (no drift).

- [ ] **Step 6: Commit**

```bash
git add crates/zz_stdlib_meta/src/lib.rs
git commit -m "feat(stdlib_meta): gate CRuntime tier against a committed baseline"
```

### Task 2: AGENTS.md truth-sync + tier policy

**Files:**
- Modify: `AGENTS.md`

**Interfaces:**
- Consumes: Task 1's gate (named in the policy text).
- Produces: accurate agent-facing docs; nothing downstream consumes AGENTS.md programmatically.

- [ ] **Step 1: Fix the stale math claim**

In the "Pure-ZZ stdlib functions" section, remove "intentionally not wired into `native_impl` until VM-side libm natives are added" (stale: `c_impl.rs:131` wires them; `zz_stdlib/src/natives/math/mod.rs` ships VM libm natives via `CValue` trampolines). State: the `std.math` transcendentals are libm natives — one libm call site shared by both engines through the `zz_math_*` C symbols, bit-identical; `pow` and `abs` stay pure-ZZ (reasons documented in `natives/math/mod.rs:14-19`).

- [ ] **Step 2: Document the tier system and policy**

Add a short "Stdlib tiers" subsection to the stdlib section: the tiers (`PureZz` / `CRuntime` / `FfiStaticlib` / `VmOnly` / `Const`), where each lives (`zz_stdlib_meta/src/inventory.rs`, rendered `inventory.md`), the policy (new stdlib defaults PureZz or FfiStaticlib; CRuntime needs a benchmark justification + a baseline edit in the Task-1 gate test), and that `regen --check` drift-gates derived files.

- [ ] **Step 3: Verify scope and commit**

`git diff --stat` shows only `AGENTS.md`; `grep -n "not wired" AGENTS.md` finds nothing.

```bash
git add AGENTS.md
git commit -m "docs(agents): sync math and tier sections with shipped inventory"
```

### Task 3: Audit — pin current receiver lowering for vec mutators

**Files:**
- Modify: `crates/zz_lower/src/units.rs` (existing emitted-C assertion module)

**Interfaces:**
- Consumes: the existing lower-and-assert pattern in `units.rs` (`code.contains(...)` checks, e.g. the `zz_vec_push_take` tests at :1277-:1386).
- Produces: green pin tests for four shapes — void-context `arr.insert(i, x)`, `arr.remove(i)`, `arr.pop()`, and expression-context `c := a.insert(i, x)` — each asserting today's actual emission with a `// GAP:` comment on the void-context ones. Tasks 4 and 5 flip exactly these pins.

- [ ] **Step 1: Read the mechanism being pinned**

`crates/zz_lower/src/expr.rs:5360-5400`: the `borrow_recv` match currently admits only `zz_vec_push` | `zz_vec_append`; everything else takes the generic path (receiver handled per `emit_expr`'s rules — assert what is actually true, not what you assume).

- [ ] **Step 2: Write pin tests, run, then set each assertion to the observed truth**

One test per shape; lower the snippet, and assert the observed facts (e.g. whether a `zz_clone(` of the receiver appears, which `zz_vec_*` symbol is emitted). Mark each void-context test with `// GAP: receiver still cloned/borrowed-generic; flip in Task 4/5`. Keep the expression-context test asserting the receiver IS cloned (correct value semantics — never flips).

- [ ] **Step 3: Verify green and commit**

Run: `cargo test -p zz_lower`
Expected: PASS — pins document today; nothing changes behavior yet.

```bash
git add crates/zz_lower/src/units.rs
git commit -m "test(lower): pin receiver-clone lowering for vec mutators"
```

### Task 4: `vec.insert` in place at refs==1 (AOT only)

**Files:**
- Modify: `crates/zz_codegen_runtime/src/runtime/collections.c` (`zz_vec_insert`, :1699)
- Modify: `crates/zz_lower/src/expr.rs` (the `borrow_recv` match, :5373-5376)
- Modify: `crates/zz_lower/src/units.rs` (flip Task 3's void-context insert pin)
- Create: `crates/zz_cli/tests/fixtures/stdlib/vec_insert_inplace_test.zz`
- Create: `crates/zz_cli/tests/fixtures/errors/vec_insert_oob_test.zz` (follow the existing error-fixture layout)
- Modify: `crates/zz_cli/tests/e2e.rs`, `crates/zz_cli/tests/dual_engine_parity.rs`, `crates/zz_cli/tests/batch_lists.rs` (registrations)

**Interfaces:**
- Consumes: Task 3's pinned emission for void- and expression-context insert.
- Produces: `zz_vec_insert` semantics — same signature `(zz_value arr, zz_value idx, zz_value item, int *err)`; when `arr.arr->refs == 1` it mutates `arr` in place and returns under the same refcount convention as `zz_vec_push`'s fast path (read it first — Step 1); otherwise unchanged (dup). AOT statement-position `arr.insert(i, x)` on an `Expr::Ident` receiver borrows the receiver instead of cloning.

- [ ] **Step 1: Extract the exact convention from the working push path**

Read `zz_vec_push`'s in-place branch in `collections.c` and its void-context emission (the pattern `expr.rs:5382` documents: "zz_vec_push sees refs == 1 and mutates in place"). Write down its return/refcount convention — the insert fast path must mirror it exactly. Also confirm the magic-tag guards (`ZZ_ARRAY_STACK_MAGIC`/`LIT`/`ARENA` at `collections.c:1721-1728`) are distinct from a literal `refs == 1` so the fast path cannot fire for them; note it in the commit message body.

- [ ] **Step 2: Add the refs==1 fast path to `zz_vec_insert`**

After the tag/bounds checks (:1700-1708, including negative-index wrap) and before the unconditional `zz_array_dup` (:1709): when `arr.arr->refs == 1`, operate on `arr` directly — growth, shift, `zz_clone_for_store(item)`, return — mirroring Step 1's convention; keep the dup as the else-fallback. Bounds/negative/OOB behavior byte-identical to today.

- [ ] **Step 3: Extend the borrow gate in `expr.rs`**

Add `Some("zz_vec_insert")` to the `borrow_recv` `matches!` at :5373-5376. No other lowering logic changes: `clone_recv` keeps cloning for expression context (value semantics preserved by the COW path).

- [ ] **Step 4: Flip Task 3's void-context insert pin**

The void-context pin now asserts the receiver is NOT `zz_clone`d and the call emits `zz_vec_insert` directly on the variable. The expression-context pin must still pass unchanged (receiver cloned).

- [ ] **Step 5: Write `vec_insert_inplace_test.zz`**

Cases: (a) loop inserting at index 0, 2000 iterations, assert len + spot elements; (b) alias case `b := a` → insert into `a` → assert `b` unchanged (Review Focus 1); (c) expression case `c := a.insert(0, x)` → assert `a` unchanged (Review Focus 2); (d) negative-index insert; (e) array literal mutated inside a loop (Review Focus 4). Last line prints a non-empty success marker.

- [ ] **Step 6: Write the OOB error fixture**

`vec_insert_oob_test.zz`: insert at `len + 1` → runtime error. Register with `e2e_error_test!` (exit 1, "error" on stderr; Review Focus 3).

- [ ] **Step 7: Register parity + batching**

`e2e_success_test!` in `e2e.rs`; `parity_strict!` in `dual_engine_parity.rs`; batched entry in `batch_lists.rs` (not `EXCLUDED`). VM is unchanged (`Op::VecInsert` already in-place, `vm/runtime.rs:1474`) — parity must remain strict-identical.

- [ ] **Step 8: Run the full verification set**

```bash
cargo test -p zz_lower
ZZ_PARITY_VM_ONLY=1 cargo test -p zz_cli --test dual_engine_parity vec_insert
cargo test -p zz_cli --test batched_parity
```
Expected: all PASS. Then dogfood (AGENTS.md rule): `cargo install --path crates/zz_cli` and run the fixture both ways (`zz run`, `zz run --native`) — identical output.

- [ ] **Step 9: Gates + commit**

```bash
cargo fmt && cargo clippy --all-targets -- -D warnings
git add -A
git commit -m "feat(codegen): mutate vec.insert in place at refs==1, borrow receiver in void context"
```

### Task 5: `vec.pop` / `vec.remove` — same recipe

**Files:**
- Modify: `crates/zz_codegen_runtime/src/runtime/collections.c` (`zz_vec_pop`, `zz_vec_remove`)
- Modify: `crates/zz_lower/src/expr.rs` (add `zz_vec_pop`, `zz_vec_remove` to the `borrow_recv` match)
- Modify: `crates/zz_lower/src/units.rs` (flip Task 3's pop/remove pins)
- Create: `crates/zz_cli/tests/fixtures/stdlib/vec_pop_remove_inplace_test.zz`
- Modify: `e2e.rs`, `dual_engine_parity.rs`, `batch_lists.rs` (registrations; add an OOB error fixture for `remove` if its bounds behavior errors — pin whatever the current behavior is)

**Interfaces:**
- Consumes: Task 3's pins (current emission + return conventions), Task 4's recipe.
- Produces: `zz_vec_pop`/`zz_vec_remove` mutate in place at `refs == 1` under the push convention; AOT void-context Ident receivers borrow. Their return values keep their existing checker-table conventions (pop → element, remove → whatever it returns today — the recipe never changes the public return).

- [ ] **Step 1: Confirm each native's current semantics from the pins**

Task 3's pins + `collections.c` bodies tell you the return convention. `zz_vec_remove` operates on a dup'd `out` (see :1690-1695 shift loop) — expected dup-always, same gap as insert. If either already mutates in place at `refs == 1`, only extend the borrow gate and flip the pin (note it in the commit body).

- [ ] **Step 2: Apply Task 4's exact recipe to both natives**

C fast path mirroring Task 4 Step 1-2 (convention + magic-tag note), then `expr.rs` borrow-gate entries, then flip the pins.

- [ ] **Step 3: Fixture + registrations**

`vec_pop_remove_inplace_test.zz`: alias-independence and expression-context cases for both natives, plus a `x := arr.pop()` case. Register success/e2e/parity/batch exactly as Task 4 Steps 5-7.

- [ ] **Step 4: Run Task 4 Step 8's verification set (substituting the fixture names) + gates + commit**

```bash
cargo fmt && cargo clippy --all-targets -- -D warnings
git add -A
git commit -m "feat(codegen): mutate vec.pop/vec.remove in place at refs==1"
```

### Task 6: Full local gate + PR prep

**Files:** none (verification + PR)

- [ ] **Step 1: Full fast gate**

```bash
./scripts/test-fast.sh
cargo test -p zz_stdlib_meta
cargo run -p zz_stdlib_meta --bin regen -- --check
cargo fmt --check && cargo clippy --all-targets -- -D warnings
```
Expected: all green. Then the slow native legs in the background (per AGENTS.md long-command rule): `cargo test -p zz_cli --test dual_engine_parity`.

- [ ] **Step 2: Open the PR to `dev`**

Title: `feat: tier lock-in + in-place vec mutators`; PR body lists the six commits, the Review Focus items with their tests, and the confirmed non-goals (VM untouched, no FlatArray widening, no migrations).

---

## Self-review notes

- Spec coverage: all four Q&A decisions have owning tasks (gate → 1, docs → 2, audit-first/cheapest-first → 3-5, out-of-scope named in Decisions). No timing harness anywhere.
- Type consistency: native names (`zz_vec_insert`/`zz_vec_pop`/`zz_vec_remove`) match `c_impl.rs:78-80`; fixture names used consistently across create/register steps.
- Proportion: the only subtle code is the C refcount convention, which the plan refuses to transcribe and instead pins to the working push path (Step 1 of Task 4) — the executor reads the template in-file.
- Known risk: if `zz_vec_push`'s return convention differs from what the void-context emission expects, Task 4 Step 1 surfaces it before any C edit; the alias and expression fixtures (Review Focus 1-2) are the behavioral backstop, and strict parity is the cross-engine backstop.