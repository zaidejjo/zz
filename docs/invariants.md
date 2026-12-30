# ZZ Invariants

The guarantees that must always hold in the ZZ language, compiler, and runtime.
If a change breaks any invariant here, it is a regression and must be fixed
before merging.

---

## 1. VM vs AOT parity (strict equality)

For every program that compiles under both engines, VM (`zz run`) and AOT
(`zz run --native`) must produce:

- Identical stdout
- Identical stderr
- Identical exit code

This is enforced by `dual_engine_parity.rs` (sweep over all fixtures) and
`batched_parity.rs` (batched fixtures). Any divergence is a P0 bug.

**Known exceptions** (documented in `dual_engine_parity.rs` `known_native_failures()`):
- Listed there with a reason and tracking issue
- The sweep shouts `FIXED!` when a listed failure is resolved — remove it the same day

---

## 2. Stdlib implementation tiers

Every stdlib entry is classified in `zz_stdlib_meta/src/inventory.rs` and
drift-gated by `cargo run -p zz_stdlib_meta --bin regen -- --check`:

| Tier | Meaning | Both engines? |
|------|---------|---------------|
| **PureZz** | Embedded `.zz` source; VM interprets, AOT lowers to C | Yes, one body |
| **FfiStaticlib** | One Rust impl in `zz_native_rt`; VM calls directly, AOT via FFI symbol | Yes, shared code |
| **CRuntime** | Duplicated semantics: Rust VM body + C twin | Yes, byte-identical |
| **VmOnly** | No AOT symbol (AOT inlines or rejects) | VM only |
| **Const** | Lowered as a literal | Both (literal) |

**Rules:**
- Default for new stdlib: **PureZz**
- CRuntime growth requires a benchmark justification and an edit to `CRUNTIME_BASELINE` in `zz_stdlib_meta/src/lib.rs` in the same PR
- The count assertion in `natives/mod.rs` must pass after any change
- `regen --check` must exit 0 (signatures table + natives registry in lockstep)

---

## 3. Memory model

| Invariant | Enforcement |
|-----------|-------------|
| No garbage collection | ARC + cleanup attributes; deterministic deallocation |
| No use-after-free | Rust borrow checker + C-ABI boundary validation |
| No data races in `atomic { }` blocks | Lock-protected; proven by S1–S2 state verification |
| Green threads are cooperative | Yield points at await/loop boundaries |
| Stack overflow trapped | Recursion depth limit (50,000) traps before C stack exhaustion |
| Arena reclamation | Per-function bump arena reclaimed in O(1) on return |

---

## 4. Type system

| Invariant | Enforcement |
|-----------|-------------|
| Sound unification | Checker rejects unsound inferences with Levenshtein typo suggestions |
| No implicit coercions | All numeric conversions explicit (`int()`, `float()`, etc.) |
| Match exhaustiveness | All cases covered or `_` wildcard |
| Generics are monomorphized | No runtime type erasure for generics |
| Struct/enum layouts stable | Defined in `zz_hir`; documented in `ir-spec-draft.md` |

---

## 5. Error handling

| Invariant | Enforcement |
|-----------|-------------|
| No exceptions | Errors returned as `Result` or `Option`; propagated with `?` |
| Panics are fatal | `fail!` / out-of-bounds / division-by-zero abort the program |
| Every error has a code | Z0xxx diagnostic codes; documented in `guides/error-index.md` |
| Panic messages include spans | Source location attached to every diagnostic |

---

## 6. Concurrency

| Invariant | Enforcement |
|-----------|-------------|
| `atomic { }` blocks are serialized | Lock-held; no user code/I/O runs while lock is held outside `atomic` |
| Spawned green threads are isolated | No shared mutable state without synchronization |
| Channel sends/receives are typed | Mismatched types caught at compile time |

---

## 7. Build system

| Invariant | Enforcement |
|-----------|-------------|
| `cargo build --locked` works | `Cargo.lock` in sync with `Cargo.toml` |
| `cargo fmt --check` clean | Zero formatting differences |
| `cargo clippy --all-targets -- -D warnings` clean | Zero clippy warnings |
| Release zips contain all 6 platforms | linux/mac/windows × x86_64/aarch64 |
| `ZZ_RUNTIME_HASH` changes on any C runtime edit | Content-hash rebuild guard prevents stale runtime |

---

## 8. Stdlib contracts

### Search/byte natives
- Byte offsets are O(1)
- Backend-identical between VM and AOT
- Match Rust `str::find` edge semantics

### Transcendentals (`math.sin/cos/tan/asin/acos/atan/log/log10/exp/sqrt`)
- VM and AOT share one libm call site via `zz_math_*` C symbols
- Bit-identical results on both engines

### `math.pow` and `math.abs`
- Pure-ZZ (no C twin); no type-mismatch risk

### `math.floor`/`math.ceil`
- Return `Int` in ZZ, `double` in C; lowerer casts `(int64_t)` appropriately

---

## 9. Documentation

| Invariant | Enforcement |
|-----------|-------------|
| Docs never claim behavior newer than workspace version | Use `since X.Y.Z` notes for new features |
| `docs/_meta/VERSIONING.md` version matches `Cargo.toml` | Updated on every version bump |
| `docs/stdlib/reference.md` entry count matches `funcs.rs` | Regenerated on stdlib changes |
| `search-index.json` version field current | Bumped on format changes |

---

## 10. How invariants are verified

- **CI gates:** `cargo test --all`, `cargo clippy --all-targets -- -D warnings`, `cargo fmt --check`
- **Parity sweep:** `ZZ_PARITY_VM_ONLY=1 cargo test -p zz_cli --test dual_engine_parity`
- **Batch inventory:** `cargo test -p zz_cli --test batched_parity`
- **Stdlib drift:** `cargo run -p zz_stdlib_meta --bin regen -- --check`
- **Release workflow:** `release.yml` builds 6 platform zips, cuts tag + Release

---

## See also

- `compiler-workflow.md` — daily development inner loop
- `releasing.md` — release process
- `style.md` — code style conventions
- `AGENTS.md` — repository-level agent instructions
