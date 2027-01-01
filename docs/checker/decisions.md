# Checker Hardening — Decisions

## Decision: closure capture semantics = capture by reference (live variable)

**Decision:** Closures capture variables **by reference** — the closure shares the captured variable with its enclosing scope and reads/writes its current value at call time. Mutations to a captured variable are visible both inside the closure and in the enclosing scope (and vice versa).

**Status:** Decided & implemented in the VM (`Interp` session) engine. Remaining: confirm the AOT/native engine matches; document; add dual-engine parity fixtures.

## Evidence (VM behavior, verified by direct execution)

| Scenario | VM result | Interpretation |
|----------|-----------|----------------|
| `x := 1; f := \|y\| y + x; x = 99; println(f(1))` → `100` | closure reads mutated `x` | live reference read |
| `x := 1; f := \|y\| { x = x + y; x }; f(10); println(x)` → `11`, `11` | closure writes outer `x`, visible outside | live reference write, bidirectional |

Source tests confirming this model: `vm_module_scope_loop_capture` ("Per-iteration rebinding: the captured value tracks the current iteration, not a stale first binding") and the block-local capture test in `crates/zz_runtime/src/vm/tests.rs` ("settling the slot-homed closure must still leave the outer binding intact").

`snapshot_env` (`crates/zz_runtime/src/value.rs`) deep-clones the captured env, but only for cross-thread `spawn`/worker paths; same-thread closure calls share the `Rc<RefCell<Env>>` environment, i.e. reference semantics.

## Alternatives considered

1. **Capture by copy (snapshot)** — deep-copy captured values at closure-creation time; closure sees a frozen snapshot, immune to later mutation. Simple to reason about and trivial to make native match (native can copy values into the closure struct). **Rejected** — contradicts the observed VM behavior (prints 100/11, not 2) and would be a silent behavior change for existing programs. Would also break the "per-iteration rebinding tracks current iteration" loop-capture pattern that existing tests and programs rely on.

2. **Capture by reference (chosen)** — closure shares the variable. Matches VM. Sound because the checker already tracks captured variables via `capture_set` / `param_escape` and excludes them from slot fast paths / move optimizations (see `crates/zz_lower/src/param_escape.rs`, `green.rs`). Native backend must materialize captured variables in a shared, addressable cell (env slot) so both engines see identical reads/writes.

## What must agree

All four must implement capture-by-reference identically:
- **Checker** (`zz_checker` / `zz_type_check`): infer closure param/return types, type captured-variable uses, report errors; mark captured bindings so lowering keeps them addressable.
- **ZVM** (`zz_runtime` VM + `Interp` env cell): already reference — closure reads/writes the shared env cell.
- **Native/AOT** (`zz_lower` → C): captured vars must live in a shared heap/stack cell reachable by both the outer frame and the closure frame, not copied by value.
- **Docs** (`docs/language/variables-functions.md`): state capture-by-reference, with read/write-visibility example.

## Divergence policy

Any VM-vs-native divergence on capture (read or write visibility) is a **P0 bug**. Add dual-engine parity fixtures (Phase 1) to guard it:
- closure mutating captured var
- closure outliving its scope
- closures in loops
- nested closures
- closures capturing struct/array values

## Related decision (deferred)

"Eliminate the double check in `zz run`" (loader already checks each module once via `per_module_results`; `main.rs` then merges + calls `build_program`→`check_program_typed` again). Identified as a Phase 1 performance candidate but **not implemented** in this session: replacing the merge+recheck requires threading `per_module_results` through codegen while preserving decorator expansion (`expand_program` runs in `build_program`, not in the loader's per-module check). Risk of regressing the run path. Tracked in `docs/checker/decisions.md` as a known candidate, not a completed fix.

---

## Phase 1 — Checker Inference Context (branch `feat/checker-inference-context`)

### Decision: inference variables carry origin and support snapshots (PR 1)

**Decision:** `Unifier` variables record a `VarOrigin` (span + static reason) at allocation. `Unifier::snapshot`/`rollback`/`commit` provide journal-based speculative checking — bindings made while a snapshot is live are journaled and can be undone. `Unifier::unresolved_ids` returns deduplicated, ascending unresolved var ids.

**Rationale:** Lets the checker report "cannot infer the type of `f`" at the construct whose type is unknown (e.g. the parameter `x` in `f := |x| x`) instead of only at the whole declaration. Snapshots enable speculative type-checking (method probing, union trials) without side effects.

**Files:** `crates/zz_unify/src/lib.rs` (`VarOrigin`, `Snapshot`, `fresh_var_at`, `unresolved_ids`, journal)

### Decision: precise mismatch labels (PR 2 items A–G)

**Decision:** Type-mismatch diagnostics now name the target (parameter, field, variable, array element) and point at both ends of the mismatch — the value ("found `X` here") and the expected type ("expected `Y` here"). Return mismatches label the declared return type via `Checker.current_ret_span`. Struct-literal field mismatches name the field and struct; escaping union members are rejected (not just unified on the fitting member). Unknown struct fields suggest the closest existing field. Unknown method accesses list available methods ranked by shared prefix.

**Rationale:** Beginner-friendly diagnostics that point at the exact expression to fix, not the whole statement.

**Files:** `crates/zz_type_check/src/check_stmt.rs`, `crates/zz_type_check/src/lib.rs`, `crates/zz_scope/src/lib.rs`, `crates/zz_checker_core/src/lib.rs` (`current_ret_span`)

### Decision: `Coercion` enum + `CheckResult.coercions` (PR 2 item G)

**Decision:** A `Coercion::IntToFloat { arg_span, param }` enum is recorded in `Checker.coercions` whenever an Int argument is accepted for a Float parameter. Exposed as `CheckResult.coercions` so downstream passes (HIR, native codegen) can insert casts without re-deriving them. Wired into `check_program_impl` and both loader `CheckResult` construction sites.

**Rationale:** Single source of truth for coercions; avoids re-deriving Int→Float coercion decisions in codegen.

**Files:** `crates/zz_checker_core/src/lib.rs` (`Coercion`, `Checker.coercions`, `CheckResult.coercions`), `crates/zz_type_check/src/check_call_args.rs`, `crates/zz_checker/src/checker/mod.rs`, `crates/zz_loader/src/lib.rs`

### Decision: deferred generic bounds as Z0077 obligations (PR 3)

**Decision:** Generic bound obligations are recorded at call sites via `defer_bounds` and solved once every body in the module has been checked via `solve_deferred_bounds`. Errors use `ErrorCode(77)` ("deferred generic bound not satisfied"). A call like `need(xs[0])` where `xs` starts as `[]` no longer fails eagerly — a later assignment that pins `xs`'s element type lets the bound be verified.

**Rationale:** Eager bound checking at call sites rejects well-typed programs where a later statement pins a generic argument. Deferral matches the single-pass checking model.

**Files:** `crates/zz_infer/src/lib.rs` (`defer_bounds`, `solve_deferred_bounds` with `ErrorCode(77)`), `crates/zz_diag_core/src/lib.rs` (Z0077 catalog entry)

### Decision: origin-based unresolved-var reporting (PR 4)

**Decision:** Unresolved-variable diagnostics carry secondary labels at the origin span recorded by `fresh_var_at` (e.g. "the type of this closure parameter is never inferred" on `x` in `f := |x| x`).

**Rationale:** Points the user at the specific construct whose type is unknown, not just the declaration.

**Files:** `crates/zz_type_check/src/lib.rs` (`fresh_var_at` for closure params), `crates/zz_checker/src/checker/mod.rs` (origin labels on cannot-infer errors)

### Decision: delete `reserve_vars_above` (PR 4)

**Decision:** Replaced `Unifier::reserve_vars_above` with `Unifier::ensure_next_var_at_least`. The cross-module var-id offset now uses `unresolved_ids` (already deduplicated, ascending) instead of the removed `max_var_id` scan.

**Rationale:** `reserve_vars_above` was a thin wrapper around a `next_var` comparison; inlining it via a more precisely named method reduces API surface.

**Files:** `crates/zz_unify/src/lib.rs` (deleted `reserve_vars_above`, added `ensure_next_var_at_least`), `crates/zz_checker/src/checker/mod.rs` (call site), `crates/zz_infer/src/lib.rs` (deleted `max_var_id` and its tests)

### Deferred (not part of Phase 1)

- **True expectation propagation** (`x: float = 1` made valid): requires `Op::ToFloat` in the VM plus AOT lowering; deferred to Phase 6 / PR 2b.
- **Closed-interface exhaustive checking**: trait-implementor-set enumeration for bound errors; not specified concretely, deferred.
- **Double-check elimination in `zz run`**: performance candidate, not implemented due to risk of regressing the run path.

## Decision: supertraits and associated types (Phase 4, gated)

**Status:** Deferred.

**Decision:** Phase 4 does NOT add supertraits or associated types to user traits. `TraitSig` keeps `methods` + `deprecated` only; there is no supertraits list and no associated-type map. Bound checking stays nominal via `implements_trait` against the `impl_table`.

**Reasoning:** `docs/checker/traits-design.md` defers user-defined traits entirely, and the language roadmap has not confirmed supertraits/associated types. Adding them would require a trait solver (super-trait traversal), associated-type projection in bounds, and coherence changes across the checker, HIR, and all three backends — a large, unrequested feature. If the roadmap later confirms them, they can be added as `TraitSig.supertraits` + `TraitSig.associated_types` with a solver in `zz_infer`.

**Cost if wrong:** User traits remain single-level; programs needing supertrait bounds must restate bounds explicitly (e.g. `<T: Draw, T: Render>` instead of `<T: Render>` where `Render: Draw`).

---

## Decision: Phase 6 — Union is diagnostic-only, never inferred (Option 2 now + Option 3 for messages)

**Status:** Decided & implemented in this phase.

**Decision:** The checker stops synthesizing inferred `Type::Union` values. `merge_types` (used for array, dict, and list-comprehension element types) now errors when element types disagree — heterogeneous literals are rejected with a diagnostic and a safe fixit ("make all elements the same type" or "annotate as `[T]` and convert the outlier"), and the binding is `Type::Error` rather than `Array(Union(...))`. User-written `T | U` annotations keep producing `Type::Union` via `ast_to_type_inner`, so annotation positions (`v: [int | str] = ...`, function params/returns, struct fields) are unchanged. `Union` therefore survives only as (a) a user annotation and (b) a diagnostic/message artefact; it is never stored in `span_types`/`bindings` as an inferred type. The IR/codegen already support `IrType::Union` for user annotations, so nothing downstream is removed.

**Rationale:** Three options were considered. Option 1 (real structural union with narrowing via `is`/match) is a language feature requiring tag erasure and runtime work across the VM, native, and C backends — not a checker fix. The current hybrid (unify silently narrows unions on assignment, but call sites and struct literals post-hoc rescan) is the worst of both worlds: it accepts programs that trap at run time (probe 2) and rejects valid ones via eager arm unification (probe 9). Option 2 removes the whole bug family at lowest cost; Option 3 keeps `Union` useful in error messages (e.g. "found `int | str`") without storing it. Option 2 now + Option 3 for messages is chosen.

**Files:** `crates/zz_infer/src/lib.rs` (`merge_types`), `docs/checker/decisions.md` (this section), `crates/zz_checker/tests/type_check_tests.rs` (new + regression tests).

**Cost if wrong:** Heterogeneous literals that today silently infer `int | str` become errors. Existing ZZ programs relying on that convenience must add an annotation or convert elements. That is the intended break — it closes the soundness hole where a `str` could occupy an `int` field via an inferred union.
