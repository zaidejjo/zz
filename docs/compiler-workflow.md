# Compiler Workflow

The inner loop for ZZ compiler development: build, test, lint, and release.
Follow this document for day-to-day work on the ZZ toolchain.

---

## Prerequisites

- Rust toolchain (stable): `rustup toolchain install stable`
- Clang (for AOT backend): system `clang` >= 15, or `zig cc`
- `cargo` and `rustc` on PATH

---

## 1. First-time setup

```bash
# Clone and enter the repo
git clone <repo> zz
cd zz

# Build the compiler
cargo build -p zz_cli

# Install the `zz` binary (optional, for dogfooding)
cargo install --path crates/zz_cli

# Verify
zz --version
zz run examples/hello.zz
```

---

## 2. Daily inner loop

### Build

```bash
# Full workspace build (debug)
cargo build --workspace

# Build just the CLI
cargo build -p zz_cli

# Release build (optimized)
cargo build --release -p zz_cli
```

### Test

```bash
# Fast loop: VM-only tests, skips natives and plugin_e2e (recommended for daily work)
./scripts/test-fast.sh

# Full CI-equivalent test suite (slow)
cargo test --all

# Specific crate tests
cargo test -p zz_frontend
cargo test -p zz_checker
cargo test -p zz_cli
cargo test -p zz_runtime
cargo test -p zz_stdlib
cargo test -p zz_codegen
cargo test -p zz_lower
cargo test -p zz_codegen_cc
cargo test -p zz_codegen_ffi
cargo test -p zz_codegen_runtime

# Dual-engine parity: VM vs AOT strict equality
ZZ_PARITY_VM_ONLY=1 cargo test -p zz_cli --test dual_engine_parity

# Batched parity: every strict fixture must be batched or EXCLUDED
cargo test -p zz_cli --test batched_parity
```

### Lint and format

```bash
# Format all Rust code
cargo fmt

# Check formatting (CI gate)
cargo fmt --check

# Clippy with zero-warnings enforcement (CI gate)
cargo clippy --all-targets -- -D warnings
```

---

## 3. Dogfooding the compiler

After building, test the `zz` binary on real ZZ code:

```bash
# Run via VM
zz run main.zz

# Run via AOT (compiled to C, then native)
zz run --native main.zz

# Type-check only
zz check main.zz

# Format ZZ source
zz fmt main.zz

# Build AOT binary
zz build main.zz

# Run tests
zz test
```

> **Note:** New compiler work requires `cargo install --path crates/zz_cli` before dogfooding, so the installed binary matches your local changes.

---

## 4. Adding a stdlib native (five locksteps)

Every stdlib native must touch all five locations, or CI fails:

1. **`zz_stdlib/src/funcs.rs`** — checker signature (+ count assertion)
2. **`zz_stdlib/src/natives/`** — Rust VM implementation
3. **`crates/zz_codegen_runtime/src/runtime/*.c` + `.h`** — C twin (byte-identical semantics)
4. **`crates/zz_codegen_ffi/src/natives.rs`** (`native_impl`) — AOT name mapping
5. **Fixture** `tests/fixtures/stdlib/<name>_test.zz` + registration in `e2e.rs` + `dual_engine_parity.rs` (+ `batch_lists.rs`, or `EXCLUDED` with reason)

See `invariants.md` for the stdlib tier classification (PureZz, FfiStaticlib, CRuntime, VmOnly, Const).

---

## 5. Branch and commit conventions

- Branch off `dev`: `feat/...`, `fix/...`, `chore/...`
- Small, reviewable commits in present tense: `fix(codegen): ...`
- `cargo fmt`, zero clippy warnings, relevant tests green **locally** before pushing
- PR **to `dev`** → green CI → merge. Never push to `dev` or `main` directly.
- `main` advances via `dev` → `main` PRs only (releases cut from `main`)

---

## 6. Work preservation (absolute)

1. Commit every completed unit immediately; never end work dirty.
2. Never `reset --hard`, `checkout -- .`, or `clean -fd` on a non-clean tree. Run `git status --porcelain` first. Stash (named) to switch context.
3. User branches are read-only: never commit to, reset, or delete them.
4. End of session: tree clean, everything committed and pushed.

---

## 7. Shell gotchas

- **zsh:** never `echo ===`, never bare `==` in commands (glob/parse errors).
- `zz test <file>` resolves imports relative to the importing file only.
- `zz check <dir>` module blind spot: N errors usually share one root cause.
- Arrays/structs are values — mutating a param mutates a copy.
- Native builds outside a checkout need `ZZ_NATIVE_RT_DIR`.
- `ZZ_RT_DIR` points at a directory containing a prebuilt C runtime archive (`libzz_rt.a`/`.lib` + `.manifest`); without a valid prebuilt archive the C runtime is cached in `~/.zz/cache` or compiled from source.

---

## 8. Common tasks

| Task | Command |
|------|---------|
| Check one file | `zz check file.zz` |
| Run one test file | `zz test file.zz` |
| Format and check | `cargo fmt && cargo fmt --check` |
| Clippy one crate | `cargo clippy -p zz_lower -- -D warnings` |
| Run parity sweep | `ZZ_PARITY_VM_ONLY=1 cargo test -p zz_cli --test dual_engine_parity` |
| Doctor environment | `zz doctor` |
| Upgrade compiler | `zz upgrade` |

---

## See also

- `releasing.md` — how to cut a release
- `invariants.md` — language/runtime invariants
- `style.md` — code style conventions
- `windows-bootstrap.md` — Windows development setup
- `AGENTS.md` — repository-level agent instructions (this repo's conventions)
