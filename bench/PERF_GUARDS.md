# J5 — Performance regression guards

Guards so the J1–J4 performance fixes cannot silently regress. All fixtures
live in `bench/`; none of this touches compiler source (`crates/zz_*`).

## 1. VM allocation/timing guard — `bench/vm_alloc_guard.zz` + `bench/vm_alloc_guard.sh`

Mirrors `bench/phase4/run.sh`'s `heap_buf == 0` guard (AOT-only) for the VM
("the VM is unchanged").

`bench/vm_alloc_guard.zz` runs a tight loop that builds + reads a small
array `n` times (default 100000). `bench/vm_alloc_guard.sh` emits two
copies of the fixture (at `n` and `2n`), runs each best-of-3, and asserts
the inner elapsed time scales linearly:

- ratio `t(2n) / t(n)` must stay below **2.5x** (2500‰).
- Quadratic behaviour would be ~4x (4000‰).

Run:

```bash
bash bench/vm_alloc_guard.sh
```

The fixture parses its own `vm_alloc_guard: <ms>ms n=<n> acc=<acc>` line,
so `zz` startup/compile overhead is excluded from the measurement.

## 2. Type-check chain-length guard — `bench/typecheck_chain.zz` + `bench/typecheck_chain.sh`

Catches the unifier O(n²) fixed in J1 (`crates/zz_unify/src/lib.rs`).
The fixture builds a chain of `n` closures:

```
f0 := |x| { return x }
fk := |x| { return f{k-1}(x) }
```

Each closure's parameter and return type unify with the previous one,
building an O(n) union-find chain that `resolve` walks without path
compression — a naive unifier is O(n²) here.

`bench/typecheck_chain.sh` generates chains at `n=3000` and `n=6000`,
runs `zz check` best-of-3 per length, and flags any doubling with ratio
>= **2.5x** (quadratic would be ~4x).

Run:

```bash
bash bench/typecheck_chain.sh
```

## 3. Flat-array e2e assertion — `tests/fixtures/syntax/flat_arrays.zz`

`flat_arrays.zz` (flat fast path + boxed fallbacks: push/index/store/slice/
call-by-value/struct elements) is already registered in
`crates/zz_cli/tests/e2e.rs` as `e2e_syntax_flat_arrays` ("syntax"
category): exit 0 with a non-empty last line (`flat_arrays_ok`).

Validate it:

```bash
zz run tests/fixtures/syntax/flat_arrays.zz   # last line: flat_arrays_ok, exit 0
```

The full e2e suite (`cargo test -p zz_cli --test e2e
e2e_syntax_flat_arrays`) could not be compiled on this branch because of a
pre-existing compile error in `crates/zz_runtime/src/value.rs`
(non-exhaustive `Value::FlatArray` match) unrelated to J5; the fixture was
therefore validated by running it directly with the built `zz` binary.

## Running all guards

```bash
bash bench/vm_alloc_guard.sh
bash bench/typecheck_chain.sh
zz run tests/fixtures/syntax/flat_arrays.zz | tail -1 | grep -q flat_arrays_ok
```

Each guard takes a few seconds at most and is safe to run on a developer
host; CI-noise is handled with best-of-3 repetition (same methodology as
`bench/vm_perf.sh`).
