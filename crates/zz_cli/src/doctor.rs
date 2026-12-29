//! `zz doctor`: environment audit with fix hints.
//!
//! Checks the toolchain end to end — binary, C backend, shell integration
//! (reuses `setup --dry-run` state), git, and registry reachability — and
//! reports one grouped verdict. `zz doctor --fix` auto-runs `zz setup`
//! when shell integration is the problem.

use crate::{setup, ui};
use std::path::PathBuf;
use zz_codegen::compile::managed_zig_path;
use zz_codegen::ffi::{self as ffi, RtSource};

/// One check result.
struct Check {
    step: &'static str,
    ok: bool,
    line: String,
    hint: Option<String>,
}

fn pass(step: &'static str, line: impl Into<String>) -> Check {
    Check {
        step,
        ok: true,
        line: line.into(),
        hint: None,
    }
}

fn fail(step: &'static str, line: impl Into<String>, hint: impl Into<String>) -> Check {
    Check {
        step,
        ok: false,
        line: line.into(),
        hint: Some(hint.into()),
    }
}

/// `zz doctor [--fix]`.
pub fn run(args: &[String]) -> Result<(), String> {
    let fix = args.iter().any(|a| a == "--fix");
    ui::header("zz doctor");
    let mut checks: Vec<Check> = Vec::new();

    // 1. Binary.
    let version = env!("CARGO_PKG_VERSION");
    match std::env::current_exe() {
        Ok(exe) => {
            let dir = exe
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            // Writable install dir = future `zz upgrade` can work. Probe
            // with a real (empty, immediately removed) file: permission
            // bits alone lie on read-only mounts and under ACLs.
            let probe = exe
                .parent()
                .unwrap_or(std::path::Path::new("."))
                .join(".zz-write-test");
            let writable = std::fs::write(&probe, b"").is_ok();
            let _ = std::fs::remove_file(&probe);
            if writable {
                checks.push(pass("Binary", format!("zz v{version} at {dir} (writable)")));
            } else {
                checks.push(fail(
                    "Binary",
                    format!("zz v{version} at {dir} (read-only)"),
                    "upgrade will fail here — reinstall somewhere writable, e.g. ~/.zz/bin",
                ));
            }
        }
        Err(e) => checks.push(fail(
            "Binary",
            "cannot locate zz binary".to_string(),
            format!("current_exe failed: {e}"),
        )),
    }

    // 2. C backend.
    match zz_codegen::detect_clang_with(zz_codegen::ClangProvider::Any) {
        Some(clang) => {
            let ver = std::process::Command::new(&clang.path)
                .arg("--version")
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .and_then(|s| s.lines().next().map(str::to_string))
                .unwrap_or_default();
            let detail = if ver.is_empty() {
                clang.label.to_string()
            } else {
                format!("{} ({})", clang.label, ver.trim())
            };
            checks.push(pass("C backend", format!("clang backend: {detail}")));
        }
        None => checks.push(fail(
            "C backend",
            "no clang backend found".to_string(),
            "run `zz toolchain install` for a managed Zig backend, or install clang",
        )),
    }

    // Zig version (managed Zig C backend via `zz toolchain install`).
    if let Some(zig) = managed_zig_path() {
        let ver = std::process::Command::new(&zig)
            .arg("version")
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        if ver.is_empty() {
            checks.push(fail(
                "Zig backend",
                "zig binary present but reports no version".to_string(),
                "reinstall Zig via `zz toolchain install`",
            ));
        } else {
            checks.push(pass(
                "Zig backend",
                format!("zig {ver} at {}", zig.display()),
            ));
        }
    } else {
        checks.push(pass(
            "Zig backend",
            "no managed Zig (system clang is the C backend)".to_string(),
        ));
    }

    // 2b. Provider / target / ABI resolution (Phase 3: explicit provider→
    // triple→ABI mapping). Reports which provider would be selected, the
    // effective target triple, the Windows ABI, and whether the bundled or
    // system toolchain would be used.
    let host_triple = zz_codegen::host_triple();
    let provider_detected = zz_codegen::detect_clang_with(zz_codegen::ClangProvider::Any);
    let (provider_name, provider_zig, provider_path) = match &provider_detected {
        Some(c) => (c.label, c.zig, c.path.display().to_string()),
        None => ("none", false, "<not found>".to_string()),
    };
    let resolved =
        zz_codegen::ffi::resolve_target(zz_codegen::ClangProvider::Any, None, &host_triple);
    match &resolved {
        Ok(spec) => {
            let abi_str = spec
                .windows_abi
                .map(|a| a.label().to_string())
                .unwrap_or_else(|| "-".to_string());
            checks.push(pass(
                "Provider + target",
                format!(
                    "provider={provider_name} target={} abi={} compiler_target={}",
                    spec.triple,
                    abi_str,
                    spec.compiler_target.as_deref().unwrap_or("<host native>")
                ),
            ));
            // Bundled Zig availability (ships in release zips, preferred on Windows).
            if let Some(bundled) = zz_codegen::compile::bundled_zig_path() {
                let bver = std::process::Command::new(&bundled)
                    .arg("version")
                    .output()
                    .ok()
                    .and_then(|o| String::from_utf8(o.stdout).ok())
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();
                checks.push(pass(
                    "Bundled Zig",
                    format!("{} at {}", bver, bundled.display()),
                ));
            } else {
                checks.push(pass(
                    "Bundled Zig",
                    "none (not a release zip layout)".to_string(),
                ));
            }
            // System Clang availability.
            if provider_detected.is_some() && !provider_zig {
                checks.push(pass(
                    "System Clang",
                    format!("{} at {}", provider_name, provider_path),
                ));
            } else {
                // Check clang separately even if zig won detection.
                let has_clang = std::process::Command::new("clang")
                    .arg("--version")
                    .output()
                    .map(|o| o.status.success())
                    .unwrap_or(false);
                if has_clang {
                    checks.push(pass("System Clang", "clang found on PATH".to_string()));
                } else {
                    checks.push(fail(
                        "System Clang",
                        "clang not found on PATH".to_string(),
                        "install clang 18+ or use bundled Zig (`--cc zig`)",
                    ));
                }
            }
        }
        Err(e) => {
            checks.push(fail(
                "Provider + target",
                format!("target resolution failed: {e}"),
                "check `--cc` and `--target` flags, or install a C toolchain",
            ));
        }
    }

    // 3. Native runtime (AOT linking for `zz build` / `zz run --native`).
    // Check both debug and release profiles — AOT defaults to release, but
    // dev checkouts may only have debug built. Report per-profile status.
    // On Windows, check both MSVC and GNU ABI archives (both ship in one
    // release zip).
    let providers: Vec<(zz_codegen::ClangProvider, Option<&str>, &'static str)> = if cfg!(windows) {
        vec![
            (zz_codegen::ClangProvider::Clang, None, "MSVC"),
            (zz_codegen::ClangProvider::Zig, None, "GNU"),
        ]
    } else {
        vec![(zz_codegen::ClangProvider::Any, None, "-")]
    };
    let mut rt_sources: Vec<(bool, RtSource, PathBuf, &'static str, &'static str)> = Vec::new();
    for release in [false, true] {
        for (provider, target, abi_label) in &providers {
            match ffi::native_rt_resolution(*provider, *target, release, &["all".to_string()]) {
                Ok((lib, source, strategy)) => {
                    rt_sources.push((release, source, lib, strategy, abi_label));
                }
                Err(e) => {
                    let profile = if release { "release" } else { "debug" };
                    checks.push(fail(
                        "Native runtime",
                        format!(
                            "cannot locate native runtime archive ({profile}, {abi_label} ABI): {}",
                            e.0
                        ),
                        "set ZZ_NATIVE_RT_DIR or build from a source checkout",
                    ));
                }
            }
        }
    }
    let rt_source = rt_sources
        .iter()
        .find(|(_, source, _, _, _)| *source == RtSource::Prebuilt)
        .or_else(|| rt_sources.first())
        .map(|(_, source, _, _, _)| *source);

    for (release, source, lib, strategy, abi_label) in &rt_sources {
        let kind = match source {
            RtSource::Cargo => "cargo-built",
            RtSource::Cached => "cached",
            RtSource::Prebuilt => "prebuilt",
        };
        let profile = if *release { "release" } else { "debug" };
        checks.push(pass(
            "Native runtime",
            format!(
                "native runtime ({profile}, {abi_label} ABI): {kind} {} ({})",
                lib.display(),
                strategy
            ),
        ));
    }

    // Cargo availability (needed to build native runtime from source).
    // Only a hard failure when the runtime must be built from source
    // (RtSource::Cargo); with a prebuilt archive (release installs) cargo
    // is optional so this check is informational.
    match std::process::Command::new("cargo")
        .arg("--version")
        .output()
    {
        Ok(out) if out.status.success() => {
            let ver = String::from_utf8_lossy(&out.stdout)
                .lines()
                .next()
                .map(str::to_string)
                .unwrap_or_default();
            checks.push(pass("Cargo", format!("cargo {ver}")));
        }
        _ => match rt_source {
            Some(RtSource::Cargo) | None => checks.push(fail(
                "Cargo",
                "cargo not found".to_string(),
                "install Rust toolchain — needed to build libzz_native_rt.a from source",
            )),
            Some(RtSource::Prebuilt) => checks.push(pass(
                "Cargo",
                "cargo not found (optional — prebuilt native runtime ships with release)",
            )),
            Some(RtSource::Cached) => checks.push(pass(
                "Cargo",
                "cargo not found (optional — native runtime archive is cached)",
            )),
        },
    }

    // 4. Shell integration (same state as `zz setup --dry-run`).
    let st = setup::status();
    if !st.bin_exists {
        checks.push(fail(
            "Shell PATH",
            format!("{} missing", st.bin.display()),
            "run `zz setup` to create it",
        ));
    } else if !st.on_path {
        if st.shells.iter().all(|s| s.rc_wired) {
            checks.push(pass(
                "Shell PATH",
                "~/.zz/bin wired (restart shell to activate)".to_string(),
            ));
        } else {
            checks.push(fail(
                "Shell PATH",
                "~/.zz/bin not on PATH".to_string(),
                "run `zz setup`, then restart your shell",
            ));
        }
    } else {
        checks.push(pass("Shell PATH", "~/.zz/bin on PATH".to_string()));
    }
    let stale: Vec<&str> = st
        .shells
        .iter()
        .filter(|s| s.rc_wired && !s.completion_installed)
        .map(|s| s.shell)
        .collect();
    if stale.is_empty() {
        checks.push(pass(
            "Completions",
            "shell completions installed".to_string(),
        ));
    } else {
        checks.push(fail(
            "Completions",
            format!("stale completions: {}", stale.join(", ")),
            "run `zz setup` to refresh them",
        ));
    }

    // 4. git (git deps + `zz new` scaffolding).
    match std::process::Command::new("git").arg("--version").output() {
        Ok(out) if out.status.success() => {
            let ver = String::from_utf8_lossy(&out.stdout).trim().to_string();
            checks.push(pass("git", ver));
        }
        _ => checks.push(fail(
            "git",
            "git not found".to_string(),
            "install git — needed for git dependencies and `zz new`",
        )),
    }

    // 5. Registry reachability (short timeout, read-only probe).
    let base = zz_pm::remote::registry_base();
    let reachable = zz_pm::remote::RegistryClient::new(&base)
        .search("zz", 1)
        .is_ok();
    if reachable {
        checks.push(pass("Registry", format!("registry reachable ({base})")));
    } else {
        checks.push(fail(
            "Registry",
            format!("registry unreachable ({base})"),
            "check your network or ZZ_REGISTRY — `zz add`/`install` need it",
        ));
    }

    // 6. Cache size. Unit objects are content-addressed by the exact
    // translation unit, so they are shared between projects (and survive
    // user-code edits) — report them separately to make reuse auditable.
    let cache = zz_pm::paths::cache_objects_dir();
    let (entries, bytes) = zz_pm::paths::dir_usage(&cache);
    let (unit_objects, unit_bytes) = zz_pm::paths::dir_usage(&cache.join("units"));
    if unit_objects == 0 {
        checks.push(pass(
            "Cache",
            format!(
                "build cache: {entries} entries ({})",
                ui::human_bytes(bytes)
            ),
        ));
    } else {
        checks.push(pass(
            "Cache",
            format!(
                "build cache: {entries} entries ({}), {unit_objects} unit objects ({}) reusable across projects",
                ui::human_bytes(bytes),
                ui::human_bytes(unit_bytes),
            ),
        ));
    }

    // Report.
    let mut failed = 0u32;
    for (i, c) in checks.iter().enumerate() {
        ui::step(i + 1, checks.len(), c.step);
        if c.ok {
            ui::ok(&c.line);
        } else {
            failed += 1;
            ui::warn(&c.line);
            if let Some(h) = &c.hint {
                eprintln!("      hint: {h}");
            }
        }
    }

    if failed == 0 {
        println!("doctor: all {} checks passed", checks.len());
        return Ok(());
    }
    if fix {
        let integration_broken = !st.bin_exists
            || (!st.on_path && !st.shells.iter().all(|s| s.rc_wired))
            || st
                .shells
                .iter()
                .any(|s| s.rc_wired && !s.completion_installed);
        if integration_broken {
            ui::header("doctor --fix: running setup");
            setup::run(&[])?;
            println!("doctor: re-run `zz doctor` after restarting your shell");
            return Ok(());
        }
    }
    Err(format!(
        "doctor: {failed} of {} checks failed",
        checks.len()
    ))
}

#[cfg(test)]
mod tests {
    use zz_pm::paths::dir_usage;

    #[test]
    fn usage_counts_files() {
        let dir = std::env::temp_dir().join(format!("zz_doctor_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("a"), "1234").unwrap();
        std::fs::write(dir.join("sub").join("b"), "123456").unwrap();
        let (entries, bytes) = dir_usage(&dir);
        assert_eq!(entries, 2);
        assert_eq!(bytes, 10);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn usage_missing_dir_is_empty() {
        assert_eq!(
            dir_usage(std::path::Path::new("/nonexistent-zz-dir")),
            (0, 0)
        );
    }
}
