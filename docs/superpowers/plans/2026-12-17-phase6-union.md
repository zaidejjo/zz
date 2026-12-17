# Phase 6 — Decide what `Union` is (execution plan)

**Goal:** Make `Union` no longer an *inferred/stored* type. Heterogeneous literals and `if`/`match` branch disagreement become compile errors with a fixit (Option 2), while `Union` survives only as a user-written annotation and as a diagnostic/message artefact (Option 3). Implemented 100%: decision doc, code change, tests, fixtures/parity registration.

**Architecture:** `zz_infer::merge_types` is the single place that synthesizes inferred unions from heterogeneous array/dict/list-comp elements. Change it to emit a diagnostic + fixit and return `Type::Error` instead of `Type::Union(...)`. All other consumers (`check_expr_array`, `check_expr_dict`, `check_expr_list_comp`) already thread `&mut Checker`, so they inherit the behavior. User-written `T | U` annotations (via `ast_to_type_inner`) keep producing `Type::Union`, and the IR/codegen already support `IrType::Union`, so nothing downstream is removed.

**Tech Stack:** Rust; crates `zz_infer`, `zz_type_check`, `zz_checker` (tests), `zz_diag_core` (error codes), `tests/fixtures` + `zz_cli/tests/e2e.rs` + `dual_engine_parity.rs` + `batch_lists.rs`.

**Spec:** `plans/zz_CHECKER.md` §7 Phase 6 (recommendation: Option 2 now + Option 3 for messages); `docs/checker/decisions.md` (where the Phase 6 decision entry is added).

**Global Constraints:**
- Branch off `dev` as `feat/checker-phase6-union`; small present-tense commits; tree clean at end.
- `cargo fmt`, zero clippy warnings, relevant tests green locally before any commit.
- Do not delete the `Type::Union` variant (user annotations + IR still need it).
- Do not add lint levels until they exist (Phase 5); keep Phase 6 to the union decision only.
- Every non-trivial branch/loop needs a test; trivial changes need none.

**Review Focus (failure modes not covered by a task's tests, with the test that pins each):**
1. Heterogeneous array literal `v := [1, "a"]` → must error, not infer `Array(Union(Int,Str))` — pinned by Task 2 test.
2. Heterogeneous dict literal `d := {"a": 1, "b": "x"}` → must error — pinned by Task 3 test.
3. `if c { 1 } else { "s" }` → must still error (no union inferred) — pinned by Task 4 test.
4. User annotation `v: [int | str] = [1, "a"]` → must still be accepted — pinned by Task 5 test (regression guard).
5. `.some(1), .none` merging (var payload folding, not a union) → must still infer `Option<int>` — pinned by Task 6 test (regression guard).
6. Empty `[]` / `{}` → deferred inference var, no error — pinned by Task 7 test (regression guard).

---

### Task 1: Record the Phase 6 union decision

**Files:**
- Create/Modify: `docs/checker/decisions.md` — append a "Phase 6 — Union" decision section.

**Interfaces:** None (document only). Consumes the assessment's three options; produces the chosen decision text.

- [ ] **Step 1: Write the decision text.** Add a section "## Decision: Phase 6 — Union is diagnostic-only, never inferred (Option 2 now + Option 3 for messages)" stating: inferred unions removed (`merge_types` errors on heterogeneous literals); user-written `T | U` annotations kept; `Union` remains only as a diagnostic/message artefact and in IR/codegen for user annotations; rationale (Option 1 is a language feature, current hybrid is worst of both worlds). Status: Decided & to be implemented in this phase.
- [ ] **Step 2: Commit.** `git add docs/checker/decisions.md && git commit -m "doc(checker): record Phase 6 union decision"`

---

### Task 2: `merge_types` stops producing inferred unions (heterogeneous literals error)

**Files:**
- Modify: `crates/zz_infer/src/lib.rs` — `merge_types`, `merge_types_hash`, `merge_types_linear`.
- Test: `crates/zz_checker/tests/type_check_tests.rs` — new test + update `array_mixed_types_form_union`.

**Interfaces:**
- Consumes: `Checker.merge_types(&mut self, types: Vec<Type>) -> Type` (InferOps trait, has `&mut self` = checker so it can push errors).
- Produces: on `distinct.len() > 1`, pushes a diagnostic (new error code) "array/dict literal mixes element types `int` and `str`" with a safe fixit ("annotate as `[int]` and convert `"a"`" / "make all elements the same type"), returns `Type::Error`. On `distinct.len() <= 1`, unchanged. `merge_types_hash`/`merge_types_linear` remain pure (no checker), so the error push happens in `merge_types` after they return `distinct`.

- [ ] **Step 1: Write the failing test.** `fn array_heterogeneous_literal_errors()` — `check_src("v := [1, \"a\"]")` asserts `has_errors(&r)` and that no `Type::Union` appears in `r.bindings["v"]`; message mentions the two element types.
- [ ] **Step 2: Run to verify it fails.** `cargo test -p zz_checker --test type_check_tests array_heterogeneous_literal_errors` → FAIL (no such test / currently infers union).
- [ ] **Step 3: Implement.** In `merge_types`, after computing `distinct`, if `distinct.len() > 1` push the diagnostic + fixit via `self.errors.push(...)` with an error code, return `Type::Error`; otherwise unchanged.
- [ ] **Step 4: Run to verify it passes.** Same command → PASS.
- [ ] **Step 5: Commit.**

---

### Task 3: Heterogeneous dict literal errors (same merge_types change, separate test)

**Files:**
- Test: `crates/zz_checker/tests/type_check_tests.rs`.

**Interfaces:** Consumes `Checker.merge_types` (already modified in Task 2). Produces nothing new.

- [ ] **Step 1: Write the failing test.** `fn dict_heterogeneous_literal_errors()` — `check_src("d := {\"a\": 1, \"b\": \"x\"}")` asserts errors present; message names key/value types.
- [ ] **Step 2: Run → FAIL.** `cargo test -p zz_checker --test type_check_tests dict_heterogeneous_literal_errors`.
- [ ] **Step 3: Implement.** No code change (Task 2 covers dict via `merge_types` for val_types). Confirm `check_expr_dict` routes both key_types and val_types through `merge_types` — it does (lib.rs:477-479). No edit needed.
- [ ] **Step 4: Run → PASS.**
- [ ] **Step 5: Commit.** (If no code changed, commit the test alone.)

---

### Task 4: `if`/match branch disagreement still errors (no inferred union)

**Files:**
- Test: `crates/zz_checker/tests/type_check_tests.rs`.

**Interfaces:** Consumes existing `check_expr_if`/`check_match` unification (first-arm-wins unify already errors on `int` vs `str`).

- [ ] **Step 1: Write the failing test.** `fn if_arms_disagree_errors()` — `check_src("x := if c { 1 } else { \"s\" }")` asserts errors present, no union inferred.
- [ ] **Step 2: Run → FAIL.**
- [ ] **Step 3: Implement.** None (already errors via unification). Confirm behavior.
- [ ] **Step 4: Run → PASS.**
- [ ] **Step 5: Commit.**

---

### Task 5: Regression guard — user union annotation still accepted

**Files:**
- Test: `crates/zz_checker/tests/type_check_tests.rs`.

**Interfaces:** Consumes `ast_to_type_inner` `TyKind::Union` → `Type::Union` (unchanged).

- [ ] **Step 1: Write the failing test.** `fn array_union_annotation_still_accepted()` — `check_src("v: [int | str] = [1, \"a\"]")` asserts no errors and `bindings["v"] == Array(Union(Int,Str))`.
- [ ] **Step 2: Run → FAIL** (this test currently exists as `array_union_annotation_accepted` at lib.rs:1438; verify it still passes after Task 2 — if Task 2 broke it, fix).
- [ ] **Step 3: Implement.** Ensure Task 2's change only fires when `distinct.len() > 1` from *inferred* element types; a user `[int | str]` annotation is a concrete expected type handled by `check_expr_array`'s expectation path + `find_union_violation`, not `merge_types` producing a union. No edit if still green.
- [ ] **Step 4: Run → PASS.**
- [ ] **Step 5: Commit.**

---

### Task 6: Regression guard — `.some(1), .none` merges to Option<int>, not union

**Files:**
- Test: `crates/zz_checker/tests/type_check_tests.rs` (exists as `array_variant_payload_var_merges` at lib.rs:1449).

**Interfaces:** Consumes `merge_types` var-folding behavior (unbound var matches anything via `eq_resolved`, binds to concrete).

- [ ] **Step 1:** Verify `array_variant_payload_var_merges` still passes after Task 2 (`.none` carries an unbound var; `merge_types([Option(int), Option(var)])` must fold to `Option(int)`, not error).
- [ ] **Step 2:** Run → PASS. No code change unless Task 2 broke it.
- [ ] **Step 3:** Commit if any change.

---

### Task 7: Regression guard — empty `[]`/`{}` deferred inference, no error

**Files:**
- Test: `crates/zz_checker/tests/type_check_tests.rs` (exists as `empty_array_deferred_inference` / `empty_dict_deferred_inference`).

**Interfaces:** Consumes `merge_types` empty branch → fresh var (unchanged).

- [ ] **Step 1:** Verify both empty tests still pass after Task 2 (`distinct` empty → fresh var, no error).
- [ ] **Step 2:** Run → PASS. Commit if any change.

---

### Task 8: Update the stale union-inference test

**Files:**
- Modify: `crates/zz_checker/tests/type_check_tests.rs` — `array_mixed_types_form_union` (lib.rs:1383).

**Interfaces:** This test asserts the OLD behavior (`[1,"a"]` → `Array(Union(Int,Str))` accepted cleanly). Must be replaced/removed since heterogeneous literals now error.

- [ ] **Step 1:** Rewrite `array_mixed_types_form_union` to assert the new error behavior (or delete and rely on Task 2's new test).
- [ ] **Step 2:** Run full `type_check_tests` → PASS.
- [ ] **Step 3:** Commit.

---

### Task 9: Fixture + parity registration for the new error

**Files:**
- Create: `tests/fixtures/checker/heterogeneous_literal.zz` (or per existing e2e fixture convention).
- Modify: `crates/zz_cli/tests/e2e.rs` (register fixture), `dual_engine_parity.rs` (`parity_strict!`), `batch_lists.rs` (batch or EXCLUDED with reason).

**Interfaces:** Consumes the checker error from Task 2. Produces an e2e fixture that exits 1 with "error" on stderr (success fixtures exit 0; error fixtures exit 1 with "error" on stderr per AGENTS.md testing conventions).

- [ ] **Step 1:** Write the `.zz` fixture (`v := [1, "a"]`) expecting a type-mismatch error.
- [ ] **Step 2:** Register in `e2e.rs` + `parity_strict!` in `dual_engine_parity.rs` + `batch_lists.rs`.
- [ ] **Step 3:** Run the e2e/parity/batch tests → PASS; ensure no `FIXED!` / unexpected-result shout.
- [ ] **Step 4:** Commit.

---

### Task 10: Full verification & commit

**Files:** Whole workspace.

- [ ] **Step 1:** `cargo fmt` and `cargo clippy --all-targets -- -D warnings` → clean.
- [ ] **Step 2:** `cargo test -p zz_infer -p zz_type_check -p zz_checker` → green.
- [ ] **Step 3:** Run the fast loop `./scripts/test-fast.sh` → green.
- [ ] **Step 4:** `git add -A`, verify `git status --porcelain` shows only intended files, commit `feat(checker): phase 6 — union no longer inferred; heterogeneous literals error`.
