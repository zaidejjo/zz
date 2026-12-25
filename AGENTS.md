# AGENTS.md — ZZ Language Repository

The ZZ programming language toolchain: a compiled language with a
bytecode VM, and an AOT backend (direct C),
a growing async stdlib, LSP, package manager, and plugin system.

## Quick Start

```bash
cargo install --path crates/zz_cli   # install the `zz` binary
zz run main.zz                        # run (VM)
zz run --native main.zz               # run (AOT-compiled)
zz test                               # Zhunit-style tests in .zz files
```

## Build, Test, Lint (CI gates all three)

```bash
cargo test --all                                   # full CI equivalent (slow: native legs + plugins)
./scripts/test-fast.sh                             # fast loop (VM legs only, skips natives + plugin_e2e)
ZZ_PARITY_VM_ONLY=1 cargo test -p zz_cli --test dual_engine_parity
cargo test -p zz_frontend | -p zz_checker | -p zz_cli | -p zz_runtime | -p zz_stdlib
cargo test -p zz_codegen | -p zz_lower | -p zz_codegen_cc | -p zz_codegen_ffi | -p zz_codegen_runtime
cargo clippy --all-targets -- -D warnings          # zero warnings enforced
cargo fmt --check                                  # rustfmt enforced (run `cargo fmt` first)
```

Long commands (>2 min: full parity, `--all`): run in background and
continue working; never block polling. Never prefix `timeout`.

## Architecture (linear pipeline)

```
zz_frontend → zz_checker → zz_hir → zz_ir → { zz_runtime ↔ zz_codegen } → zz_cli
                                             zz_codegen (facade) → zz_lower (HIR→C)
                                             + zz_codegen_cc (clang)
                                             + zz_codegen_{ffi,runtime,types}
                                  zz_stdlib ─┘                ↓
                          zz_arena, zz_fmt, zz_native_rt, zz_plugin, zz_pm, zz_paths, zz_lsp
```

- **zz_frontend**: lexer, parser, AST, lossless formatter, diagnostics
- **zz_checker**: unification type checker with inference (spans everywhere,
  Levenshtein typo suggestions, fix-it hints with safety levels)
- **zz_hir / zz_ir**: typed HIR, portable IR (codec + disassembler), callgraph + DCE
- **zz_runtime**: bytecode VM + C-ABI bridge (`c_abi.rs`)
- **zz_codegen**: AOT facade + driver — `zz_lower` (HIR→C),
  `zz_codegen_cc` (clang driver, runtime archive cache, PGO, cross targets)
- **zz_codegen_{types,runtime,ffi}**: shared build types, embedded C runtime
  (with content-hash rebuild guard), native/FFI symbol tables + link metadata
- **zz_stdlib**: ~460 natives (VM registry + C twins + Rust staticlib via `ffi.rs`); see `crates/zz_stdlib/src/natives/mod.rs` count assertion
- **zz_cli** (`zz`): run/build/test/check/fix/fmt, REPL, loader with module cache, doctor, upgrade
- **zz_lsp** (`zz-lsp`), **zz_pm** (registry), **zz_paths** (ZZ_HOME/cache
  layout + containment checks, no deps), **zz_plugin**, **zz_fmt**, **zz_arena**

## How Work Lands (no exceptions)

1. New branch off `dev` (`feat/...`, `fix/...`, `chore/...`).
2. Small reviewable commits, present tense (`fix(codegen): ...`).
3. `cargo fmt`, zero clippy warnings, relevant tests green **locally**.
4. PR **to `dev`** → green CI → merge. Never push to `dev`/`main`
   directly. `main` advances via `dev`→`main` PRs only (releases cut from `main`).

## Adding a Stdlib Native (five locksteps — miss one and CI fails)

1. `zz_stdlib/src/funcs.rs` — checker signature (+ count assertion).
2. `zz_stdlib/src/natives/` — Rust VM implementation.
3. `crates/zz_codegen_runtime/src/runtime/*.c` + `.h` — C twin (byte-identical semantics).
4. `crates/zz_codegen_ffi/src/natives.rs` (`native_impl`) — AOT name mapping.
5. Fixture `tests/fixtures/stdlib/<name>_test.zz` + registration in
   `e2e.rs` + `dual_engine_parity.rs` (+ `batch_lists.rs`, or `EXCLUDED`
   with reason).

Contracts for search/byte natives: byte offsets (O(1)), backend-identical,
matching Rust `str::find` edge semantics. New compiler work needs
`cargo install --path crates/zz_cli` before dogfooding.

## Stdlib implementation tiers (pick before you write the code)

Every stdlib entry is classified in `zz_stdlib_meta/src/inventory.rs`
(rendered as `inventory.md`, drift-gated by
`cargo run -p zz_stdlib_meta --bin regen -- --check`):

- **PureZz** — embedded `.zz` source; the VM interprets it, AOT lowers it
  to C. One body, both engines, parity by construction. Default for new
  stdlib.
- **FfiStaticlib** — one Rust implementation in `zz_native_rt`; the VM
  calls it directly, AOT calls the same code through one FFI symbol.
  Default for OS/FFI-heavy natives where per-call overhead is irrelevant.
- **CRuntime** — duplicated semantics (Rust VM body + C twin). The
  expensive tier: hot primitives only (refcount, container ops), where an
  FFI hop would dominate. Growth requires a benchmark justification and
  an edit to `CRUNTIME_BASELINE` in `zz_stdlib_meta/src/lib.rs` in the
  same PR (the gate test fails until then); shrinking is encouraged.
- **VmOnly** — deliberately no AOT symbol (AOT inlines or rejects it).
- **Const** — lowered as a literal.

## Pure-ZZ stdlib functions (e.g. std.math)

Not every stdlib function follows the native + C twin lockstep above. Most of
`std.math` lives under `crates/zz_stdlib/zz/math/` (reconciled into
`zz/math/mod.zz`): one body, interpreted by the VM and lowered to C directly
by the AOT codegen. When adding such a function, only steps 1 (checker
signature) and 5 (fixture + parity registration) apply.

The transcendentals are the wired exception: `math.sin/cos/tan/asin/acos/
atan/log/log10/exp/sqrt` (plus `floor/ceil/clamp`) reach libm through thin
`CValue` FFI trampolines over the **same** `zz_math_*` C symbols the AOT
runtime calls (`zz_stdlib/src/natives/math/mod.rs` →
`crates/zz_codegen_runtime/src/runtime/math.c`, wired via `c_impl.rs`), so
both engines share one libm call site and stay bit-identical. `math.pow`
and `math.abs` deliberately stay pure-ZZ (reasoning at the top of
`natives/math/mod.rs`).

## Testing Conventions

- Unit: `zz_frontend/src/tests/`, `zz_checker/tests/type_check_tests.rs`
  (`check_src()` helper), per-crate `#[test]` modules.
- E2E (`zz_cli/tests/e2e.rs`): fixture must exit 0 with a non-empty last
  line (success fixtures) or exit 1 with "error" on stderr (errors/).
- Parity (`dual_engine_parity.rs`): VM-vs-native strict equality;
  `parity_strict!(...)` per fixture; the sweep (`parity_discover_all_fixtures`)
  fails on any unexpected result — fix the code or, for genuine gaps, file
  an issue and list in `known_native_failures()` (the sweep also shouts
  `FIXED!` when a listing goes stale — remove it the same day).
- Batched parity (`batched_parity.rs` + `batch_lists.rs`): every strict
  fixture must be batched or `EXCLUDED` with reason (inventory test enforces).
- Tests must be order-independent: libtest runs in parallel — never rely
  on another test's global registration; re-register idempotently.

## Shell Gotchas (this repo bites here)

- zsh: never `echo ===`, never bare `==` in commands (glob/parse errors).
- `zz test <file>` resolves imports relative to the importing file only.
- `zz check <dir>` module blind spot: N errors usually share one root cause.
- Arrays/structs are values (mutating a param mutates a copy).
- `zz` binary name is globally safe; AUR/prebuilt zips need no sources,
  but native builds outside a checkout need `ZZ_NATIVE_RT_DIR`.

## Work Preservation (absolute)

1. Commit every completed unit immediately; never end work dirty.
2. NEVER `reset --hard` / `checkout -- .` / `clean -fd` on a non-clean
   tree (`git status --porcelain` first). Stash (named) to switch context.
3. User branches are read-only: never commit to, reset, or delete them.
4. End of session: tree clean, everything committed and pushed.

## Releases

Version lives in workspace `Cargo.toml`; releases cut from `main` via
`.github/workflows/release.yml` (per-arch zips incl. `lib/` native
runtime). Downstream (`zcc` pin in `packaging/zz.version`, AUR) follows
the published tag — never point at moving branches.
