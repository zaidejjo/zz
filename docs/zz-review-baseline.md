# ZZ Review — Baseline VM vs AOT Corpus Results

Generated: review run on `review/zz-compiler-completion` branch (HEAD `eacc5c7d`, merge of PR #934).
Binary: `target/debug/zz` built via `cargo build -p zz_cli` (exit 0).
Clang: `/usr/bin/clang` 23.1.5.

## Method

For each baseline fixture: `zz run <file>` (VM) and `zz run --native <file>` (AOT), capturing exit code, stdout, stderr verbatim. VM/AOT stdout compared with `diff`.

## Baseline table

| File | VM rc | AOT rc | VM/AOT stdout match? | Notes |
|---|---:|---:|---|---|
| `tests/repro_frame_slot.zz` | 0 | 0 | yes | |
| `tests/fixtures/regression/fuzz_smoke_00.zz` | 0 | 0 | yes | |
| `tests/fixtures/regression/fuzz_smoke_01.zz` | 0 | 0 | yes | |
| `tests/fixtures/regression/fuzz_smoke_02.zz` | 0 | 0 | yes | |
| `tests/fixtures/regression/fuzz_smoke_03.zz` | 0 | 0 | yes | |
| `tests/fixtures/regression/fuzz_smoke_04.zz` | 0 | 0 | yes | |
| `tests/fixtures/regression/fuzz_smoke_05.zz` | 0 | 0 | **no** | **P0 divergence — see below** |
| `tests/fixtures/regression/fuzz_smoke_06.zz` | 0 | 0 | yes | |
| `tests/fixtures/regression/fuzz_smoke_07.zz` | 0 | 0 | yes | |
| `tests/fixtures/regression/fuzz_smoke_08.zz` | 0 | 0 | yes | |
| `tests/fixtures/regression/fuzz_smoke_09.zz` | 0 | 0 | yes | |
| `tests/fixtures/regression/fuzz_smoke_10.zz` | 0 | 0 | yes | |
| `tests/fixtures/regression/fuzz_smoke_11.zz` | 0 | 0 | yes | |
| `tests/fixtures/regression/fuzz_smoke_12.zz` | 0 | 0 | yes | |
| `tests/fixtures/regression/fuzz_smoke_13.zz` | 0 | 0 | yes | |
| `tests/fixtures/regression/fuzz_smoke_14.zz` | 0 | 0 | yes | |
| `examples/main.zz` | 1 | 1 | yes | `printl` typo — both engines fail identically |

## Confirmed divergence — P0

### `tests/fixtures/regression/fuzz_smoke_05.zz`

**Source** (`tests/fixtures/regression/fuzz_smoke_05.zz`):

```
v1 := 43
func f2(p3: int) -> int {
    return ((v1 % (((9) % 29) + 30)) + 8)
}
if true {
    (v1, s4) := (40, 1)
    println(v1)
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

**Analysis:** The `println(v1)` inside the `if true` block (line 10) executes in-place in the VM (printing `43`, the outer `v1`), producing order `43, 0, 12, DONE`. In AOT the same statement is deferred to end-of-program, producing `0, 12, DONE, 43`. This is an AOT control-flow / statement-ordering divergence: identical source, identical exit code, different printed order and different effective value observed.

**Severity: P0** — wrong program output between VM and AOT on a deterministic, side-effecting program. Concrete trigger: `fuzz_smoke_05.zz`.

**Stderr:** Both engines emit identical `Z0037` unused-variable warnings for `p3`, `v1`, `s4`; no clang diagnostic on AOT path.

## Verbatim captures

Raw VM/AOT stdout/stderr for every fixture are staged under `/tmp/zz-review/baseline/<name>.{vm,aot}.{out,err}` (not committed; large diagnostics omitted from this artifact).

## Candidate findings carried forward

- `fuzz_smoke_05.zz` P0 AOT statement-ordering divergence (above).
- `math.c`/`math.h` omitted from `build.rs` `files` + FNV hash → P1 silent-stale AOT runtime (source-confirmed, see `crates/zz_codegen_runtime/build.rs:13-28`).
