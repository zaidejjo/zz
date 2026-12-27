# Stdlib Cleanup Phase 1-2 Execution Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Execute two-phase stdlib cleanup: (1) remove duplicate `std.bytes.len` and fix `std.colors` double registration; (2) overhaul `std.time` with `struct DateTime`, standardized naming, and new time functions.

**Architecture:** Phase 1 is low-effort, self-contained signature/metadata removal. Phase 2 is a structural overhaul of `std.time` replacing dict-based dates with a `struct DateTime`, standardizing `now_*` names, removing redundant sleep functions, making internal helpers private, and adding missing time functions. Each phase produces working, testable software independently.

**Tech Stack:** Rust (ZZ compiler crates: `zz_stdlib_meta`, `zz_checker_core`, `zz_stdlib`), pure-Zz stdlib sources under `crates/zz_stdlib/zz/`, git worktrees, `cargo test`, `cargo clippy`, `cargo fmt`.

**Spec:** This plan document; source of truth for signatures is `crates/zz_stdlib_meta/src/table.rs`, for metadata `crates/zz_checker_core/src/meta.rs`, for inventory `crates/zz_stdlib_meta/src/inventory.rs`, for pure-Zz bodies `crates/zz_stdlib/zz/`.

---

## Global Constraints

- Branch every phase off `dev` (`git checkout -b <phase-branch> dev` from a clean `dev`).
- Each phase is its own PR; open PR to `dev`, review, then `gh pr merge --auto --merge`.
- Never commit directly to `dev` or `main`.
- `cargo fmt` must pass; zero `cargo clippy --all-targets -- -D warnings`.
- Relevant tests must be green locally before opening a PR.
- The `inventory_covers_every_signature` test must pass (every signature has a tier).
- The `cruntime_tier_matches_baseline` test must pass (CRRuntime tier names match the committed baseline).
- Deprecation fix-its use the existing `replaced_by` field in `StdMeta` (`crates/zz_checker_core/src/meta.rs`).
- Builtin `len` already covers `Bytes` (verified in `value_len`, `crates/zz_runtime/src/vm/runtime.rs`). Builtin `len` does NOT cover `Json` — keep `std.json.len`.
- `std.sqlz` and `std.http` are NOT touched (user directive).
- Pure-Zz entries are cheap to keep; CRRuntime entries are expensive (Rust + C twins).

---

## Review Focus

| Input / condition | Expected behavior | Owning task |
|---|---|---|
| User calls `std.bytes.len(b)` after removal | Checker error with "deprecated; use `len` instead" note + safe fix-it to `len(b)` | Phase 1, Task 1 |
| User calls `colors.red("hi")` (bare spelling) after fix | Checker error; `std.colors.red("hi")` works | Phase 1, Task 2 |
| User calls `std.colors.red("hi")` after fix | Compiles clean (still works) | Phase 1, Task 2 |
| `time.millis(500)` still works after Phase 2 | Returns int microseconds | Phase 2, Task 3 |
| `time.sleep_ms(500)` after Phase 2 | Checker error; `time.sleep(time.millis(500))` works | Phase 2, Task 4 |
| `time.pad2(5)` after Phase 2 | Not resolvable from public std (private) | Phase 2, Task 6 |
| `time.days_from_civil(...)` after Phase 2 | Not resolvable from public std (internal) | Phase 2, Task 7 |
| `time.now_utc()` after Phase 2 | Returns `DateTime` struct | Phase 2, Task 7 |
| `d.to_map()` on DateTime after Phase 2 | Returns `{str: int}` dict | Phase 2, Task 8 |
| `d.format_rfc3339()` method after Phase 2 | Returns formatted string (if compiler supports struct methods) | Phase 2, Task 9 |
| `inventory_covers_every_signature` | Passes — no signature missing a tier | Every phase, final task |
| `cruntime_tier_matches_baseline` | Passes — CRRuntime tier unchanged | Every phase, final task |

---

## File Structure

| File | Responsibility |
|---|---|
| `crates/zz_stdlib_meta/src/table.rs` | Single source of truth for all stdlib signatures — Phase 1 removes `std.bytes.len` + bare `colors.*`; Phase 2 rewrites all `std.time.*` signatures |
| `crates/zz_checker_core/src/meta.rs` | Stdlib metadata (descriptions, `replaced_by` successors) — Phase 1 adds `replaced_by` for `std.bytes.len`; Phase 2 updates time metadata |
| `crates/zz_stdlib_meta/src/inventory.rs` | Tier inventory — Phase 1 removes `std.bytes.len` + bare `colors.*` from PURE_ZZ; Phase 2 updates time entries |
| `crates/zz_stdlib_meta/src/lib.rs` | CRRuntime baseline — Phase 1 removes `std.bytes.len` from baseline; Phase 2 updates time entries |
| `crates/zz_stdlib/zz/bytes/mod.zz` | Pure-Zz bytes helpers — Phase 1 removes `bytes.len` implementation |
| `crates/zz_stdlib/zz/colors/mod.zz` | Pure-Zz ANSI colors — Phase 1: no .zz change (only registry cleanup); all functions already Pure-Zz |
| `crates/zz_stdlib/zz/time/mod.zz` | Pure-Zz time helpers — Phase 2: major rewrite with `struct DateTime`, new functions, removed functions |
| `crates/zz_stdlib/src/natives/mod.rs` | VM native registry — Phase 1 removes `std.bytes.len` native entry; Phase 2 removes `sleep_ms`/`sleep_micros` native entries |
| `crates/zz_stdlib/src/natives/time/mod.rs` | VM time natives — Phase 2: remove `sleep_ms`/`sleep_micros` implementations |
| Tests: `tests/fixtures/stdlib/bytes_len_test.zz`, `tests/fixtures/stdlib/colors_dedup_test.zz`, `tests/fixtures/stdlib/time_datetime_test.zz` | New fixtures for each phase |

---

## Phase 1 — Quick stdlib cleanup (PR #1)

**Branch:** `phase1/stdlib-quick-cleanup`
**Worktree:** `/home/zaid/Projects/zz-stdlib-phase1`
**Subagent:** 1

### Task 1.1: Remove `std.bytes.len`; add deprecation to builtin `len`

**Files:**
- Modify: `crates/zz_stdlib_meta/src/table.rs` — remove `std.bytes.len` signature insert
- Modify: `crates/zz_checker_core/src/meta.rs` — add `replaced_by: Some("len")` for `std.bytes.len`
- Modify: `crates/zz_stdlib_meta/src/inventory.rs` — remove `std.bytes.len` from PURE_ZZ list
- Modify: `crates/zz_stdlib_meta/src/lib.rs` — remove `std.bytes.len` from CRRuntime baseline
- Modify: `crates/zz_stdlib/src/natives/mod.rs` — remove `std.bytes.len` registry entry; update count assertion
- Modify: `crates/zz_stdlib/zz/bytes/mod.zz` — remove `bytes.len` implementation if present

**Interfaces:**
- Consumes: builtin `len` (covers `Bytes` via `value_len` in VM fast path)
- Produces: deprecation diagnostic `"{name}" is deprecated; use \`len\` instead"` with safe fix-it

- [ ] **Step 1: Write the failing test**

`.zz` file calling `std.bytes.len(b)`; expect deprecation diagnostic + fix-it to `len(b)`.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p zz_checker_core`
Expected: FAIL — checker currently accepts `std.bytes.len` without deprecation

- [ ] **Step 3: Implement removal + deprecation**

Remove signature from table.rs, add `replaced_by: Some("len")` in meta.rs, remove from inventory, remove from CRRuntime baseline, remove native registry entry.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p zz_checker_core`
Expected: `std.bytes.len(...)` produces deprecation note with fix-it; `len(...)` on bytes compiles clean.

- [ ] **Step 5: Run `cargo fmt` + `cargo clippy`**

Run: `cargo fmt --check` and `cargo clippy --all-targets -- -D warnings`
Expected: zero warnings

- [ ] **Step 6: Commit**

```bash
git add crates/zz_stdlib_meta/src/table.rs crates/zz_checker_core/src/meta.rs crates/zz_stdlib_meta/src/inventory.rs crates/zz_stdlib_meta/src/lib.rs crates/zz_stdlib/src/natives/mod.rs crates/zz_stdlib/zz/bytes/mod.zz
git commit -m "refactor(stdlib): remove std.bytes.len, deprecate to builtin len"
```

### Task 1.2: Fix `std.colors` double registration — remove bare `colors.*` spellings

**Files:**
- Modify: `crates/zz_stdlib_meta/src/table.rs` — keep only `std.colors.*` registrations; bare `colors.*` spellings resolve via module namespace fallback
- Modify: `crates/zz_stdlib_meta/src/inventory.rs` — remove bare `colors.*` entries from PURE_ZZ list (keep `std.colors.*`)
- Modify: `crates/zz_checker_core/src/meta.rs` — remove metadata for bare `colors.*` entries if present

**Interfaces:**
- Consumes: `std.colors.X` canonical spellings
- Produces: bare `colors.X` no longer separately registered; resolves through `import std.colors` module namespace

- [ ] **Step 1: Write the failing test**

`.zz` file calling `colors.red("hi")` without `import std.colors`; expect "unknown function" error. With `import std.colors`, `colors.red("hi")` should still work via namespace fallback.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p zz_checker_core`
Expected: FAIL — bare `colors.*` currently separately registered

- [ ] **Step 3: Implement**

Remove bare `colors.*` entries from inventory.rs PURE_ZZ list. Verify table.rs only registers `std.colors.*`. Remove bare `colors.*` metadata from meta.rs if present.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p zz_checker_core`
Expected: bare `colors.X` rejected without import; `std.colors.X` works; `import std.colors` + `colors.X` works via namespace fallback.

- [ ] **Step 5: Run `cargo fmt` + `cargo clippy`**

Run: `cargo fmt --check` and `cargo clippy --all-targets -- -D warnings`
Expected: zero warnings

- [ ] **Step 6: Commit**

```bash
git add crates/zz_stdlib_meta/src/table.rs crates/zz_stdlib_meta/src/inventory.rs crates/zz_checker_core/src/meta.rs
git commit -m "refactor(stdlib): remove bare colors.* duplicate registration"
```

### Task 1.3: Verify phase-1 tests + full test suite

**Files:**
- Test: `tests/fixtures/stdlib/bytes_len_test.zz` — `len` on bytes works; `std.bytes.len` deprecated
- Test: `tests/fixtures/stdlib/colors_dedup_test.zz` — `std.colors.*` works; bare `colors.*` rejected without import

**Interfaces:**
- Consumes: builtin `len`, `std.colors.*`, deprecation path
- Produces: green test suite

- [ ] **Step 1: Write the failing test**

Fixtures

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p zz_cli --test e2e`
Expected: FAIL — fixtures don't exist

- [ ] **Step 3: Implement**

Create fixtures; register in `e2e.rs` and `batch_lists.rs`

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p zz_cli --test e2e`
Expected: green

- [ ] **Step 5: Run phase-1 full test suite**

Run: `cargo test -p zz_stdlib_meta --test inventory` (drift check), `cargo test -p zz_checker_core`, `cargo test -p zz_stdlib`
Expected: all green

- [ ] **Step 6: Commit**

```bash
git add tests/fixtures/stdlib/bytes_len_test.zz tests/fixtures/stdlib/colors_dedup_test.zz crates/zz_cli/tests/e2e.rs crates/zz_cli/tests/batch_lists.rs
git commit -m "test(stdlib): add bytes.len deprecation and colors dedup fixtures"
```

### Task 1.4: Phase 1 PR — open, review, merge

- [ ] **Step 1: Push branch**

Run: `git push origin phase1/stdlib-quick-cleanup`

- [ ] **Step 2: Open PR**

Run: `gh pr create --base dev --head phase1/stdlib-quick-cleanup --title "stdlib: remove std.bytes.len, fix colors double registration"`

- [ ] **Step 3: Review**

Address review comments

- [ ] **Step 4: Merge**

Run: `gh pr merge --auto --merge`

- [ ] **Step 5: Delete branch**

Run: `git branch -d phase1/stdlib-quick-cleanup && git push origin --delete phase1/stdlib-quick-cleanup`

---

## Phase 2 — `std.time` overhaul with `struct DateTime` (PR #2)

**Branch:** `phase2/stdlib-time-datetime`
**Worktree:** `/home/zaid/Projects/zz-stdlib-phase2`
**Subagent:** 2

### Task 2.1: Define `struct DateTime` in time/mod.zz

**Files:**
- Modify: `crates/zz_stdlib/zz/time/mod.zz` — add `struct DateTime { year, month, day, hour, min, sec: int }` at top of file

**Interfaces:**
- Consumes: none (new type definition)
- Produces: `DateTime` struct type available in `std.time` module

- [ ] **Step 1: Write the failing test**

`.zz` file using `DateTime` struct; expect "unknown type" error.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p zz_cli --test e2e`
Expected: FAIL — `DateTime` struct not yet defined

- [ ] **Step 3: Implement**

Add `struct DateTime { year: int, month: int, day: int, hour: int, min: int, sec: int }` to `time/mod.zz`

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p zz_cli --test e2e`
Expected: `DateTime` struct resolves and can be instantiated

- [ ] **Step 5: Run `cargo fmt` + `cargo clippy`**

Run: `cargo fmt --check` and `cargo clippy --all-targets -- -D warnings`
Expected: zero warnings

- [ ] **Step 6: Commit**

```bash
git add crates/zz_stdlib/zz/time/mod.zz
git commit -m "feat(stdlib): add struct DateTime to std.time"
```

### Task 2.2: Standardize `now_*` naming (`now_ms` → `now_millis`, add `now_secs`)

**Files:**
- Modify: `crates/zz_stdlib_meta/src/table.rs` — add `std.time.now_millis`, `std.time.now_secs`; mark `std.time.now_ms` with `replaced_by: Some("now_millis")`
- Modify: `crates/zz_checker_core/src/meta.rs` — add metadata for new names; add `replaced_by` for `now_ms`
- Modify: `crates/zz_stdlib/zz/time/mod.zz` — add `now_millis()`, `now_secs()` wrappers; keep `now_ms()` as deprecated alias calling `now_millis()`

**Interfaces:**
- Consumes: native `now_ms` (already exists)
- Produces: `now_millis()`, `now_secs()` with deprecation fix-it for `now_ms`

- [ ] **Step 1: Write the failing test**

`.zz` file calling `std.time.now_millis()` and `std.time.now_secs()`; `std.time.now_ms()` deprecated with fix-it.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p zz_checker_core`
Expected: FAIL — new names not yet registered

- [ ] **Step 3: Implement**

Add signatures, metadata, and .zz implementations

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p zz_checker_core`
Expected: new names compile; `now_ms` deprecated with fix-it

- [ ] **Step 5: Run `cargo fmt` + `cargo clippy`**

Run: `cargo fmt --check` and `cargo clippy --all-targets -- -D warnings`
Expected: zero warnings

- [ ] **Step 6: Commit**

```bash
git add crates/zz_stdlib_meta/src/table.rs crates/zz_checker_core/src/meta.rs crates/zz_stdlib/zz/time/mod.zz
git commit -m "feat(stdlib): standardize now_* naming in std.time"
```

### Task 2.3: Remove `sleep_ms`/`sleep_micros` redundancy

**Files:**
- Modify: `crates/zz_stdlib_meta/src/table.rs` — remove `std.time.sleep_ms` and `std.time.sleep_micros` signatures
- Modify: `crates/zz_checker_core/src/meta.rs` — add `replaced_by: Some("time.sleep")` for both removed entries
- Modify: `crates/zz_stdlib_meta/src/inventory.rs` — remove from PURE_ZZ list
- Modify: `crates/zz_stdlib/src/natives/mod.rs` — remove `sleep_ms`/`sleep_micros` native registry entries; update count assertion
- Modify: `crates/zz_stdlib/src/natives/time/mod.rs` — remove `sleep_ms`/`sleep_micros` implementations
- Modify: `crates/zz_stdlib/zz/time/mod.zz` — `time.sleep` already calls `sleep_micros`; update to call native directly if needed

**Interfaces:**
- Consumes: `time.sleep(d: int)` — already exists
- Produces: deprecation diagnostic for `sleep_ms`/`sleep_micros` → `time.sleep`

- [ ] **Step 1: Write the failing test**

`.zz` file calling `std.time.sleep_ms(500)`; expect deprecation + fix-it to `time.sleep(time.millis(500))`.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p zz_checker_core`
Expected: FAIL — `sleep_ms`/`sleep_micros` currently accepted without deprecation

- [ ] **Step 3: Implement**

Remove signatures, add `replaced_by`, remove native entries and implementations

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p zz_checker_core`
Expected: `sleep_ms`/`sleep_micros` deprecated with fix-it; `time.sleep(time.millis(500))` works

- [ ] **Step 5: Run `cargo fmt` + `cargo clippy`**

Run: `cargo fmt --check` and `cargo clippy --all-targets -- -D warnings`
Expected: zero warnings

- [ ] **Step 6: Commit**

```bash
git add crates/zz_stdlib_meta/src/table.rs crates/zz_checker_core/src/meta.rs crates/zz_stdlib_meta/src/inventory.rs crates/zz_stdlib/src/natives/mod.rs crates/zz_stdlib/src/natives/time/mod.rs crates/zz_stdlib/zz/time/mod.zz
git commit -m "refactor(stdlib): remove sleep_ms/sleep_micros, keep time.sleep"
```

### Task 2.4: Make `pad2` private + return Option/Result

**Files:**
- Modify: `crates/zz_stdlib_meta/src/table.rs` — remove `std.time.pad2` signature from public table
- Modify: `crates/zz_checker_core/src/meta.rs` — remove metadata for `pad2`
- Modify: `crates/zz_stdlib_meta/src/inventory.rs` — remove `pad2` from PURE_ZZ list
- Modify: `crates/zz_stdlib/zz/time/mod.zz` — rename `pad2` to `__pad2` (internal) and change return type to `Option(str)` or `Result(str, str)`
- Modify: `time.format_rfc3339` to use `__pad2` internally

**Interfaces:**
- Consumes: `pad2` internal helper
- Produces: `__pad2(n: int) -> Option(str)` private function; `pad2` no longer in public API

- [ ] **Step 1: Write the failing test**

`.zz` file calling `std.time.pad2(5)`; expect "unknown function" error.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p zz_checker_core`
Expected: FAIL — `pad2` currently public

- [ ] **Step 3: Implement**

Remove signature, rename to `__pad2`, change return type, update internal callers

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p zz_checker_core`
Expected: `std.time.pad2` rejected; `format_rfc3339` still works internally

- [ ] **Step 5: Run `cargo fmt` + `cargo clippy`**

Run: `cargo fmt --check` and `cargo clippy --all-targets -- -D warnings`
Expected: zero warnings

- [ ] **Step 6: Commit**

```bash
git add crates/zz_stdlib_meta/src/table.rs crates/zz_checker_core/src/meta.rs crates/zz_stdlib_meta/src/inventory.rs crates/zz_stdlib/zz/time/mod.zz
git commit -m "refactor(stdlib): make pad2 private, return Option"
```

### Task 2.5: Remove `days_from_civil`/`civil_from_days` from public API

**Files:**
- Modify: `crates/zz_stdlib_meta/src/table.rs` — remove `std.time.days_from_civil` and `std.time.civil_from_days` signatures
- Modify: `crates/zz_checker_core/src/meta.rs` — remove metadata for both
- Modify: `crates/zz_stdlib_meta/src/inventory.rs` — remove both from PURE_ZZ list
- Modify: `crates/zz_stdlib/zz/time/mod.zz` — rename to `__days_from_civil`/`__civil_from_days` (internal, prefixed with `__`)

**Interfaces:**
- Consumes: internal epoch math functions
- Produces: `__days_from_civil`/`__civil_from_days` internal; public `to_epoch_days`/`from_epoch_days` remain

- [ ] **Step 1: Write the failing test**

`.zz` file calling `std.time.days_from_civil(...)`; expect "unknown function" error.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p zz_checker_core`
Expected: FAIL — both currently public

- [ ] **Step 3: Implement**

Remove signatures, rename to internal, update internal callers (`to_epoch_days`, `from_epoch_days`, `add_days`, `diff_days`)

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p zz_checker_core`
Expected: internal functions removed from public API; `to_epoch_days`/`from_epoch_days` still work

- [ ] **Step 5: Run `cargo fmt` + `cargo clippy`**

Run: `cargo fmt --check` and `cargo clippy --all-targets -- -D warnings`
Expected: zero warnings

- [ ] **Step 6: Commit**

```bash
git add crates/zz_stdlib_meta/src/table.rs crates/zz_checker_core/src/meta.rs crates/zz_stdlib_meta/src/inventory.rs crates/zz_stdlib/zz/time/mod.zz
git commit -m "refactor(stdlib): make days_from_civil/civil_from_days internal"
```

### Task 2.6: Add `now_utc()`, `from_unix_secs()`, `to_unix_secs()`, `diff_secs()`, `add_secs()`

**Files:**
- Modify: `crates/zz_stdlib_meta/src/table.rs` — add signatures for all five new functions
- Modify: `crates/zz_checker_core/src/meta.rs` — add metadata for all five
- Modify: `crates/zz_stdlib_meta/src/inventory.rs` — add all five to PURE_ZZ list
- Modify: `crates/zz_stdlib/zz/time/mod.zz` — implement all five functions using `DateTime` struct

**Interfaces:**
- Consumes: `now_nanos()` native, `DateTime` struct, existing epoch math
- Produces: `now_utc() -> DateTime`, `from_unix_secs(s: int) -> DateTime`, `to_unix_secs(d: DateTime) -> int`, `diff_secs(a, b: DateTime) -> int`, `add_secs(d: DateTime, n: int) -> DateTime`

- [ ] **Step 1: Write the failing test**

`.zz` file calling all five new functions; expect "unknown function" errors.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p zz_checker_core`
Expected: FAIL — new functions not yet registered

- [ ] **Step 3: Implement**

Add signatures, metadata, inventory entries, and .zz implementations

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p zz_checker_core`
Expected: all five new functions compile and work correctly

- [ ] **Step 5: Run `cargo fmt` + `cargo clippy`**

Run: `cargo fmt --check` and `cargo clippy --all-targets -- -D warnings`
Expected: zero warnings

- [ ] **Step 6: Commit**

```bash
git add crates/zz_stdlib_meta/src/table.rs crates/zz_checker_core/src/meta.rs crates/zz_stdlib_meta/src/inventory.rs crates/zz_stdlib/zz/time/mod.zz
git commit -m "feat(stdlib): add now_utc, from_unix_secs, to_unix_secs, diff_secs, add_secs"
```

### Task 2.7: Add `.to_map()` method on DateTime for dict interop

**Files:**
- Modify: `crates/zz_stdlib_meta/src/table.rs` — add `std.time.DateTime.to_map` method signature
- Modify: `crates/zz_checker_core/src/meta.rs` — add metadata
- Modify: `crates/zz_stdlib_meta/src/inventory.rs` — add to PURE_ZZ list
- Modify: `crates/zz_stdlib/zz/time/mod.zz` — implement `to_map` on DateTime

**Interfaces:**
- Consumes: `DateTime` struct
- Produces: `d.to_map() -> {str: int}` method

**Note:** Depends on ZZ supporting method call syntax on structs. If not yet supported, implement as standalone function `DateTime.to_map(d)` and note for future method conversion.

- [ ] **Step 1: Write the failing test**

`.zz` file calling `d.to_map()` on a DateTime; expect "unknown method" or "unknown function" error.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p zz_checker_core`
Expected: FAIL — `to_map` not yet available

- [ ] **Step 3: Implement**

Add signature, metadata, inventory entry, and .zz implementation

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p zz_checker_core`
Expected: `to_map` works (as method or standalone function)

- [ ] **Step 5: Run `cargo fmt` + `cargo clippy`**

Run: `cargo fmt --check` and `cargo clippy --all-targets -- -D warnings`
Expected: zero warnings

- [ ] **Step 6: Commit**

```bash
git add crates/zz_stdlib_meta/src/table.rs crates/zz_checker_core/src/meta.rs crates/zz_stdlib_meta/src/inventory.rs crates/zz_stdlib/zz/time/mod.zz
git commit -m "feat(stdlib): add DateTime.to_map() for dict interop"
```

### Task 2.8: Add methods on DateTime struct (format_rfc3339, add_days, diff_days, to_epoch_days)

**Files:**
- Modify: `crates/zz_stdlib_meta/src/table.rs` — add method signatures for DateTime methods
- Modify: `crates/zz_checker_core/src/meta.rs` — add metadata
- Modify: `crates/zz_stdlib_meta/src/inventory.rs` — add to PURE_ZZ list
- Modify: `crates/zz_stdlib/zz/time/mod.zz` — implement methods on DateTime

**Interfaces:**
- Consumes: `DateTime` struct
- Produces: `d.format_rfc3339()`, `d.add_days(n)`, `d.diff_days(b)`, `d.to_epoch_days()` methods

**Note:** Depends on ZZ supporting method call syntax on structs. Verify compiler support first. If not supported, implement as standalone functions `DateTime.format_rfc3339(d)`, etc.

- [ ] **Step 1: Check compiler support for struct method calls**

Search for method call syntax on structs in `zz_frontend`, `zz_checker`, `zz_lower`.

- [ ] **Step 2: Write the failing test**

`.zz` file calling `d.format_rfc3339()` on DateTime; expect appropriate error or success depending on compiler support.

- [ ] **Step 3: Implement**

Add method signatures, metadata, inventory entries, and .zz implementations

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p zz_checker_core`
Expected: DateTime methods work

- [ ] **Step 5: Run `cargo fmt` + `cargo clippy`**

Run: `cargo fmt --check` and `cargo clippy --all-targets -- -D warnings`
Expected: zero warnings

- [ ] **Step 6: Commit**

```bash
git add crates/zz_stdlib_meta/src/table.rs crates/zz_checker_core/src/meta.rs crates/zz_stdlib_meta/src/inventory.rs crates/zz_stdlib/zz/time/mod.zz
git commit -m "feat(stdlib): add DateTime methods (format_rfc3339, add_days, diff_days, to_epoch_days)"
```

### Task 2.9: Update all callers and tests

**Files:**
- Modify: `crates/zz_stdlib/zz/time/mod.zz` — update `format_rfc3339`, `add_days`, `diff_days`, `to_epoch_days`, `from_epoch_days` to use `DateTime` struct instead of dict
- Modify: all internal pure-Zz callers of time functions to use new signatures
- Test: `tests/fixtures/stdlib/time_datetime_test.zz` — comprehensive test of all DateTime functionality

**Interfaces:**
- Consumes: all new DateTime-based time functions
- Produces: updated internal code, green test suite

- [ ] **Step 1: Write the failing test**

Comprehensive fixture testing DateTime construction, formatting, arithmetic, epoch conversion, comparison.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p zz_cli --test e2e`
Expected: FAIL — fixture doesn't exist / old dict-based API still in use

- [ ] **Step 3: Implement**

Update all internal callers, create fixture, register in `e2e.rs` and `batch_lists.rs`

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p zz_cli --test e2e`
Expected: green

- [ ] **Step 5: Run phase-2 full test suite**

Run: `cargo test -p zz_stdlib_meta --test inventory` (drift check), `cargo test -p zz_checker_core`, `cargo test -p zz_stdlib`
Expected: all green

- [ ] **Step 6: Commit**

```bash
git add crates/zz_stdlib/zz/time/mod.zz tests/fixtures/stdlib/time_datetime_test.zz crates/zz_cli/tests/e2e.rs crates/zz_cli/tests/batch_lists.rs
git commit -m "test(stdlib): update time callers to DateTime, add datetime fixtures"
```

### Task 2.10: Phase 2 PR — open, review, merge

- [ ] **Step 1: Push branch**

Run: `git push origin phase2/stdlib-time-datetime`

- [ ] **Step 2: Open PR**

Run: `gh pr create --base dev --head phase2/stdlib-time-datetime --title "stdlib: DateTime struct, standardized time naming, new time functions"`

- [ ] **Step 3: Review**

Address review comments

- [ ] **Step 4: Merge**

Run: `gh pr merge --auto --merge`

- [ ] **Step 5: Delete branch**

Run: `git branch -d phase2/stdlib-time-datetime && git push origin --delete phase2/stdlib-time-datetime`

---

## Self-Review

1. **Spec coverage:** Phase 1 covers `std.bytes.len` removal + `std.colors` double registration fix. Phase 2 covers `struct DateTime`, `now_*` standardization, sleep redundancy removal, `pad2` privatization, `days_from_civil`/`civil_from_days` internalization, new time functions (`now_utc`, `from_unix_secs`, `to_unix_secs`, `diff_secs`, `add_secs`), `.to_map()`, and DateTime methods. No gaps.

2. **Step scan:** Each step produces exactly one checkable thing — a failing test, a test run, a code change, a passing test, fmt/clippy, or a commit. No step carries multiple responsibilities or vague "TBD" language.

3. **Type consistency:** All `replaced_by` targets point to existing signatures: `len` (builtin), `time.sleep` (exists), `now_millis` (new in Task 2.2), `DateTime` struct (new in Task 2.1). Method signatures match the struct definition.

4. **Review Focus:** Each of the 10 review-focus rows maps to a task with a concrete test: deprecated bytes.len (1.1), bare colors (1.2), sleep redundancy (2.3), pad2 private (2.4), days_from_civil internal (2.5), new time functions (2.6), to_map (2.7), DateTime methods (2.8), full integration (2.9), inventory/CRRuntime drift (every phase).

5. **Proportion:** The plan is proportional to the spec — 2 phases, 14 tasks, each with 6 steps. No code bodies are transcribed; only signatures and exact file paths are specified.

---

**Plan complete.** Please confirm execution approach (subagent-driven or native). **2 subagents, 2 worktrees, 2 PRs** — each subagent owns one phase end-to-end in its own worktree, both branched from `dev`. Each phase: execute → review → verify → test → `gh pr merge --auto --merge` to `dev`.

**Worktrees to create:**
- `/home/zaid/Projects/zz-stdlib-phase1` → branch `phase1/stdlib-quick-cleanup`
- `/home/zaid/Projects/zz-stdlib-phase2` → branch `phase2/stdlib-time-datetime`

Both branched from `dev` (commit `84e38896`). Current working tree is clean on `dev`.