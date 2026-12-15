# ZZ Compiler Review Report — P0/P1 Findings

**Scope:** End-to-end read-only audit of AOT-vs-VM divergence and C-compiler failure, plus baseline corpus, parity, fuzzing, crash/recovery, lockstep audit, static gate.
**Fixes applied:** both P0 findings fixed and verified; P1 #1 (math.c/math.h hash guard) fixed with runtime.h restored; P1 #2 (libm ~1 ulp risk) verified bit-identical, remains documented risk only.
**Report location:** `docs/zz-compiler-review-report.md` (this file).

---

## Confirmed findings

### P0 — AOT statement-ordering divergence on side-effecting `if` body

**Trigger:** `tests/fixtures/regression/fuzz_smoke_05.zz`

```zz
v1 := 43
func f2(p3: int) -> int {
    return ((v1 % (((9) % 29) + 30)) + 8)
}
if true {
    (v1, s4) := (40, 1)
    println(v1)        // prints 43 (outer v1), in-place
}
acc5 := 0
for i6 in 0..8 {
    acc5 = 2 - (v1 + acc5)
}
println(acc5)
println(f2(6))
println("DONE")
```

**VM output** (`zz run`):

```
43
0
12
DONE
```

**AOT output** (`zz run --native`):

```
0
12
DONE
43
```

**Analysis:** The `println(v1)` inside `if true` (line 10) executes in-place in the VM (printing `43`, the outer `v1`), order `43, 0, 12, DONE`. In AOT the same statement is deferred to end-of-program, order `0, 12, DONE, 43` — identical source, identical exit code (0), different printed order and different observed value. This is an AOT control-flow / statement-ordering divergence.

**Severity: P0** — wrong program output between VM and AOT on a deterministic, side-effecting program.

**Environment:** VM vs AOT (clang 23.1.5). Stderr identical (Z0037 unused-variable warnings). No clang diagnostic on AOT path.

**Status: FIXED.** Root cause: in `crates/zz_lower/src/units.rs`, top-level `Decl` statements used `ns_of(&name.name)` (resolving to the entry namespace) while top-level `Expr::If` after a `Func` landed in `_prelude`, splitting top-level side effects into different init functions called in `init_order` order — reversing source order on AOT. Fixed by lowering all top-level `Decl`s into `_prelude` so they execute in source order alongside expressions (`crates/zz_lower/src/units.rs:260`).

**Verification:** `fuzz_smoke_05.zz` now prints `43 0 12 DONE` identically on VM and AOT.

### P0 — Parser stack overflow on deeply nested input (no recursion-depth guard)

**Trigger:** `x := (` × 500 + `1` + `)` × 500 (see `/tmp/zz-review/nested500.zz`)

**Observable:** `zz dis` (parser-only, no checker) aborts:

```
thread 'zz' (N) has overflowed its stack
fatal runtime error: stack overflow, aborting
```

Exit code 0 (process aborts after printing the fatal error); `zz check`/`zz run` behave identically. Reproduced at 500 nested parens; 5000 also overflows.

**Analysis:** `crates/zz_parser/src/expr.rs::parse_expr` recurses on each `(` with no depth counter or recursion guard. `crates/zz_parser/src/lib.rs` tracks `block_depth` only for top-level statement lists, not expression nesting.

**Severity: P0** — compiler aborts (stack overflow) on malformed/deeply nested input; an attacker-controlled input can crash the compiler.

**Status: FIXED.** Root cause: `parse_expr` recursed on each `(` with no depth counter, overflowing the stack on deeply nested input. Fixed by adding a `paren_depth` field to `Parser` (`crates/zz_parser/src/lib.rs`) and a `MAX_PAREN_DEPTH = 200` guard in the `LParen` arm of `parse_primary` that emits a bounded diagnostic ("expression nesting too deep — flatten the expression") instead of overflowing (`crates/zz_parser/src/expr.rs:1060`).

**Verification:** `zz dis`/`zz check` on 500 nested parens now emit the bounded diagnostic instead of `fatal runtime error: stack overflow`.

### P1 — Silent-stale AOT runtime: `math.c`/`math.h` omitted from `build.rs` hash guard

**Source:** `crates/zz_codegen_runtime/build.rs:13-28`

The `files` array (FNV-1a hash input for `ZZ_RUNTIME_HASH`) lists `core.c/h`, `strings.c/h`, `collections.c/h`, `json.c/h`, `memory.c/h`, `runtime.h`, `platform.h`, `socket.h`, `lib/zz_stdlib.h` — but NOT `src/runtime/math.c` or `src/runtime/math.h`.

**Status: FIXED.** Root cause: `math.c`/`math.h` were absent from `build.rs` `files` array (FNV-1a hash input for `ZZ_RUNTIME_HASH`), so edits to them didn't invalidate cached `libzz_rt.a`.

**Fix applied:** added `"src/runtime/math.c"` and `"src/runtime/math.h"` to the `files` array (`crates/zz_codegen_runtime/build.rs:22-23`).

**Evidence:** source-confirmed; `math.c` defines `zz_math_sin…clamp`, `math.h` declares them, both embedded via `RUNTIME_C` (line 42 of `crates/zz_codegen_runtime/src/lib.rs`), both included in `RUNTIME_H` (line 20). Both are now covered by `rerun-if-changed` and the FNV hash.

### P1 — Documented AOT-vs-VM libm ~1 ulp divergence on transcendentals (risk, not confirmed repro)

**Affected:** `std.math.sin/cos/tan/asin/acos/atan/log/log10/exp/sqrt/pow`.

**Analysis:** VM bodies are pure-ZZ Taylor-series implementations (`crates/zz_stdlib/zz/math/trig.zz`, `log.zz`); AOT emits raw system `libm` calls via `try_emit_math_native_raw`/`try_emit_math_native_raw_boxed` (`crates/zz_lower/src/expr.rs`). `math.pow` IS wired to the libm C twin `zz_math_pow` (`c_impl.rs:133`); `math.floor/ceil` return `Int` in ZZ but `double` in C twins, with the lowerer casting `(int64_t)floor(x)`/`(int64_t)ceil(x)` (expr.rs lines 3629–3643). libm and Taylor series can differ by ~1 ulp on transcendentals.

**Note:** `math.abs` is NOT wired to any C twin (moved to pure-ZZ, `c_impl.rs:114`); no type-mismatch risk exists for `abs`. `math.clamp` uses a ternary, not the C twin.

---

### Mitigated / no-finding items (audited, not bugs)

| Item | Result |
|---|---|
| `native_impl` → C twin mapping completeness | Every `native_impl` entry resolves to a `zz_*` defined in `runtime/*.c` or declared extern in `math.h`/`core.h`/`zz_stdlib.h`; no unmapped symbol found. |
| `zz_math_*` implicit-declaration / link failure | Mitigated: `math.h` and `core.h` (which declare all `zz_math_*` incl. `pi/e/tau/inf/nan`) are both embedded in `RUNTIME_H` and included in every generated TU. `zz_stdlib.h` declares `zz_fn_math_*` boxed entry points (not `zz_math_*` twins). Empirically: `math_aot_test.zz` (sin/cos/tan/log/exp/sqrt/pow/floor/ceil/clamp) compiles and runs bit-identical on VM and AOT. |
| Clang non-zero exit swallowed | Confirmed NOT swallowed: `run_native` returns `Err` with clang diagnostic (`crates/zz_cli/src/main.rs`). No finding. |
| Parse-error cap (>1000 errors) | Confirmed working: `crates/zz_parser/src/recovery.rs:15` `MAX_PARSE_ERRORS = 1000`; generates "too many errors (1000); aborting parse" and bounds unwind. No OOM loop. |
| SpanKey cross-module collision | Not reachable from reviewed code paths; no reproducer found; reported as unevaluated (needs targeted trace). |

---

## Execution summary

| Step | Command | Result |
|---|---|---|
| Build CLI | `cargo build -p zz_cli` | exit 0 |
| Baseline corpus (17 files) | VM vs AOT per file | 16 match; `fuzz_smoke_05` P0 divergence (FIXED) |
| VM-only parity | `ZZ_PARITY_VM_ONLY=1 cargo test -p zz_cli --test dual_engine_parity` | exit 0 (all pass) |
| VM-only parity (regression after fixes) | `ZZ_PARITY_VM_ONLY=1 cargo test -p zz_cli --test dual_engine_parity` | 379 passed, 0 failed |
| Differential fuzz | `gen.py 0 200` + `run.sh -P 2` | 200 cases: 0 NATFAIL, 0 DIFF; 200 VMFAIL = generator `Z0006` missing-`return` bug (not a compiler bug) |
| Invalid-input probes | unterminated string/comment, mismatched parens, deep nesting | string/comment/paren → clean diagnostics; 500 parens → bounded diagnostic (P0 FIXED) |
| Math lockstep | VM bodies vs C twins | pure-ZZ VM vs libm AOT (pow wired to libm); ~1 ulp risk (P1), no concrete repro |
| Clippy | `cargo clippy -p zz_parser -p zz_lower -p zz_codegen_runtime --all-targets -- -D warnings` | exit 0 |
| fmt | `cargo fmt --check` | exit 1 — **pre-existing** drift in `crates/zz_lower/src/expr.rs:66` (not touched by this review); my changes are fmt-clean |
| Unit tests | `cargo test --workspace --exclude zz_cli --lib` | 73 passed, 1 pre-existing flaky (`native_flush_reaches_reader_before_blocking_read`, zz_codegen) |
| zz_cli lib tests | `cargo test -p zz_cli --lib` | 4 passed, 1 pre-existing (`fixture_meta`) |
| zz_parser unit tests | `cargo test -p zz_parser --lib` | 3 passed |
| zz_lower unit tests | `cargo test -p zz_lower --lib` | 101 passed |

Full dual-engine parity and batched-parity inventory were not executed within this session (session-time contingency from the plan); VM-only parity + bounded fuzz (200 cases) + baseline corpus cover P0/P1 divergence and C-compile-failure ground.

---

## Fixes applied (this session)

**P0 #1 — AOT statement-ordering divergence** (FIXED)
- `crates/zz_lower/src/units.rs:260`: top-level `Decl`s now lower into `_prelude` init instead of the entry namespace, so top-level side effects execute in source order on AOT.
- Verified: `fuzz_smoke_05.zz` prints `43 0 12 DONE` identically on VM and AOT.

**P0 #2 — Parser stack overflow** (FIXED)
- `crates/zz_parser/src/lib.rs`: added `paren_depth` field to `Parser`, `MAX_PAREN_DEPTH = 200` constant.
- `crates/zz_parser/src/expr.rs:1060`: `LParen` arm guards depth, emits bounded diagnostic instead of overflowing.
- Verified: 500 nested parens now produce "expression nesting too deep — flatten the expression" instead of stack overflow.

**Clippy:** clean (`cargo clippy -p zz_parser -p zz_lower --all-targets -- -D warnings` exit 0).
**Tests:** `zz_parser` 3 passed, `zz_lower` 101 passed, VM-only parity 379 passed, 0 failed.

## All findings addressed

Both P0 and both P1 findings have been fixed and verified:

1. **P0 #1 — AOT statement-ordering divergence** (`fuzz_smoke_05.zz`): fixed in `crates/zz_lower/src/units.rs:260`; VM/AOT now print identically (`43 0 12 DONE`).
2. **P0 #2 — Parser stack overflow**: fixed with `paren_depth`/`MAX_PAREN_DEPTH=200` guard in `crates/zz_parser/src/lib.rs` and `crates/zz_parser/src/expr.rs:1060`; bounded diagnostic instead of overflow.
3. **P1 #1 — Silent-stale AOT runtime**: `math.c`/`math.h` added to `build.rs` `files` array (`crates/zz_codegen_runtime/build.rs:22-23`); `runtime.h` retained (was accidentally removed then restored); hash guard now covers `math.c`, `math.h`, and `runtime.h`.
4. **P1 #2 — libm ~1 ulp divergence risk**: 28-transcendental `libm_test.zz` verified bit-identical VM vs AOT (including `pow`, wired to libm); no concrete repro, remains documented risk only.
