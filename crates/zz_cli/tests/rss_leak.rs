//! RSS leak gate: AOT binaries must not grow without bound when loop
//! bodies allocate and drop. Complements the ASan leg, which runs with
//! `detect_leaks=0` (range boxes are immortal by design, #254) and is
//! therefore blind to genuine leaks in new emitter code.
//!
//! Method: build a churn program (2000 outer iterations, each building
//! then dropping a 100-element array) with `--dynamic` on the HIR backend
//! and run it under `ulimit -v` (address-space cap) + `timeout`.
//! Steady-state use is KBs; the cap is 512MB, so only unbounded growth
//! trips it (the kernel kills past the cap → nonzero exit → failure).
//! Stdout must still match exactly (correctness and leak-freedom in
//! one gate).
//!
//! Unix-only: the cap is applied with `ulimit -v` under bash, which MSYS
//! bash on Windows does not implement.
#![cfg(unix)]

use std::path::PathBuf;
use std::process::Command;

fn zz_bin() -> PathBuf {
    // `CARGO_BIN_EXE_zz` is the built binary for this test run and
    // carries the platform executable suffix (`zz.exe` on Windows).
    PathBuf::from(env!("CARGO_BIN_EXE_zz"))
}

fn require_native() -> bool {
    if std::env::var("ZZ_SKIP_NATIVE").is_ok() {
        eprintln!("skip: native backend unsupported (ZZ_SKIP_NATIVE=1)");
        return false;
    }
    // Address-space caps need bash + ulimit (Linux CI and dev boxes).
    if cfg!(not(target_os = "linux")) {
        eprintln!("skip: RSS cap needs Linux ulimit");
        return false;
    }
    true
}

// 2000 generations x 100 pushes; steady-state holds one 100-element
// array (~2KB). Expected sum: 2000 * 100. The inner size only sets
// steady-state; the outer count sets leak generations, so a small
// inner loop keeps the gate fast without losing detection power.
// Builds use `--dynamic` (-O0, no LTO): refcount bugs reproduce
// identically without optimization (the sweep UAF was found in a
// `--dynamic` ASan build), and dev builds take seconds where `-p`
// ThinLTO builds took minutes on a cold cache.
const CHURN: &str = r#"
import std.vec

func main() {
    s := 0
    for r in 0..2000 {
        a := []
        for i in 0..100 {
            a = vec.push(a, i % 97)
        }
        s = s + len(a)
    }
    println(s)
}
"#;

const EXPECTED: &str = "200000\n";
// 512MB address-space cap: ~3000x steady-state. Only a per-iteration
// leak (the old loop-result placeholder class, or a new emitter leak)
// can reach it in 2000 generations.
const CAP_KB: &str = "524288";

fn build(dir: &std::path::Path) {
    let f = dir.join("churn.zz");
    std::fs::write(&f, CHURN).unwrap();
    let args = vec!["build", "--dynamic", f.to_str().unwrap()];
    // Bound the build itself: a wedged toolchain (stale cache lock,
    // OOM-thrash) must fail loudly, never hang the suite forever.
    // `timeout` maps the kill to exit 124, caught by the assert below.
    let mut cmd: Vec<std::ffi::OsString> = vec!["timeout".into(), "600".into(), zz_bin().into()];
    for a in &args {
        cmd.push(a.into());
    }
    let out = Command::new(&cmd[0])
        .args(&cmd[1..])
        .current_dir(dir)
        .output()
        .expect("timeout+zz should run");
    assert_eq!(
        out.status.code().unwrap_or(-1),
        0,
        "build failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn run_capped(dir: &std::path::Path) -> (i32, String) {
    let bin = dir.join("churn");
    assert!(bin.exists(), "churn binary missing");
    // `ulimit -v` applies to the shell's children; exec replaces the
    // shell so the cap binds exactly the test binary. `timeout` bounds
    // a genuine hang (a leak dies fast at the cap): fail loudly in
    // minutes instead of wedging CI until the 6-hour kill.
    let script = format!("ulimit -v {CAP_KB}; exec timeout 240 \"{}\"", bin.display());
    let out = Command::new("bash")
        .args(["-c", script.as_str()])
        .output()
        .expect("bash should run");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
    )
}

#[test]
fn rss_no_unbounded_growth() {
    if !require_native() {
        return;
    }
    let root = std::env::temp_dir().join(format!("zz-rss-{}", std::process::id()));
    let dir = root.join("churn");
    std::fs::create_dir_all(&dir).unwrap();
    build(&dir);
    let (code, stdout) = run_capped(&dir);
    assert_eq!(
        code, 0,
        "exited {code} under a 512MB address-space cap (leak?)"
    );
    assert_eq!(
        stdout, EXPECTED,
        "wrong sum (correctness broke under the cap): {stdout:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}
