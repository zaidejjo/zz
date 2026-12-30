# ZZ Style Guide

Code style conventions for the ZZ compiler itself (Rust side) and the ZZ
standard library (`.zz` side). Follow these for all contributions.

---

## Rust side (compiler)

### Formatting

- Run `cargo fmt` before every commit; `cargo fmt --check` is a CI gate
- `.rustfmt.toml` at the repo root defines the Rust format profile
- Never hand-format; let `rustfmt` decide line breaks, indentation, etc.

### Lint

- `cargo clippy --all-targets -- -D warnings` is a CI gate — **zero warnings**
- Fix clippy findings; do not suppress with `#[allow]` unless there is a
  documented, compiler-enforced reason
- Prefer clippy-idiomatic patterns over manual workarounds

### Naming

| Element | Convention | Example |
|---------|-----------|---------|
| Crates | `snake_case`, `zz_` prefix | `zz_lower`, `zz_codegen_ffi` |
| Modules | `snake_case` | `natives`, `c_impl` |
| Types/Traits/Enums | `PascalCase` | `TypedProgram`, `NativeEntry` |
| Functions | `snake_case` | `emit_function`, `native_impl` |
| Methods | `snake_case` | `find_func_def`, `link_kw` |
| Variables | `snake_case` | `entry_ns`, `TRANSIENT_COUNTER` |
| Constants | `SCREAMING_SNAKE` | `MAX_PARSE_ERRORS`, `MAX_PAREN_DEPTH` |
| Static mutables | `SCREAMING_SNAKE` | `FIX_COUNTER` |

### Code organization

- One public item per module where possible; keep `pub` surface minimal
- Use `pub(crate)` for cross-crate-internal APIs; `pub` only for public API
- Document all public items with `///` doc comments; include examples for
  non-trivial functions
- Prefer `Result` returns over `panic!` in library code; `panic!` acceptable
  in CLI entry points and unreachable assertions
- Use `tracing`/`eprintln!` sparingly; prefer structured logging

### Error handling

- Return `Result<T, String>` or crate-specific error types
- Use `?` for propagation; `.unwrap()`/`expect()` only in tests or truly
  unreachable code (with a comment explaining why)
- Include context in error messages: source span, file, line, what was
  expected vs what was found

### Tests

- Unit tests in `#[cfg(test)] mod tests` at the bottom of the file they test
- Integration tests in `crates/<name>/tests/`
- Test names in present tense: `fn transient_builds_are_isolated_across_threads`
- Tests must be order-independent (libtest runs in parallel)
- Never rely on global registration state across tests

### Comments

- Explain **why**, not **what** (the code shows what)
- Use `//` for line comments; `///` for doc comments; `//!` for module-level docs
- Mark known limitations with `shortcut: <limit>, <when to upgrade>` (ponytail convention)
- Use `FIXME:` for known bugs, `TODO:` for planned work, `HACK:` for ugly
  but necessary code

---

## ZZ standard library side (`.zz`)

### Naming

| Element | Convention | Example |
|---------|-----------|---------|
| Modules | `snake_case` | `std.io`, `std.math`, `std.str` |
| Functions | `snake_case` | `vec.push`, `str.len`, `time.now_utc` |
| Types | `PascalCase` | `DateTime`, `Duration`, `Instant` |
| Constants | `SCREAMING_SNAKE` | `math.PI`, `math.E` |
| Methods | `snake_case` | `duration.to_str`, `datetime.format_rfc3339` |

### Code organization

- PureZz by default: one `.zz` body shared by VM and AOT
- Place stdlib source under `crates/zz_stdlib/zz/<module>/`
- Reconcile into `crates/zz_stdlib/zz/<module>/mod.zz`
- Document public functions with doc comments; include usage examples

### Deprecation

- Mark deprecated APIs with `deprecated` metadata and a `successor` name
- Emit `Z0031` diagnostic with successor suggestion
- Keep deprecated implementations working for one release cycle

### Error handling in stdlib

- Return `Result` or `Option`; use `fail!` for unrecoverable errors
- Assertions (`assert`, `assert_eq`, etc.) exit non-zero on failure
- Use `std.testing` for property-based testing

---

## Commit messages

Format: `type(scope): description`

| Type | When to use |
|------|-------------|
| `feat` | New feature |
| `fix` | Bug fix |
| `chore` | Maintenance, tooling, build |
| `docs` | Documentation only |
| `refactor` | Code change without behavior change |
| `test` | Adding or fixing tests |
| `perf` | Performance improvement |
| `build` | Build system, CI, dependencies |
| `ci` | CI configuration changes |

Examples:

```
feat(stdlib): add time.since and time.until
fix(lower): capture boxed-RHS struct locals as initialized cells
chore(release): bump version to 0.5.0
docs(stdlib): rewrite time.md, update reference.md, state.md
```

- Present tense, imperative mood
- No period at the end
- Scope is the crate or subsystem (e.g. `stdlib`, `codegen`, `lower`, `checker`)

---

## Pull requests

- Small, reviewable commits; one logical change per PR
- PR title matches commit convention
- Description explains **why**, not just **what**
- Link to issue or discussion when applicable
- CI must be green before merge

---

## See also

- `compiler-workflow.md` — build/test/release inner loop
- `releasing.md` — release process
- `invariants.md` — language/runtime invariants
- `AGENTS.md` — repository-level agent instructions
- `.rustfmt.toml` — Rust format configuration
