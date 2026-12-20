//! Cross-module function inlining: VM and AOT must agree when a small pure
//! function imported from another module is inlined at the call site.
//!
//! The batch sandbox is flat and only allows `std.*` imports, so this
//! multi-file case lives here instead of `batch_lists.rs`.

use std::path::Path;
use std::process::{Command, Stdio};

mod support;

fn run_zz(args: &[&str], cwd: &Path) -> (i32, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_zz"));
    cmd.args(args)
        .env("ZZ_RUN_CACHE", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .current_dir(cwd);
    let output = cmd.output().expect("run zz");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).to_string(),
        String::from_utf8_lossy(&output.stderr).to_string(),
    )
}

// Two files: a lib module exporting a small pure function, and main calling it.
const LIB: &str = "lib.zz";
const MAIN: &str = "main.zz";
const LIB_SRC: &str = "pub func add(a: int, b: int) -> int {\n    return a + b;\n}\n";
const MAIN_SRC: &str = "import lib\nfunc main() {\n    println(lib.add(3, 4));\n}\n";
// Multi-statement body with if/return — phase 2 inline.
const CLAMP_LIB: &str =
    "pub func clamp(v: int, lo: int, hi: int) -> int {\n    r := v\n    if v < lo { r = lo }\n    if v > hi { r = hi }\n    return r\n}\n";
const CLAMP_MAIN: &str =
    "import lib\nfunc main() {\n    println(lib.clamp(5, 10, 20))\n    println(lib.clamp(15, 10, 20))\n    println(lib.clamp(25, 10, 20))\n}\n";

fn write_project(root: &Path) {
    std::fs::write(root.join(LIB), LIB_SRC).unwrap();
    std::fs::write(root.join(MAIN), MAIN_SRC).unwrap();
}

fn write_clamp_project(root: &Path) {
    std::fs::write(root.join(LIB), CLAMP_LIB).unwrap();
    std::fs::write(root.join(MAIN), CLAMP_MAIN).unwrap();
}

#[test]
fn cross_module_inline_vm_and_aot_agree() {
    if support::native_unsupported() {
        eprintln!("skip: native backend unsupported on Windows (ZZ_SKIP_NATIVE=1)");
        return;
    }
    let dir = std::env::temp_dir().join(format!("zz_cross_module_inline_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    write_project(&dir);

    let (vm_code, vm_stdout, vm_stderr) = run_zz(&["run", MAIN], &dir);
    assert_eq!(vm_code, 0, "vm run failed:\n{vm_stderr}");
    assert_eq!(vm_stdout, "7\n", "vm stdout mismatch:\n{vm_stdout}");

    let out_dir = dir.join("aot_out");
    let (aot_code, aot_stdout, aot_stderr) = run_zz(
        &["run", "--native", MAIN, "-o", out_dir.to_str().unwrap()],
        &dir,
    );
    assert_eq!(aot_code, 0, "aot run failed:\n{aot_stderr}");
    assert_eq!(aot_stdout, "7\n", "aot stdout mismatch:\n{aot_stdout}");
    assert_eq!(vm_stdout, aot_stdout, "vm/aot output diverged");
}

#[test]
fn cross_module_inline_multi_stmt_vm_and_aot_agree() {
    if support::native_unsupported() {
        eprintln!("skip: native backend unsupported on Windows (ZZ_SKIP_NATIVE=1)");
        return;
    }
    let dir = std::env::temp_dir().join(format!(
        "zz_cross_module_inline_multi_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    write_clamp_project(&dir);

    let (vm_code, vm_stdout, vm_stderr) = run_zz(&["run", MAIN], &dir);
    assert_eq!(vm_code, 0, "vm run failed:\n{vm_stderr}");
    assert_eq!(
        vm_stdout, "10\n15\n20\n",
        "vm stdout mismatch:\n{vm_stdout}"
    );

    let out_dir = dir.join("aot_out");
    let (aot_code, aot_stdout, aot_stderr) = run_zz(
        &["run", "--native", MAIN, "-o", out_dir.to_str().unwrap()],
        &dir,
    );
    assert_eq!(aot_code, 0, "aot run failed:\n{aot_stderr}");
    assert_eq!(
        aot_stdout, "10\n15\n20\n",
        "aot stdout mismatch:\n{aot_stdout}"
    );
    assert_eq!(vm_stdout, aot_stdout, "vm/aot output diverged");
}
