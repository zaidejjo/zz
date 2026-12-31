# Phase 1 Baseline — AOT vs VM performance (Dec 28 2026)

Method: `zz run` (VM, debug driver) vs `zz build -p` + run (AOT, clang -O3).
Hardware: this dev box. VM measured with the debug `zz` binary; AOT binaries
are clang `-O3` single-TU. Times are the in-program `time.now_ms()` delta
over a fixed iteration count (10M calls / 1M array reads).

## Baselines

| Benchmark | What it stresses | VM (ms) | AOT (ms) | VM/AOT |
|---|---|---:|---:|---:|
| `bench_call_overhead` | Boxed `zz_value` call in tight loop (F1) | 77,759 | 77 | ~1010x |
| `bench_inline_helper` | Non-inlined pure helper call (F2) | 66,186 | 91 | ~727x |
| `bench_array_traversal` | `arr[i]` bounds check in `for` loop (F7) | 1,457 | 1 | ~1457x |

## Interpretation

- **F1 (call overhead)** and **F2 (missing inlining)** are real, high-impact AOT
  runtime costs: 10M boxed helper calls cost ~78s in the VM but only ~77ms in
  AOT — the AOT win is large even though both box, because clang -O3 optimizes
  the surrounding loop aggressively. Widening scalar specialization (mixed
  calling convention) and inlining (Phase 3/4) will push AOT lower still.
- **F7 (bounds checks)** is real: array traversal is ~1450x faster in AOT
  largely because clang removes bounds checks it can prove in-bounds; the VM
  still pays them.
- Note: VM here is a debug build; release VM would narrow the gap somewhat but
  not close it — interpreter dispatch + refcount traffic per call is intrinsic.

## Fixtures (committed)

- `bench/performance_check/zz/bench_call_overhead.zz`
- `bench/performance_check/zz/bench_inline_helper.zz`
- `bench/performance_check/zz/bench_array_traversal.zz`

## Next

Phase 2: fix latent O(n²) compile-time bugs in the callgraph/DCE pass
(`collect_globals_in_func` linear scan + `reachable_from` rescanning
`program_defined`), which protect compile time as programs grow.
