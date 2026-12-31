# ZZ Defaults

Reference for every default value in the ZZ language, compiler, and runtime.
Use this as the single source of truth when you need to know what ZZ does
when nothing is specified.

---

## Language defaults

| Item | Default | Notes |
|------|---------|-------|
| Variable mutability | Immutable | Prefix with `mut` to make mutable |
| Numeric literal type | `int` (64-bit signed) | Use `float` suffix or annotation for floats |
| Integer overflow | Panic (debug), wrap (release) | Checked in debug builds |
| Division by zero | Panic | Trapped at runtime |
| String encoding | UTF-8 | All strings are valid UTF-8 |
| Array/struct semantics | Value (copy-on-assign) | Mutating a parameter mutates a copy |
| Function visibility | Private to module | Use `pub` to export |
| Struct field visibility | Private to struct | Use `pub` on individual fields |
| Generic constraints | None (unbounded) | Add `where` bounds to restrict |
| Match exhaustiveness | Required | All cases must be covered or use `_` |
| `for` loop range | `0..n` (half-open) | Exclusive upper bound |
| `if` condition | Boolean | No truthy/falsy coercion |
| Error handling | Explicit `Result`/`Option` | No exceptions; propagate with `?` or handle |
| Import visibility | Private | Re-export with `pub use` |

---

## Compiler defaults

| Flag | Default | Environment variable override |
|------|---------|-------------------------------|
| Optimization level | `none` (debug) | `ZZ_OPT_LEVEL` |
| Output directory | `./bin` next to source | `-o` flag |
| Entry point | `main` function | Must define `func main()` |
| Clang path | System `clang` | `ZZ_CC` or `ZZ_CC_FORCE` |
| Runtime archive | Prebuilt `lib/` archive when valid, else `~/.zz/cache`, else source compile | `ZZ_RT_DIR` (prebuilt), `ZZ_NATIVE_RT_DIR` (native runtime) |
| Module cache | `$ZZ_HOME/cache` | `ZZ_HOME` (default `~/.zz`) |
| Temp directory | `$ZZ_HOME/tmp` | `ZZ_TMPDIR` |
| Error color | Auto (TTY) | `ZZ_NO_COLOR=1` to disable |
| Parallel jobs | `num_cpus` | `ZZ_JOBS` |
| Verbosity | Quiet | `-v` / `--verbose` |

---

## Runtime defaults

| Item | Default | Notes |
|------|---------|-------|
| Stack size per green thread | 2 MiB | Grows on demand |
| Max recursion depth | 50,000 | Traps before C stack overflow |
| Arena size per function | 64 KiB | Reclaimed on return |
| GC | None (deterministic) | ARC + cleanup attributes |
| I/O blocking | Blocking | Use `spawn` for concurrency |
| stdout buffering | Line-buffered | Flush on `\n` or explicit `flush` |
| stderr buffering | Unbuffered | Writes immediately |
| Exit code | 0 | Non-zero on error/panic |

---

## Stdlib defaults

| Module | Default behavior |
|--------|-----------------|
| `std.io` | Prints to stdout with trailing newline (`println`) |
| `std.str` | Byte-length operations (`len`), UTF-8 aware where noted |
| `std.vec` | Amortized O(1) push, zero-copy slices |
| `std.map` | Hash map, O(1) average lookup |
| `std.set` | Hash set, O(1) average insert/has |
| `std.math` | Pure-ZZ implementations; transcendentals use libm via FFI |
| `std.time` | UTC by default; `now_utc()` returns current UTC |
| `std.test` | Assertions exit non-zero on failure; run with `zz test` |

---

## `zz` CLI defaults

| Command | Default |
|---------|---------|
| `zz run` | VM (bytecode interpreter) |
| `zz run --native` | AOT (compiled to C, then native binary) |
| `zz check` | Type-check only, no codegen |
| `zz test` | Run all `*.zz` tests in `tests/` |
| `zz fmt` | Format in place (use `--check` for CI) |
| `zz build` | Build AOT binary in `./bin/` |
| `zz doctor` | Diagnose environment and toolchain |

---

## How to override

- Compiler flags: pass on the CLI or set `ZZ_*` environment variables
- Language behavior: use explicit annotations (`mut`, `pub`, `float`, etc.)
- Runtime tuning: set `ZZ_NATIVE_RT_DIR`, `ZZ_RT_DIR`, `ZZ_JOBS`, `ZZ_TMPDIR` before running
- Formatting: edit `.rustfmt.toml` for Rust side; ZZ formatter follows `syntax.md`

---

## See also

- `syntax.md` — language syntax reference
- `compiler-workflow.md` — how to build and test the compiler
- `releasing.md` — how to cut a release
