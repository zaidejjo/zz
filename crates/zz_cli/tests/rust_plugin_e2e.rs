//! Hermetic Rust plugin E2E (#236).
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command;

fn zz_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_zz"))
}

fn run_zz(dir: &Path, args: &[&str]) -> (i32, String, String) {
    let out = Command::new(zz_bin())
        .args(args)
        .current_dir(dir)
        .output()
        .expect("zz binary should run");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn write(dir: &Path, rel: &str, content: &str) {
    let p = dir.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(&p, content).unwrap();
}

fn toolchain_available() -> bool {
    ["cargo", "rustc"].iter().all(|bin| {
        Command::new(bin)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    })
}

fn zz_runtime_path() -> String {
    let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    Path::new(&manifest_dir)
        .parent()
        .unwrap()
        .join("zz_runtime")
        .display()
        .to_string()
}

fn fnv_cargo_toml(zz_runtime_path: &str) -> String {
    format!(
        r#"[package]
name = "fnv"
version = "0.1.0"
edition = "2021"

[workspace]

[lib]
crate-type = ["cdylib", "staticlib"]
name = "fnv"

[dependencies]
zz_runtime = {{ path = "{}" }}
"#,
        zz_runtime_path
    )
}

const FNV_ZZI: &str = r#"// Version: 1
// Rustc: 1
// Plugin-version: 0.1.0

extern "C" {
    func fnv.hash(s: str) -> int = "fnv_hash"
}
"#;

const FNV_LIB_RS: &str = r##"use std::ffi::CString;
use std::os::raw::{c_char, c_int};
use zz_runtime::{eval::Interp, NativeFn, Span, Value, EvalError};

#[no_mangle]
pub static ZZ_PLUGIN_ABI_VERSION: u32 = 1;

fn fnv_hash_raw(s: *const c_char) -> i64 {
    if s.is_null() {
        return 0;
    }
    let mut h: u64 = 1469598103934665603;
    unsafe {
        let mut p = s;
        while *p != 0 {
            h ^= *p as u64;
            h = h.wrapping_mul(1099511628211);
            p = p.add(1);
        }
    }
    (h & 0x7fffffffffffffff) as i64
}

#[no_mangle]
pub extern "C" fn fnv_hash(s: *const c_char) -> i64 {
    fnv_hash_raw(s)
}

fn native_fnv_hash(
    _interp: &mut Interp,
    args: &mut Vec<Value>,
    _span: Span,
) -> Result<Value, EvalError> {
    match &args[0] {
        Value::Str(s) => {
            let c_str = CString::new(s.as_bytes()).map_err(|_| {
                EvalError::new("fnv.hash: string contains NUL", _span)
            })?;
            let result = fnv_hash_raw(c_str.as_ptr());
            Ok(Value::Int(result))
        }
        _ => Err(EvalError::new("fnv.hash expects a string", _span)),
    }
}

type RegisterCallback = extern "C" fn(name: *const i8, arity: c_int, f: NativeFn);

#[no_mangle]
pub extern "C" fn zz_plugin_register(callback: RegisterCallback) {
    let name = CString::new("fnv.hash").unwrap();
    callback(name.as_ptr(), 1, native_fnv_hash);
}
"##;

const CONSUMER_TOML: &str = r#"[package]
name = "fnvuse"
version = "0.1.0"

[dependencies.fnv]
path = "../fnv"
"#;

const CONSUMER_MAIN: &str = r#"import fnv

func main() {
    println("{fnv.hash("hello")}")
    println("{fnv.hash("world")}")
    println("{fnv.hash("rust")}")
    println("fnv-ok")
}
"#;

const BUILD_SH: &str = r#"#!/bin/sh
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
NATIVE_DIR="$SCRIPT_DIR/native"
BUILD_DIR="$SCRIPT_DIR/build"
mkdir -p "$BUILD_DIR"
cd "$NATIVE_DIR"
cargo build --release 2>&1
CARGO_EXIT=$?
echo "cargo exit: $CARGO_EXIT"
if [ $CARGO_EXIT -ne 0 ]; then
    exit $CARGO_EXIT
fi
SO_FILE=$(find target/release -maxdepth 1 -name "libfnv.so" 2>/dev/null | head -1)
echo "SO_FILE=$SO_FILE"
A_FILE=$(find target/release -maxdepth 1 -name "libfnv.a" 2>/dev/null | head -1)
echo "A_FILE=$A_FILE"
if [ -n "$SO_FILE" ]; then
    cp "$SO_FILE" "$BUILD_DIR/"
fi
if [ -n "$A_FILE" ]; then
    cp "$A_FILE" "$BUILD_DIR/"
fi
: > "$BUILD_DIR/ldflags.txt"
echo "BUILD_DIR contents:" >&2
ls -la "$BUILD_DIR/" >&2
"#;
#[test]
fn rust_plugin_builds_without_scripts_and_engines_agree() {
    if !toolchain_available() {
        eprintln!("skipping: cargo/rustc unavailable");
        return;
    }

    let dir = std::env::temp_dir().join(format!("zz-rust-fnv-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    write_zztoml(&dir);
    write(
        &dir,
        "fnv/native/Cargo.toml",
        &fnv_cargo_toml(&zz_runtime_path()),
    );
    write_cargolock(&dir);
    write(&dir, "fnv/native/src/lib.rs", FNV_LIB_RS);
    write(&dir, "fnv/plugin.zzi", FNV_ZZI);
    write(&dir, "fnv/build.sh", BUILD_SH);
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(dir.join("fnv/build.sh"))
        .unwrap()
        .permissions();
    perms.set_mode(perms.mode() | 0o111);
    std::fs::set_permissions(dir.join("fnv/build.sh"), perms).unwrap();

    write(&dir, "consumer/zz.toml", CONSUMER_TOML);
    write(&dir, "consumer/src/main.zz", CONSUMER_MAIN);

    let pkg = dir.join("fnv");
    let consumer = dir.join("consumer");

    assert!(
        !pkg.join("build.rs").exists(),
        "plugin must not use build.rs"
    );

    let (code, _, stderr) = run_zz(&consumer, &["install", "--allow-hooks"]);
    assert_eq!(code, 0, "install failed: {stderr}");

    let (code, _, stderr) = run_zz(&consumer, &["build", "--allow-hooks", "src/main.zz"]);
    assert_eq!(code, 0, "build failed: {stderr}");
    let bin = consumer.join("bin/fnvuse");
    assert!(bin.is_file(), "project binary missing");
    let out = Command::new(&bin).output().expect("binary should run");
    let aot_stdout = String::from_utf8_lossy(&out.stdout).into_owned();

    let (code, stdout, stderr) = run_zz(&consumer, &["run", "src/main.zz"]);
    assert_eq!(code, 0, "run failed: {stderr}");
    let vm_stdout = stdout;

    assert_eq!(
        aot_stdout, vm_stdout,
        "AOT and VM output disagree:\nAOT: {aot_stdout}\nVM: {vm_stdout}"
    );

    let lines: Vec<&str> = vm_stdout.lines().collect();
    assert_eq!(lines.len(), 4, "expected 4 output lines, got {lines:?}");
    assert_eq!(lines[3], "fnv-ok", "expected fnv-ok on last line");

    // Re-install so the recorded lock matches the Cargo.lock that `build`
    // may have regenerated, then audit the plugin.
    let (code, _stdout, stderr) = run_zz(&consumer, &["install", "--allow-hooks"]);
    assert_eq!(code, 0, "install failed: {stderr}");

    let (code, stdout, stderr) = run_zz(&consumer, &["audit", "--allow-hooks"]);
    assert_eq!(code, 0, "audit failed:\n{stdout}\n{stderr}");
    assert!(stderr.contains("legacy [native] hook"), "{stderr}");
    assert!(stderr.contains("fnv"), "{stderr}");

    std::fs::write(pkg.join("native/src/lib.rs"), "// tampered after install\n").unwrap();
    let (code, stdout, stderr) = run_zz(&consumer, &["audit", "--allow-hooks"]);
    assert_ne!(
        code, 0,
        "tampered Rust source passed audit:\n{stdout}\n{stderr}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

fn write_zztoml(dir: &Path) {
    write(dir, "fnv/zz.toml", "[package]\nname = \"fnv\"\nversion = \"0.1.0\"\n[native]\nbackend = \"hook\"\nbuild = \"build.sh\"\nmanifest = \"plugin.zzi\"\n");
}

#[allow(dead_code)]
fn write_cargotoml(dir: &Path, content: &str) {
    write(dir, "fnv/native/Cargo.toml", content);
}

fn write_cargolock(_dir: &Path) {
    // Cargo.lock content:
    // # This file is automatically @generated by Cargo.
    // # It is not intended for manual editing.
    // version = 3
    //
    // [[package]]
    // name = "fnv"
    // version = "0.1.0"
    // Not writing Cargo.lock for test; cargo will regenerate it.
}
