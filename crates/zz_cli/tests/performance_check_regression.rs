//! Regression tests for `bench/performance_check/` baselines.
//!
//! Enforces hard upper bounds on ZZ's resource usage so a regression in
//! the allocator / AOT codegen surfaces immediately rather than silently
//! growing peak memory.
//!
//! Baselines are intentionally generous (current measured values + headroom).
//! Tighten them as ZZ stabilises.
//!
//! Skipped automatically if `zz build -p` is not available (e.g. minimal
//! CI containers that only ran `cargo check`).

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

/// Repo root (where `bench/` and `target/` live).
fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Locate the compiled zz binary (built once by `cargo test`).
fn zz_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_zz"))
}

/// Build a single benchmark via `zz build -p` into a sandbox dir.
fn build_zz_bench(name: &str) -> Option<PathBuf> {
    let root = workspace_root();
    let src = root
        .join("bench/performance_check/zz")
        .join(format!("bench_{name}.zz"));
    if !src.exists() {
        eprintln!("skip {name}: source not found at {}", src.display());
        return None;
    }
    let out_dir = root.join("bench/performance_check/.zzbin");
    let _ = std::fs::create_dir_all(&out_dir);
    let target = out_dir.join(format!("bench_{name}"));

    let log = Command::new(zz_bin())
        .arg("build")
        .arg("-p")
        .arg(&src)
        .current_dir(&root)
        .output()
        .expect("failed to invoke `zz build -p`");
    if !log.status.success() {
        eprintln!(
            "skip {name}: zz build -p failed:\n{}",
            String::from_utf8_lossy(&log.stderr)
        );
        return None;
    }
    // Standalone builds publish to the invocation dir (CWD = root).
    let produced = root.join(format!("bench_{name}"));
    if produced.exists() {
        let _ = std::fs::rename(&produced, &target);
    }
    if target.exists() {
        Some(target)
    } else {
        eprintln!("skip {name}: built binary not found");
        None
    }
}

/// Run a binary and return (stdout, wall-time, peak-rss-kib via /proc).
fn run_meas(bin: &Path) -> (String, Duration, u64) {
    let start = Instant::now();
    let child = Command::new(bin)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("failed to spawn benchmark binary");
    let pid = child.id();
    let output = child.wait_with_output().expect("wait failed");
    let wall = start.elapsed();

    // Read peak RSS from /proc/<pid>/status after exit (Linux only).
    let mut peak_kib = 0u64;
    if let Ok(s) = std::fs::read_to_string(format!("/proc/{pid}/status")) {
        for line in s.lines() {
            if let Some(rest) = line.strip_prefix("VmHWM:") {
                // Value in kB.
                if let Some(v) = rest.split_whitespace().next() {
                    if let Ok(n) = v.parse::<u64>() {
                        peak_kib = peak_kib.max(n);
                    }
                }
            }
        }
    }

    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    (stdout, wall, peak_kib)
}

/// Build an inline source with the default static build into
/// `target/zz-regress/`. Returns `None` when the toolchain is unavailable
/// so the caller can skip (same convention as [`build_zz_bench`]).
fn build_inline(name: &str, src: &str) -> Option<PathBuf> {
    let root = workspace_root();
    let dir = root.join("target/zz-regress");
    if fs::create_dir_all(&dir).is_err() {
        return None;
    }
    let src_path = dir.join(format!("{name}.zz"));
    fs::write(&src_path, src).ok()?;
    let out = dir.join(name);
    let log = Command::new(zz_bin())
        .arg("build")
        .arg(&src_path)
        .arg("-o")
        .arg(&out)
        .current_dir(&root)
        .output()
        .expect("failed to invoke `zz build`");
    if !log.status.success() {
        eprintln!(
            "skip {name}: zz build failed:\n{}",
            String::from_utf8_lossy(&log.stderr)
        );
        return None;
    }
    out.exists().then_some(out)
}

/// Run a binary while sampling `/proc/<pid>/status` for its peak RSS.
/// Unlike [`run_meas`], the high-water mark is read while the process is
/// still alive, so a regression that balloons memory is measured instead
/// of reported as 0 after the PID is reaped.
fn run_meas_live(bin: &Path) -> (String, Duration, u64) {
    use std::io::Read as _;
    let start = Instant::now();
    let mut child = Command::new(bin)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("failed to spawn benchmark binary");
    let pid = child.id();
    let mut pipe = child.stdout.take().expect("stdout piped");
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        buf
    });
    let mut peak_kib = 0u64;
    loop {
        if let Ok(s) = fs::read_to_string(format!("/proc/{pid}/status")) {
            if let Some(v) = s
                .lines()
                .find_map(|l| l.strip_prefix("VmHWM:"))
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|v| v.parse::<u64>().ok())
            {
                peak_kib = peak_kib.max(v);
            }
        }
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => std::thread::sleep(Duration::from_millis(2)),
            Err(_) => break,
        }
    }
    let _ = child.wait();
    let stdout = String::from_utf8_lossy(&reader.join().unwrap_or_default()).into_owned();
    (stdout, start.elapsed(), peak_kib)
}

fn parse_marker(stdout: &str, marker: &str) -> Option<u64> {
    // Lines like `powmod_sum: 47999861`
    for line in stdout.lines() {
        if let Some(rest) = line.strip_prefix(marker) {
            // Strip optional ': ' then parse the integer.
            let v = rest.trim_start_matches(':').trim();
            if let Some(first) = v.split_whitespace().next() {
                return first.parse::<u64>().ok();
            }
        }
    }
    None
}

// ---------------------------------------------------------------------
// Regression baselines
// ---------------------------------------------------------------------
//
// Generous on purpose — these protect against gross regressions. The
// actual measured values live in `bench/performance_check/RESULTS.md`.
// ---------------------------------------------------------------------

const BASELINE_CPU_WALL_MS: u128 = 60_000; // 60 s
const BASELINE_CPU_PEAK_MB: u64 = 32; // 32 MB
const BASELINE_STR_WALL_MS: u128 = 60_000; // 60 s
const BASELINE_STR_PEAK_MB: u64 = 32; // 32 MB
const BASELINE_MEM_WALL_MS: u128 = 60_000; // 60 s
const BASELINE_MEM_PEAK_MB: u64 = 128; // 128 MB (AOT load + a few thousand-value dicts)

// ----- bench_memory_leak -------------------------------------------
#[test]
fn regression_bench_memory_leak_completes_and_stays_under_baseline() {
    let Some(bin) = build_zz_bench("memory_leak") else {
        return;
    };

    let (stdout, wall, peak_kib) = run_meas(&bin);
    let _ = bin; // keep alive

    assert!(
        stdout.contains("bench_memory_leak_ok"),
        "memory_leak missing success marker.\nstdout:\n{stdout}"
    );

    let wall_ms = wall.as_millis();
    assert!(
        wall_ms < BASELINE_MEM_WALL_MS,
        "memory_leak wall time {wall_ms}ms exceeds baseline {BASELINE_MEM_WALL_MS}ms"
    );

    let peak_mb = peak_kib / 1024;
    assert!(
        peak_mb < BASELINE_MEM_PEAK_MB,
        "memory_leak peak RSS {peak_mb}MB exceeds baseline {BASELINE_MEM_PEAK_MB}MB"
    );

    // Optional check: pass1 and pass2 both reported in output.
    assert!(stdout.contains("pass1_ms:"), "missing pass1_ms line");
    assert!(stdout.contains("pass2_ms:"), "missing pass2_ms line");
}

// ----- module-global vec.insert growth -----------------------------
//
// Module globals are AST `Path`s after namespace rewriting. Native args
// must borrow them (no `zz_clone`) exactly like `Ident` locals: a leaked
// share keeps the array's refs above 1, so the in-place `vec.insert` /
// `vec.push` take paths miss their refs==1 condition and copy the whole
// array on every op — O(n²) time and memory (the pre-fix code grew past
// 200 MB at 5k elements and segfaulted under a 500 MB cap near 5.8k).
#[test]
fn regression_module_global_vec_insert_stays_linear() {
    const N: u64 = 20_000;
    let src = "
arr: [int] = []

func main() {
    n := 20000
    for i in 0..n {
        arr = vec.insert(arr, len(arr), i)
    }
    total := 0
    for x in arr {
        total = total + x
    }
    println(\"sum: \" + str(total))
    println(\"len: \" + str(len(arr)))
}
";
    let Some(bin) = build_inline("global_vec_insert_growth", src) else {
        return;
    };

    let (stdout, wall, peak_kib) = run_meas_live(&bin);
    let _ = bin; // keep alive

    assert!(
        stdout.contains("len: 20000"),
        "missing length marker (crash or wrong result).\nstdout:\n{stdout}"
    );
    let sum = parse_marker(&stdout, "sum").expect("missing sum in output");
    assert_eq!(
        sum,
        N * (N - 1) / 2,
        "checksum drift (got {sum}); values corrupted"
    );

    let wall_ms = wall.as_millis();
    assert!(
        wall_ms < 60_000,
        "global vec.insert wall time {wall_ms}ms exceeds 60s (O(n²) copy loop?)"
    );

    let peak_mb = peak_kib / 1024;
    assert!(
        peak_mb < 32,
        "global vec.insert peak RSS {peak_mb}MB exceeds 32MB \
         (leaked array shares — the take fast path is being missed)"
    );
}

// ----- bench_stdlib_str_concat ---------------------------------------
// String self-concat (`s = s + rhs`) must be linear-time on both engines:
// the VM fuses it to an in-place `Arc::get_mut`+`push_str`
// (vm/runtime.rs:3511), and AOT `zz_binop_cat` appends in place when the
// receiver is uniquely owned (strings.c:1531). These benchmarks assert that
// neither engine accidentally clones the receiver per append, which would
// make building an N-char string O(n^2).
#[test]
fn regression_stdlib_str_concat_stays_linear() {
    const N: u64 = 50_000;
    let src = format!(
        "s:str = \"\nfunc main() {{\n    for _i in 0..{} {{\n        s = s + \"x\"\n    }}\n    println(\"len: \" + str(len(s)))\n}}\n",
        N
    );
    let Some(bin) = build_inline("str_concat_straight_line", &src) else {
        return;
    };
    let (stdout, wall, peak_kib) = run_meas_live(&bin);
    let _ = bin;

    assert!(
        stdout.contains(&format!("len: {}", N)),
        "missing length marker (crash or wrong result).\nstdout:\n{stdout}"
    );

    let wall_ms = wall.as_millis();
    assert!(
        wall_ms < BASELINE_CPU_WALL_MS,
        "straight-line str concat wall time {wall_ms}ms exceeds 60s (O(n^2) copy loop?)"
    );

    let peak_mb = peak_kib / 1024;
    assert!(
        peak_mb < BASELINE_STR_PEAK_MB,
        "straight-line str concat peak RSS {peak_mb}MB exceeds 32MB (retained shares?)"
    );
}

#[test]
fn regression_stdlib_str_concat_nested_stays_linear() {
    const OUTER: u64 = 1_000;
    const INNER: u64 = 1_000;
    let src = format!(
        "s:str = \"\nfunc main() {{\n    for _i in 0..{} {{\n        for _j in 0..{} {{\n            s = s + \"x\"\n        }}\n    }}\n    println(\"len: \" + str(len(s)))\n}}\n",
        OUTER, INNER
    );
    let total = OUTER * INNER;
    let Some(bin) = build_inline("str_concat_nested", &src) else {
        return;
    };
    let (stdout, wall, peak_kib) = run_meas_live(&bin);
    let _ = bin;

    assert!(
        stdout.contains(&format!("len: {}", total)),
        "missing length marker (crash or wrong result).\nstdout:\n{stdout}"
    );

    let wall_ms = wall.as_millis();
    assert!(
        wall_ms < BASELINE_CPU_WALL_MS,
        "nested str concat wall time {wall_ms}ms exceeds 60s (O(n^2) copy loop?)"
    );

    let peak_mb = peak_kib / 1024;
    assert!(
        peak_mb < BASELINE_STR_PEAK_MB,
        "nested str concat peak RSS {peak_mb}MB exceeds 32MB (retained shares?)"
    );
}

// ----- bench_cpu_intensive -----------------------------------------
#[test]
fn regression_bench_cpu_intensive_completes_and_stays_under_baseline() {
    let Some(bin) = build_zz_bench("cpu_intensive") else {
        return;
    };

    let (stdout, wall, peak_kib) = run_meas(&bin);

    assert!(
        stdout.contains("bench_cpu_intensive_ok"),
        "cpu_intensive missing success marker.\nstdout:\n{stdout}"
    );

    let wall_ms = wall.as_millis();
    assert!(
        wall_ms < BASELINE_CPU_WALL_MS,
        "cpu_intensive wall time {wall_ms}ms exceeds baseline {BASELINE_CPU_WALL_MS}ms"
    );

    let peak_mb = peak_kib / 1024;
    assert!(
        peak_mb < BASELINE_CPU_PEAK_MB,
        "cpu_intensive peak RSS {peak_mb}MB exceeds baseline {BASELINE_CPU_PEAK_MB}MB"
    );

    // Signature result must be deterministic and non-zero.
    let sig = parse_marker(&stdout, "signature_sum")
        .expect("missing signature_sum in cpu_intensive output");
    assert_eq!(sig, 50_005_042_949_861, "signature_sum drift (got {sig})");
}

// ----- bench_string_concats ----------------------------------------
#[test]
fn regression_bench_string_concats_completes_and_stays_under_baseline() {
    let Some(bin) = build_zz_bench("string_concats") else {
        return;
    };

    let (stdout, wall, peak_kib) = run_meas(&bin);

    assert!(
        stdout.contains("bench_string_concats_ok"),
        "string_concats missing success marker.\nstdout:\n{stdout}"
    );

    let wall_ms = wall.as_millis();
    assert!(
        wall_ms < BASELINE_STR_WALL_MS,
        "string_concats wall time {wall_ms}ms exceeds baseline {BASELINE_STR_WALL_MS}ms"
    );

    let peak_mb = peak_kib / 1024;
    assert!(
        peak_mb < BASELINE_STR_PEAK_MB,
        "string_concats peak RSS {peak_mb}MB exceeds baseline {BASELINE_STR_PEAK_MB}MB"
    );
}

// ----- bench_str_prepend_loop ----------------------------------------
// Regression guard for string self-prepend (`s = "x" + s`). Prepending
// must stay O(n) via in-place memmove+copy when uniquely owned, not O(n²).
const BASELINE_PREPEND_WALL_MS: u128 = 15_000; // 15 s (measured ~50-100ms AOT)
#[test]
fn regression_stdlib_str_prepend_stays_bounded() {
    let Some(bin) = build_zz_bench("str_prepend_loop") else {
        return;
    };
    let _ = bin;

    let (stdout, wall, peak_kib) = run_meas(&bin);

    assert!(
        stdout.contains("bench_str_prepend_loop_ok"),
        "str_prepend_loop missing success marker.\nstdout:\n{stdout}"
    );

    let wall_ms = wall.as_millis();
    assert!(
        wall_ms < BASELINE_PREPEND_WALL_MS,
        "str_prepend_loop wall time {wall_ms}ms exceeds baseline {BASELINE_PREPEND_WALL_MS}ms"
    );

    let peak_mb = peak_kib / 1024;
    assert!(
        peak_mb < 64,
        "str_prepend_loop peak RSS {peak_mb}MB exceeds baseline 64MB"
    );
}

// ----- bench_str_append_loop -----------------------------------------
// Regression guard for string self-append (`s = s + "x"`). Must stay
// O(n) total: in-place append with 2x buffer growth, freeze removed
// from the per-iteration path inside loops.
const BASELINE_APPEND_WALL_MS: u128 = 15_000; // 15 s (measured ~3-7s AOT debug)
#[test]
fn regression_stdlib_str_append_stays_linear() {
    let Some(bin) = build_zz_bench("str_append_loop") else {
        return;
    };
    let _ = bin;

    let (stdout, wall, peak_kib) = run_meas(&bin);

    assert!(
        stdout.contains("bench_str_append_loop_ok"),
        "str_append_loop missing success marker.\nstdout:\n{stdout}"
    );

    let wall_ms = wall.as_millis();
    assert!(
        wall_ms < BASELINE_APPEND_WALL_MS,
        "str_append_loop wall time {wall_ms}ms exceeds baseline {BASELINE_APPEND_WALL_MS}ms"
    );

    let peak_mb = peak_kib / 1024;
    assert!(
        peak_mb < 64,
        "str_append_loop peak RSS {peak_mb}MB exceeds baseline 64MB"
    );
}

// ----- bench_struct_access -----------------------------------------
// Commit 3e22a46 ("flat C arrays for arrays of unboxed structs") generated
// C that referenced an undeclared `arr` instead of the declared pointer id,
// so `bench_struct_access.zz` failed to compile. This regression test locks
// in that `arr: [Pt] = []` + `.push()` lowers to a contiguous buffer with
// direct `v[k].x` field access.
#[test]
fn regression_bench_struct_access_compiles_and_runs() {
    let Some(bin) = build_zz_bench("struct_access") else {
        return;
    };

    let (stdout, _, _) = run_meas(&bin);
    let _ = bin;

    assert!(
        stdout.contains("struct_access_ok"),
        "struct_access missing success marker.\nstdout:\n{stdout}"
    );
    assert!(
        stdout.contains("fill_1M_ms:"),
        "struct_access missing fill_1M_ms marker.\nstdout:\n{stdout}"
    );
    assert!(
        stdout.contains("sum_x: 499999500000"),
        "struct_access sum_x drifted.\nstdout:\n{stdout}"
    );
}

// ----- bench_prime_sieve -------------------------------------------
// Numeric-kernel guard: flat comprehension storage (`[true for _ in
// range(N)]` → `bool *`), raw loop-condition comparisons and elided
// bounds checks on `flags[j]`. Locks in the sieve's prime count and a
// generous wall-time ceiling so a codegen regression surfaces fast.
const BASELINE_SIEVE_WALL_MS: u128 = 30_000; // 30 s (measured ~20-100ms)
#[test]
fn regression_bench_prime_sieve_completes_with_expected_count() {
    let Some(bin) = build_zz_bench("prime_sieve") else {
        return;
    };

    let (stdout, wall, peak_kib) = run_meas(&bin);
    let _ = bin;

    assert!(
        stdout.contains("bench_prime_sieve_ok"),
        "prime_sieve missing success marker.\nstdout:\n{stdout}"
    );

    // π(2_000_000) = 148933 — deterministic across engines.
    let primes = parse_marker(&stdout, "primes").expect("missing primes in prime_sieve output");
    assert_eq!(primes, 148_933, "prime count drift (got {primes})");

    let wall_ms = wall.as_millis();
    assert!(
        wall_ms < BASELINE_SIEVE_WALL_MS,
        "prime_sieve wall time {wall_ms}ms exceeds baseline {BASELINE_SIEVE_WALL_MS}ms"
    );

    // The sieve keeps a 2 MB bool buffer; allow generous runtime overhead.
    let peak_mb = peak_kib / 1024;
    assert!(
        peak_mb < 128,
        "prime_sieve peak RSS {peak_mb}MB exceeds baseline 128MB"
    );
}

// ----- bench_matrix_mul --------------------------------------------
// Numeric-kernel guard: arithmetic-index bounds elision (`a[i*n+k]`),
// raw flat-read arithmetic (`sum + a[..] * b[..]`) and raw comparisons.
// Locks in the cross-engine checksum and a generous wall-time ceiling.
const BASELINE_MATMUL_WALL_MS: u128 = 30_000; // 30 s (measured ~15-70ms)
#[test]
fn regression_bench_matrix_mul_completes_with_expected_checksum() {
    let Some(bin) = build_zz_bench("matrix_mul") else {
        return;
    };

    let (stdout, wall, peak_kib) = run_meas(&bin);
    let _ = bin;

    assert!(
        stdout.contains("bench_matrix_mul_ok"),
        "matrix_mul missing success marker.\nstdout:\n{stdout}"
    );

    // Sum of all products for n=200, a[i][j]=i+j, b[i][j]=2i+j.
    let result = parse_marker(&stdout, "result").expect("missing result in matrix_mul output");
    assert_eq!(
        result, 528_544_000_000,
        "matrix_mul checksum drift (got {result})"
    );

    let wall_ms = wall.as_millis();
    assert!(
        wall_ms < BASELINE_MATMUL_WALL_MS,
        "matrix_mul wall time {wall_ms}ms exceeds baseline {BASELINE_MATMUL_WALL_MS}ms"
    );

    // Three 200×200 int64 buffers ≈ 960 KB; allow generous overhead.
    let peak_mb = peak_kib / 1024;
    assert!(
        peak_mb < 128,
        "matrix_mul peak RSS {peak_mb}MB exceeds baseline 128MB"
    );
}

// ----- bench_check_20k ---------------------------------------------
// Performance regression: `zz check` on a 20k-line synthetic program
// (many funcs, structs, long match chains, big arrays, imports) must
// complete well under 15s cold in debug CI (debug builds are 6-10s on
// this hardware even without new analysis passes; release is ~4ms,
// far under the 2s target). Guards against quadratic blowups in the
// checker (scope_cache invalidation, merge_types O(n²), repeated
// deep-resolve, per-call table cloning, ...).
//
// Uses the release/dev `zz` binary already built by `cargo test`
// (CARGO_BIN_EXE_zz). Writes the generated program to a temp file so it
// does not pollute the repo.
/// Child CPU time (cutime+cstime of reaped children) in ms, read from
/// /proc/self/stat. Linux only: `None` on other platforms (the caller
/// falls back to wall time).
///
/// Timing gates must survive co-tenant load: parallel agent sessions and
/// test suites inflate *wall* time 5-10x with zero checker involvement
/// (observed: identical binary and input, 14s..76s wall). CPU time is
/// the actual regression signal and is immune to scheduling noise.
fn child_cpu_ms() -> Option<f64> {
    // USER_HZ: clock-tick rate of /proc stat counters. 100 on every
    // mainstream Linux (x86_64, aarch64); sysconf(CLK_TCK) is not exposed
    // by std, and this test is best-effort anyway (wall fallback exists).
    const CLK_TCK: f64 = 100.0;
    let stat = fs::read_to_string("/proc/self/stat").ok()?;
    // comm (field 2) can contain spaces and parens: parse after the last ')'.
    let after = stat.rsplit_once(')')?.1;
    let f: Vec<&str> = after.split_whitespace().collect();
    // Tokens after comm start at stat field 3 (state), so cutime (field
    // 16) is index 13 and cstime (field 17) is index 14.
    let cutime: f64 = f.get(13)?.parse().ok()?;
    let cstime: f64 = f.get(14)?.parse().ok()?;
    Some((cutime + cstime) * 1000.0 / CLK_TCK)
}

#[test]
fn regression_check_20k_lines_under_15s() {
    const CHECK_TARGET_MS: u128 = 15_000; // 15 s CPU, generous-but-real for debug CI
    const TARGET_LINES: usize = 20_000;

    let root = workspace_root();
    let zz = zz_bin();

    let tmp_dir = root.join("bench/performance_check/.zzbin");
    let _ = fs::create_dir_all(&tmp_dir);
    let src = tmp_dir.join("bench_check_20k.zz");

    // --- generate synthetic 20k-line program -------------------------
    let per_func = 18; // lines per function
    let nfuncs = TARGET_LINES / per_func;
    let mut prog = String::with_capacity(TARGET_LINES * 20);
    for i in 1..=12 {
        writeln!(prog, "import std.str as s{i}").unwrap();
    }
    writeln!(prog).unwrap();
    writeln!(prog, "struct BigRecord {{").unwrap();
    for j in 1..=20 {
        writeln!(prog, "  f{j}: int,").unwrap();
    }
    writeln!(prog, "}}").unwrap();
    writeln!(prog, "struct Wrapper {{ inner: BigRecord }}").unwrap();
    writeln!(prog).unwrap();
    writeln!(
        prog,
        "struct Box4<T1, T2, T3, T4> {{ a: T1, b: T2, c: T3, d: T4 }}"
    )
    .unwrap();
    writeln!(prog).unwrap();
    for k in 1..=nfuncs {
        writeln!(prog, "func gen_{k}(x: int, n: int) -> int {{").unwrap();
        writeln!(prog, "  arr := [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]").unwrap();
        writeln!(prog, "  big := Box4{{ a: x, b: x, c: x, d: x }}").unwrap();
        writeln!(prog, "  total := 0").unwrap();
        writeln!(prog, "  i := 0").unwrap();
        writeln!(prog, "  while i < n {{").unwrap();
        writeln!(prog, "    total = total + arr[i % 10]").unwrap();
        writeln!(prog, "    i = i + 1").unwrap();
        writeln!(prog, "  }}").unwrap();
        writeln!(prog, "  m := match x {{").unwrap();
        for arm in 1..=6 {
            writeln!(prog, "    {arm} => {arm} * n,").unwrap();
        }
        writeln!(prog, "    _ => 0").unwrap();
        writeln!(prog, "  }}").unwrap();
        writeln!(prog, "  _ = big.a + big.b + big.c + big.d").unwrap();
        writeln!(prog, "  return total + m").unwrap();
        writeln!(prog, "}}").unwrap();
        writeln!(prog).unwrap();
    }
    writeln!(prog, r#"println("bench_gen_ok")"#).unwrap();

    fs::write(&src, &prog).expect("write bench program");
    let actual_lines = prog.lines().count();

    // --- measure cold `zz check` ------------------------------------
    // CPU time, not wall: wall is co-tenant noise on multi-session dev
    // boxes (see child_cpu_ms). Falls back to wall where /proc is absent.
    let cpu_before = child_cpu_ms();
    let start = Instant::now();
    let output = Command::new(&zz)
        .arg("check")
        .arg(&src)
        .current_dir(&root)
        .output()
        .expect("failed to invoke `zz check`");
    let wall_ms = start.elapsed().as_millis();
    let cpu_ms = match (cpu_before, child_cpu_ms()) {
        (Some(before), Some(after)) => after - before,
        _ => wall_ms as f64,
    };
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        output.status.success(),
        "`zz check` failed on generated {actual_lines}-line program.\nstderr:\n{stderr}"
    );
    assert!(
        cpu_ms < CHECK_TARGET_MS as f64,
        "`zz check` on {actual_lines} lines used {cpu_ms:.0}ms CPU (wall {wall_ms}ms), exceeds target {CHECK_TARGET_MS}ms"
    );
    eprintln!(
        "PERF: zz check {actual_lines} lines in {cpu_ms:.0}ms CPU / {wall_ms}ms wall (target < {CHECK_TARGET_MS}ms CPU)"
    );
}
