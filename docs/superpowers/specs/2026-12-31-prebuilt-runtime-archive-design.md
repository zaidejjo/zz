# Prebuilt Runtime Archive + Tiered Build Resolver

**Status:** Proposed (branch `feat/prebuilt-runtime-archive`, off `dev` at `a17a24fb`)

## Problem

A cold `zz build --release` spends most of its time in the link step
compiling the embedded C runtime from source. On a 4-core / 3.7 GiB box:
frontend `load_check_hir_dce` ~800 ms, program units ~250-490 ms, and
`units_link` ~10.3 s compiling `libzz_rt.a` (6 C modules, ~870 KB). With
`libzz_rt.a` cached, the same build is ~1.5 s total. Every fresh checkout,
CI job, release install, or `zz cache clean` pays the compile again.

`libzz_rt.a` is a portable native-object archive (no LTO bitcode, per
`rt6`). The common default host build (optimized, default deps, no PGO /
sanitizers / alloc stats) always needs the same artifact; shipping it next
to the compiler removes the cold compile.

## Goals

- Eliminate the cold `libzz_rt.a` compile for default optimized host builds
  (`zz build`, `-p/--release`, `--static`, `zz run --native`).
- Preserve fallback behavior for PGO, sanitizers, alloc stats, debug,
  cross, and optional-dep configs.
- Validate runtime source hash, build config, ABI, and archive integrity
  before linking a prebuilt archive.
- Keep release zips self-contained (Unix and both Windows ABIs).
- Gate drift in CI via the generator's `--check`.
- Bound clang jobs by available memory, not just total RAM.

## Non-Goals

- Prebuilt `libzz_stdlib.a` resolution for release installs.
- Frontend `load_check_hir_dce` optimization (~800 ms) — follow-up.
- Prebuilt dev (`-O0 -g`) or cross-compiled runtime archives.
- Embedding archive bytes inside the `zz` binary.

## Architecture: Three-Tier Resolution

`ensure_rt_a` resolves `libzz_rt.{a,lib}` in order:

1. **Prebuilt archive** (new) — validated archive + manifest.
2. **Per-key cache** (existing) — `~/.zz/cache/<cache_key>/libzz_rt.a`.
3. **Source compile** (existing) — `compile_rt_a`.

Tier 1 is skipped unless all hold: `opts.optimize`, `PgoMode::None`,
empty `sanitize_list()`, `alloc_stats_enabled() == false`, no
`curl`/`sqlite`/`pg`/`float` optional deps, and host target.

### Manifest and archive

Manifest is `<archive name>.manifest`, two lines:

```text
zz-rt-prebuilt-v1 ver=<RT_CACHE_VERSION> triple=<host-triple> mode=rel deps=c0s0p0f0a0 abi=<native|msvc|gnu> runtime=<RUNTIME_SRC_HASH>
archive=<16 lowercase hex FNV-1a 64 of archive bytes>
```

- `runtime`: `zz_codegen_runtime::RUNTIME_SRC_HASH`; any C/H edit rejects
  stale archives and fails `--check`. `ver` pins `RT_CACHE_VERSION` so
  changing `build_compile_flags` invalidates prebuilt archives too.
- `archive`: FNV-1a 64 of bytes; rejects truncated/corrupt/hand-edited
  files. Also require size >= `MIN_ARCHIVE_BYTES` (1024).
- Arch names: `libzz_rt.a` (Unix and Windows GNU/zig), `libzz_rt.lib`
  (Windows MSVC/system clang). Non-Windows `abi=native` objects link under
  both clang and bundled zig cc; Windows selects by provider ABI.

Candidate dirs, first valid match wins:

1. `$ZZ_RT_DIR` (explicit override/test hook)
2. Dev checkout `<CARGO_MANIFEST_DIR>/../zz_codegen_runtime/src/runtime/lib`
   (only when the workspace root still has `Cargo.toml`)
3. Release: `<exe_dir>/lib`, `<exe_dir>/../lib/zz`, `/usr/lib/zz`

Invalid/missing candidates are ignored; resolution never fails the build by
itself. `--verbose` prints `zz: prebuilt runtime archive <path>`.

### Generator, CI, packaging

- `zz_stdlib_native` also writes `libzz_rt.<ext>` + manifest (always using
  `BuildOptions::release()`); `--check` verifies both stdlib and runtime
  archives.
- `.gitignore` ignores generated `libzz_rt.{a,lib}` and their manifests.
- CI lint keeps generator + `--check`.
- Release zips build the generator in the build step and ship the archive +
  manifest in `dist/lib/`; Windows runs it for system clang (MSVC `.lib`)
  and `ZZ_CC_FORCE=zig` (GNU `.a`), shipping both pairs, audited by zip
  member checks.

### Memory-aware jobs

`estimated_mem_for_clang_jobs` prefers `MemAvailable` from
`/proc/meminfo`, falls back to `MemTotal`, divides by 1.5 GB and clamps to
`1..=256`; returns 1 when unavailable. `ZZ_CODEGEN_JOBS` still overrides.

## Failure Handling

Missing/corrupt/stale prebuilt entries are silently ignored and fall
through to cache/source compile. `--check` reports stale or hash-mismatch
with repair instructions. Tier 1 is read-only; existing cache lock/atomic
publish remains unchanged for tiers 2/3.

## Expected Result

Cold `zz build -p hello.zz` drops from ~11.2 s to ~1.5 s (frontend ~0.8 s,
program compile ~0.4 s, link ~0.2 s). Warm builds and runtime semantics are
unchanged.
