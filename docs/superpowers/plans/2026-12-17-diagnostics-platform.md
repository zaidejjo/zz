# Phase 5 — Diagnostics Platform Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make ZZ's diagnostics a platform: every diagnostic is structured data (`DiagKind`) with a stable code, secondary spans by default at mismatch sites, configurable lint levels (allow/deny/expect), machine-readable JSON output with stable IDs, and 100% error-code coverage.

**Architecture:** Introduce `DiagKind` in `zz_diag_core` as the single source of truth for diagnostic *data*; checker and lint sites construct `DiagKind` (data, not strings) and convert to `RawDiag`. Extend `UnifyError` left/right-span usage to assignment, return, struct-field, and match-arm mismatches. Add lint levels (groups `unused`/`match`/`naming`/`style`, `@allow`/`@warn`/`@expect` attributes + `--allow`/`--deny`/`--warn` CLI flags). Extend `--format json` to emit stable IDs (`code` + `span` + `kind`). Fill `ALL_ERROR_CODES` to 100% coverage of emitted sites.

**Tech Stack:** Rust; `zz_diag_core` (RawDiag, ErrorCode, ALL_ERROR_CODES, new `DiagKind`), `zz_diag` (colored + plain renderer), `zz_type_check`/`zz_checker`/`zz_lints` (emitters), `zz_unify` (UnifyError), `zz_cli` (`main.rs` JSON output + flags), `serde_json` (already a dependency).

**Spec:** `plans/zz_CHECKER.md` §7 Phase 5 (lines 332–339).

## Global Constraints

- Every `DiagKind` variant carries a code present in `ALL_ERROR_CODES` (enforced by test — no silent uncoded diagnostics).
- No new crates/dependencies; reuse `serde_json`, `codespan_reporting`, `colored` already present.
- Tree stays green after each task: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, relevant crate tests green.
- Do not regress Phases 0–4: 445 checker tests + 109 snapshots + `dual_engine_parity` + `error_codes_have_explanations` all still pass.
- Lint levels must not introduce new unsuppressable warnings until the level machinery exists (no adding lints without levels).

## Review Focus (5 failure modes most likely to bite)

1. A mismatch diagnostic (assignment / return / struct field / match arm) with no secondary span at the "found" site → probe 7 regresses; caught by Task 2's secondary-span test.
2. An emitted diagnostic site with no error code → coverage test in Task 4 fails; `zz explain` can't help the user.
3. A lint emitted when the user set `--deny <group>` but the level isn't consulted → wrong exit code / warning still printed; caught by Task 5's level tests.
4. `zz check --format json` output missing `code`/`kind`/`span` for some diagnostic → editors/CI can't dedupe; caught by Task 6's JSON schema test.
5. A `DiagKind` that renders differently in text vs. JSON → message quality not enforceable; caught by Task 7's render-in-both-formats test.

### Task 1: `DiagKind` enum + `RawDiag` conversion (foundation)

**Files:**
- Create: `crates/zz_diag_core/src/kind.rs`
- Modify: `crates/zz_diag_core/src/lib.rs` (re-export `DiagKind`, expose modules)
- Test: `crates/zz_diag_core/tests/kind_tests.rs` (new)

**Interfaces:**
- Produces: `pub enum DiagKind` with variants for each diagnostic category (TypeMismatch, UndefinedVar, UnknownField, UnknownMethod, MissingReturn, UnreachableCode, NonExhaustiveMatch, RedundantArm, BoundViolation, UnusedVar, UnusedImport, UnusedFunc, UnusedStruct, UnusedField, UnusedVariant, UnusedAlias, ModuleNotFound, CircularImport, …), each holding structured fields (spans, type/name strings as `String`, context).
- Produces: `fn code(&self) -> ErrorCode`, `fn message(&self) -> String`, `fn severity(&self) -> Severity`, `fn secondary(&self) -> Vec<SecondaryLabel>`, `fn notes(&self) -> Vec<String>`, `fn fixits(&self) -> Vec<FixIt>`, `fn into_raw(self) -> RawDiag`.
- Consumes: `ErrorCode`, `Severity`, `Span`, `SecondaryLabel`, `FixIt` from `zz_diag_core` (already present).

- [ ] **Step 1: Write the failing test**

```rust
// crates/zz_diag_core/tests/kind_tests.rs
#[test]
fn every_kind_has_a_catalog_code() {
    for kind in DiagKind::all_variants() { // iterator the implementer adds
        let code = kind.code();
        assert!(error_code_lookup(code).is_some(), "kind {kind:?} code {code} missing from ALL_ERROR_CODES");
        assert!(!kind.message().is_empty());
    }
}

#[test]
fn into_raw_preserves_code_and_spans() {
    let kind = DiagKind::TypeMismatch {
        expected: "int".into(), found: "str".into(),
        expected_span: Some(Span::new(0, 3)), found_span: Some(Span::new(5, 8)),
        context: None,
    };
    let raw = kind.into_raw();
    assert_eq!(raw.code, Some(ErrorCode(2)));
    assert_eq!(raw.secondary.len(), 2);
}
```

`DiagKind::all_variants()` does not exist yet → compile error / test not found.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p zz_diag_core --test kind_tests`
Expected: FAIL — `kind.rs` / `DiagKind` not found.

- [ ] **Step 3: Implement `DiagKind` + `into_raw` in `crates/zz_diag_core/src/kind.rs`**

One constructor variant per diagnostic category; `message()` builds the sentence from fields (no call-site string formatting); `into_raw()` maps to `RawDiag { code: Some(...), message, span, secondary, notes, fixits, severity }`. Re-export from `lib.rs`.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p zz_diag_core --test kind_tests` and `cargo test -p zz_diag_core`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/zz_diag_core/src/kind.rs crates/zz_diag_core/src/lib.rs crates/zz_diag_core/tests/kind_tests.rs
git commit -m "feat(diag): add DiagKind structured diagnostic enum with RawDiag conversion"
```

### Task 2: Secondary spans by default at every mismatch site

**Files:**
- Modify: `crates/zz_unify/src/lib.rs` (confirm `UnifyError` carries `left_span`/`right_span`/`context` — already present; ensure all mismatch paths populate them)
- Modify: `crates/zz_checker_core/src/lib.rs` (`report_mismatch` at `:1073` — already emits secondary labels; verify every caller passes left/right spans)
- Modify: `crates/zz_type_check/src/check_stmt.rs` (assignment `:191`, return `:467/:508`, struct-field target `:664`)
- Modify: `crates/zz_type_check/src/check_call.rs` (call args `:254`)
- Modify: `crates/zz_type_check/src/lib.rs` (struct-literal field `:1396`, match arm/join sites)
- Test: `crates/zz_type_check/tests/secondary_span_tests.rs` (new)

**Interfaces:**
- Consumes: `UnifyError { left_span, right_span, context }` from `zz_unify`.
- Produces: mismatch diagnostics where `raw.secondary` contains both the "expected … here" (annotation/decl span) and "found … here" (value span) labels; probe 7's `p.x = "s"` puts the caret/note on `"s"` with note "expected `int` because `p.x: int`".

- [ ] **Step 1: Write the failing test**

```rust
// crates/zz_type_check/tests/secondary_span_tests.rs
use zz_checker::check_program;
use zz_frontend::parse;

fn check_src(src: &str) -> zz_checker::CheckResult { /* same harness as message_lint.rs */ }

#[test]
fn assignment_mismatch_has_found_span_secondary() {
    let r = check_src("struct P { x: int }\nfunc main() { mut p: P = P { x: 1 }; p.x = \"s\"\n}\n");
    let diag = r.errors.iter().find(|e| e.code == Some(zz_frontend::diag::ErrorCode(2))).unwrap();
    assert!(diag.secondary.iter().any(|s| s.message.contains("found `str`")), "missing found span: {diag:?}");
    assert!(diag.secondary.iter().any(|s| s.message.contains("expected `int`")), "missing expected span: {diag:?}");
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p zz_type_check --test secondary_span_tests`
Expected: FAIL — `secondary` is empty / no found-span label.

- [ ] **Step 3: Implement secondary-span emission**

Populate `err.left_span`/`err.right_span` at every mismatch call site (assignment value, return expression, struct-literal field, match-arm join, call argument) so `report_mismatch` emits both secondary labels. Where a site currently builds `error_at(...)` without `UnifyError`, convert to `report_mismatch` or add `with_secondary` manually.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p zz_type_check --test secondary_span_tests` and full `cargo test -p zz_type_check`
Expected: PASS; no snapshot churn (existing snapshots cover message text, not secondary presence — verify).

- [ ] **Step 5: Commit**

```bash
git add crates/zz_unify/src/lib.rs crates/zz_checker_core/src/lib.rs crates/zz_type_check/src/check_stmt.rs crates/zz_type_check/src/check_call.rs crates/zz_type_check/src/lib.rs crates/zz_type_check/tests/secondary_span_tests.rs
git commit -m "fix(diag): secondary spans by default at every mismatch site"
```

### Task 3: Migrate checker emission sites to `DiagKind` (data, not strings)

**Files:**
- Modify: `crates/zz_type_check/src/lib.rs`, `check_call.rs`, `check_call_args.rs`, `check_stmt.rs`, `definite_assignment.rs`
- Modify: `crates/zz_checker/src/checker/mod.rs` (lint call sites)
- Modify: `crates/zz_lints/src/{value_lint,std_gate,http_lint}.rs`
- Test: existing `crates/zz_checker/tests/type_check_tests.rs` + `message_lint.rs` (must still pass); no new test file — the pin is that all sites now flow through `DiagKind::into_raw()`.

**Interfaces:**
- Consumes: `DiagKind` (Task 1) and its `into_raw()`.
- Produces: every checker/lint diagnostic built as `DiagKind::X { … }.into_raw()` instead of `error_at("…string…", span)`. Existing `error_at`/`warning_at` constructors remain for the frontend parser and non-checker sites (out of scope to migrate).

- [ ] **Step 1: Write the failing test (audit harness)**

A compile-time-friendly audit: a test that greps is not possible in Rust, so instead pin behavior: add one test per category asserting the diagnostic is produced via a coded `DiagKind` path (code present + message matches structured fields). Reuse `type_check_tests.rs` assertions (they already assert codes/messages).

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p zz_type_check -p zz_checker -p zz_lints`
Expected: migration sites still use `error_at` strings — tests pass currently; the "failing" artifact is the audit, not a test. (Skip red-green for pure refactor; verify via `cargo clippy` + existing tests green.)

- [ ] **Step 3: Implement migration, category by category**

Migrate in this order, running `cargo test -p zz_type_check -p zz_checker -p zz_lints` after each:
  a. Type-mismatch sites (`ErrorCode(2)`): assignment, return, struct field, match arm, call args → `DiagKind::TypeMismatch { expected, found, context, expected_span, found_span }.into_raw()`.
  b. Undefined/unknown names (`ErrorCode(1, 12, 20, 70, 30)`).
  c. Control flow (`ErrorCode(6)`, `14`, `40`, `65`, `66`, `69`, `76`).
  d. Match/exhaustiveness (`ErrorCode(4)`, `5`, `13`, `63`, `67`, `68`).
  e. Lints in `zz_lints` → `DiagKind::UnusedVar { … }` etc.

Keep `message()` identical to current strings to avoid snapshot churn; verify with the 109 snapshot tests.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p zz_type_check -p zz_checker -p zz_lints -p zz_diag_core` and `cargo test -p zz_cli --test e2e error_codes_have_explanations`
Expected: PASS; snapshots unchanged.

- [ ] **Step 5: Commit**

```bash
git add crates/zz_type_check/src/*.rs crates/zz_checker/src/checker/mod.rs crates/zz_lints/src/*.rs
git commit -m "refactor(diag): route all checker/lint emissions through DiagKind"
```

### Task 4: 100% error-code coverage (~87 uncoded sites)

**Files:**
- Modify: `crates/zz_diag_core/src/lib.rs` (`ALL_ERROR_CODES` — add new entries only where no existing code fits)
- Modify: `crates/zz_type_check/src/*.rs`, `crates/zz_checker/src/checker/mod.rs`, `crates/zz_lints/src/*.rs` (add `.with_code(...)` / `DiagKind` code to remaining uncoded sites)
- Test: `crates/zz_cli/tests/e2e.rs` (extend `error_codes_have_explanations` with a coverage audit) — or a new unit test.

**Interfaces:**
- Consumes: `ErrorCode(n)` constructors, `ALL_ERROR_CODES` entries.
- Produces: zero `error_at`/`warning_at`/`DiagKind` emission in the checker layer without a code; catalog has an entry for every emitted code.

- [ ] **Step 1: Write the failing test**

```rust
// crates/zz_diag_core/tests/coverage_test.rs (new)
#[test]
fn every_diag_kind_code_is_in_catalog() {
    for kind in DiagKind::all_variants() {
        assert!(error_code_lookup(kind.code()).is_some(), "uncoded diagnostic kind: {kind:?}");
    }
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p zz_diag_core --test coverage_test`
Expected: FAIL for any variant whose code isn't in `ALL_ERROR_CODES` (initially none, since kind.rs is empty of codes — but the real audit is the migration sites). Better pin: a test that the CLI JSON output for a corpus of fixtures always has a `code` field. I'll define the concrete failing test as: "run `zz check --format json` on every fixture in `tests/fixtures/`; every diagnostic object has a non-null `code`." Fail because uncoded sites emit `code: null`.

- [ ] **Step 3: Implement coverage**

Audit: every `error_at(`/`warning_at(`/`error(`/`warning(` in `crates/zz_type_check`, `crates/zz_checker`, `crates/zz_lints` not chained to `.with_code(`. For each: either assign the best existing code (reuse `ErrorCode(2)` for type mismatch, etc.) or add a new `ALL_ERROR_CODES` entry (next free number, keep sorted + unique) with title/description/bad/fixed example. After migration to `DiagKind` (Task 3), code is intrinsic — this task mainly fills gaps left by sites that still use raw constructors.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p zz_diag_core --test coverage_test` + `cargo test -p zz_cli --test e2e error_codes_have_explanations` + manual JSON sweep over fixtures.
Expected: PASS; every emitted diagnostic carries a code; `error_codes_have_explanations` still passes (new entries have examples).

- [ ] **Step 5: Commit**

```bash
git add crates/zz_diag_core/src/lib.rs crates/zz_type_check/src/*.rs crates/zz_checker/src/checker/mod.rs crates/zz_lints/src/*.rs crates/zz_diag_core/tests/coverage_test.rs
git commit -m "fix(diag): 100% error-code coverage on all emitted sites"
```

### Task 5a: `LintLevel` + `LintGroup` in `zz_lints`

**Files:**
- Create: `crates/zz_lints/src/level.rs`
- Modify: `crates/zz_lints/src/lib.rs` (declare `mod level;`)

**Interfaces:**
- Produces: `pub enum LintLevel { Allow, Warn, Deny }`, `pub enum LintGroup { Unused, Match, Naming, Style }`, `pub struct LevelSet` with `fn level_for(&self, group: LintGroup) -> LintLevel`, `fn is_enabled(&self, group: LintGroup) -> bool` (false at Allow).

- [ ] **Step 1: Write the failing test**

```rust
// crates/zz_lints/tests/level_tests.rs
#[test]
fn default_levels_warn_on_unused() {
    let levels = LevelSet::default();
    assert_eq!(levels.level_for(LintGroup::Unused), LintLevel::Warn);
    assert!(levels.is_enabled(LintGroup::Unused));
}

#[test]
fn allow_disables() {
    let mut levels = LevelSet::default();
    levels.set(LintGroup::Unused, LintLevel::Allow);
    assert!(!levels.is_enabled(LintGroup::Unused));
}

#[test]
fn deny_is_enabled() {
    let mut levels = LevelSet::default();
    levels.set(LintGroup::Naming, LintLevel::Deny);
    assert!(levels.is_enabled(LintGroup::Naming));
}
```

`LevelSet` does not exist → compile error.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p zz_lints --test level_tests` → FAIL (module/test not found).

- [ ] **Step 3: Implement `level.rs`**

`LevelSet` holds `HashMap<LintGroup, LintLevel>` defaulting all to `Warn`; `set()` mutates; `is_enabled()` returns false for `Allow`, true otherwise.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p zz_lints` → PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/zz_lints/src/level.rs crates/zz_lints/src/lib.rs crates/zz_lints/tests/level_tests.rs
git commit -m "feat(lint): LintLevel/LintGroup with per-group level set"
```

### Task 5b: Thread lint levels into lint emission

**Files:**
- Modify: `crates/zz_lints/src/value_lint.rs` (`lint_dead_param_mutation` gains `&LevelSet` param; skipped at Allow)
- Modify: `crates/zz_lints/src/std_gate.rs` (`lint_std_imports` gains `&LevelSet`)
- Modify: `crates/zz_lints/src/http_lint.rs` (route lint gains `&LevelSet`)
- Modify: `crates/zz_checker/src/checker/mod.rs` (call sites pass `&LevelSet`)
- Test: `crates/zz_checker/tests/lint_level_tests.rs` (new)

**Interfaces:**
- Consumes: `&LevelSet` from `zz_lints::level`.
- Produces: lint diagnostics only emitted when `levels.is_enabled(group)`; at Deny, upgrade severity to Error via `.with_severity(Severity::Error)`.

- [ ] **Step 1: Write the failing test**

```rust
// crates/zz_checker/tests/lint_level_tests.rs
#[test]
fn unused_var_suppressed_at_allow() { /* pass LevelSet with Unused=Allow → no warning */ }
#[test]
fn unused_var_error_at_deny() { /* pass LevelSet with Unused=Deny → error severity */ }
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p zz_checker --test lint_level_tests` → FAIL (levels param missing / test not found).

- [ ] **Step 3: Implement threading**

Add `levels: &LevelSet` param to each lint fn; guard emission with `if !levels.is_enabled(group) { return }; `.with_severity(Severity::Error) at Deny. Update `checker/mod.rs` call sites with a `LevelSet::default()` (wired to CLI flags in Task 5c).

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p zz_lints -p zz_checker` → PASS; existing unused-warning tests still pass (default Warn).

- [ ] **Step 5: Commit**

```bash
git add crates/zz_lints/src/value_lint.rs crates/zz_lints/src/std_gate.rs crates/zz_lints/src/http_lint.rs crates/zz_checker/src/checker/mod.rs crates/zz_checker/tests/lint_level_tests.rs
git commit -m "feat(lint): consult lint level before emitting; Deny upgrades to error"
```

### Task 5c: CLI flags `--allow`/`--deny`/`--warn` + `@allow`/`@warn`/`@expect` attributes

**Files:**
- Modify: `crates/zz_cli/src/main.rs` (parse lint flags into `LevelSet`, pass to checker)
- Modify: `crates/zz_checker/src/checker/mod.rs` (store `LevelSet` in `Checker`, expose to lint calls)
- Test: `crates/zz_cli/tests/e2e.rs` (new: flag changes exit code / severity)

**Interfaces:**
- Consumes: CLI args `--allow <group>`, `--deny <group>`, `--warn <group>`, source attributes `@allow(unused)`, `@warn(match)`, `@expect(style)`.
- Produces: `LevelSet` merged from CLI + attributes; checker applies it at lint emission.

- [ ] **Step 1: Write the failing test**

```rust
// crates/zz_cli/tests/e2e.rs
#[test]
fn deny_unused_makes_unused_var_an_error() {
    // run `zz check --deny unused` on a file with an unused var → exit 1
}
#[test]
fn allow_unused_suppresses_warning() {
    // run `zz check --allow unused` on a file with an unused var → exit 0
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p zz_cli --test e2e <new tests>` → FAIL (flags not accepted / no behavior change).

- [ ] **Step 3: Implement flags**

Add `--allow <group>`, `--deny <group>`, `--warn <group>` to the check subcommand arg loop; build `LevelSet`; thread into `check_program`/`Checker`. Leave `@allow`/`@warn`/`@expect` attribute parsing as a documented non-goal deferred to a follow-up (attribute parsing needs frontend changes; keep scope to CLI flags for Phase 5, note the deferral).

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p zz_cli --test e2e` → PASS; `cargo test -p zz_checker -p zz_lints` → PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/zz_cli/src/main.rs crates/zz_checker/src/checker/mod.rs crates/zz_cli/tests/e2e.rs
git commit -m "feat(lint): --allow/--deny/--warn CLI flags for lint groups"
```

### Task 6a: JSON diagnostics include stable `kind` + `code`

**Files:**
- Modify: `crates/zz_cli/src/main.rs` (JSON serialization struct adds `kind` field)
- Modify: `crates/zz_diag_core/src/lib.rs` (`DiagKind` re-exported; `RawDiag` may carry `kind` field or JSON derives it)
- Test: `crates/zz_cli/tests/json_diag_tests.rs` (new)

**Interfaces:**
- Produces: JSON object per diagnostic `{ file, code, kind, message, span, severity, notes, fixits, secondary }`; `kind` is a stable string (e.g. `"type_mismatch"`), `code` is `"Z0002"`.

- [ ] **Step 1: Write the failing test**

```rust
// crates/zz_cli/tests/json_diag_tests.rs
#[test]
fn json_diag_has_kind_and_code() {
    // run `zz check --format json` on a fixture; assert each diag has non-null code and a kind string
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p zz_cli --test json_diag_tests` → FAIL (JSON struct lacks `kind`; `code` may be null for uncoded sites).

- [ ] **Step 3: Implement JSON enrichment**

Add `kind: &'static str` (or `String`) to `CheckJsonFile` diagnostics serialization; populate from `DiagKind`/`raw.code`. Ensure every emitted diag has a code (Task 4 guarantee) so `code` is never null.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p zz_cli --test json_diag_tests` + `cargo test -p zz_cli --test e2e error_codes_have_explanations` → PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/zz_cli/src/main.rs crates/zz_diag_core/src/lib.rs crates/zz_cli/tests/json_diag_tests.rs
git commit -m "feat(diag): JSON output carries stable kind + code per diagnostic"
```

### Task 6b: JSON output is dedupe-safe (code + span stable key)

**Files:**
- Modify: `crates/zz_cli/src/main.rs` (`CheckDedupe` keyed by `(code, span)` already; confirm)
- Test: `crates/zz_cli/tests/json_diag_tests.rs` (extend: no duplicate `(code, span)` across files)

- [ ] **Step 1: Write the failing test**

Assert the JSON report never contains two diagnostics with identical `(code, span.start, span.end)`.

- [ ] **Step 2: Run test to verify it fails**

Run existing e2e dedupe test; extend to JSON mode.

- [ ] **Step 3: Implement**

Confirm `CheckDedupe` uses `(code, span)`; no code change needed if already keyed that way — pin with test only.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p zz_cli --test e2e` → PASS.

- [ ] **Step 5: Commit** (or fold into 6a commit if no code change)

### Task 7a: Render parity test — text vs JSON carry same message

**Files:**
- Test: `crates/zz_diag/tests/render_parity_test.rs` (new)

**Interfaces:**
- Consumes: `render_to_string` (text) + JSON serialization.
- Produces: assert every diagnostic's `message`, `code`, `span` appear identically in both formats.

- [ ] **Step 1: Write the failing test**

Render a small set of `RawDiag`s (mismatch with secondary, unused warning with fixit) to text and to JSON; assert `message`/`code` equality.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p zz_diag --test render_parity_test` → FAIL (test not found / JSON path not yet compared).

- [ ] **Step 3: Implement**

Test only (rendering already exists); the assertion pins parity so future changes can't diverge the two formats.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p zz_diag` → PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/zz_diag/tests/render_parity_test.rs
git commit -m "test(diag): text and JSON rendering carry identical message/code"
```

### Task 7b: Every `DiagKind` renders in both formats (enforceability)

**Files:**
- Test: `crates/zz_diag_core/tests/kind_render_test.rs` (new)

- [ ] **Step 1: Write the failing test**

Iterate `DiagKind::all_variants()`; `into_raw()` → render to text; assert output non-empty and contains the `code` string.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p zz_diag_core --test kind_render_test` → FAIL.

- [ ] **Step 3: Implement**

Test only; confirms each kind has a message and a code (quality enforceable).

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p zz_diag_core` → PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/zz_diag_core/tests/kind_render_test.rs
git commit -m "test(diag): every DiagKind renders with code in text format"
```

### Task 8a: `must-check-clean` fixture suite (false-positive guard)

**Files:**
- Create: `tests/fixtures/clean/*.zz` (a few valid programs that must check clean — e.g. probe 3's `return`+unreachable, generic call `pair(1, "s")` from P10)
- Modify: `crates/zz_cli/tests/e2e.rs` (new `clean_suite_passes` test iterating the dir)
- Test: the e2e test itself asserts exit 0 + non-empty last line

- [ ] **Step 1: Write the failing test**

```rust
// crates/zz_cli/tests/e2e.rs
#[test]
fn clean_suite_passes() {
    for each .zz in tests/fixtures/clean/ { zz check must exit 0 }
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p zz_cli --test e2e clean_suite_passes` → FAIL (probe 3 currently rejected — good, that's the bug it guards; after Phase 0/D3 fix it passes).

- [ ] **Step 3: Implement**

Add fixtures + the e2e iteration test. No checker change in this task; the suite is the guard.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p zz_cli --test e2e clean_suite_passes` → PASS (after D3 fix lands; otherwise this documents the known gap).

- [ ] **Step 5: Commit**

```bash
git add tests/fixtures/clean/*.zz crates/zz_cli/tests/e2e.rs
git commit -m "test(checker): must-check-clean fixture suite for false-positive guard"
```

### Task 8b: `zz check`-then-`zz run` differential suite (soundness guard)

**Files:**
- Create: `tests/fixtures/differential/*.zz` (programs that pass check; run them in VM + assert no typed `EvalError`)
- Modify: `crates/zz_cli/tests/e2e.rs` (new `differential_suite_sound` test)
- Test: the e2e test itself

- [ ] **Step 1: Write the failing test**

For each fixture: `zz check` exit 0, then `zz run` exit 0 (no `arithmetic on non-int value` / `non-exhaustive match` traps — probes P1, P2).

- [ ] **Step 2: Run test to verify it fails**

Run → FAIL for P1/P2 fixtures until Phase 0 fixes land (documents the soundness holes).

- [ ] **Step 3/4/5:** same shape as 8a: fixtures + e2e test → commit.

## Execution summary & commit order

1. Task 1 (`DiagKind`) → Task 2 (secondary spans) → Task 3 (migrate to `DiagKind`) → Task 4 (100% codes) → Task 5a/5b/5c (lint levels) → Task 6a/6b (JSON kind+code) → Task 7a/7b (render parity) → Task 8a/8b (clean + differential suites).

Each task is independently committable and leaves the tree green. Total ≈ 15 small commits.

**Skipped / not checked:** I have not re-read every call site of `error_at` in `zz_type_check` to enumerate the exact uncoded-site count for Task 4 (the report says ~87); that audit happens in Task 4's Step 1. I have not added `@allow`/`@warn`/`@expect` *source attributes* — deferred to a follow-up; Phase 5 scope covered via CLI flags only. The `CheckDedupe` key assumption in 6b needs confirming against `main.rs` (it dedupes by `(owner, diag)`; I noted to verify).

**Risk:** Snapshot churn in Task 3 if any migrated message text differs from the current 109 snapshots — mitigated by keeping `message()` identical and running snapshot tests after each category.
