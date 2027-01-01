//! Phase D: `build`/`profile` command group extracted from `main.rs`.
//!
//! Contains `build_cmd`, `profile_cmd`, `build_full_with_training`,
//! `build_optimize_max`, `emit_ir_cmd`, and `split_train_args`.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use zz_build::{BuildMode, ReleaseOptions};
use zz_codegen::ClangProvider;
use zz_test_runner::enforce_project_zz;

use super::helpers::{extract_feature_flags, parse_flag_value, split_train_args};

/// `zz build [FLAGS] [<file>]`: always a native Clang binary.
///
/// Default (`zz build`): static self-contained binary (ThinLTO, DCE,
/// stripped). Falls back to dynamic with a note where static is
/// impossible (macOS targets, missing static system libraries);
/// explicit `--static` errors there instead. The Rust native runtime
/// links statically too (rlib, no RUNPATH — #303), so FFI programs
/// stay static.
/// `-p/--release/-O3` selects the dynamic optimized build; `--dynamic`
/// selects the fast dynamic debug build (`-O0 -g`). `--optimize` / `-O`
/// forces the HIR middle-end optimizer (on by default for release modes,
/// off for `--dynamic`).
/// Output (authoritative, no legacy duplicates): standalone builds place
/// `./<stem>` in the current working directory; project builds (file
/// omitted inside a project, or any source under a project) publish to
/// `<project-root>/bin/` named after `[package] name` (entry) or the
/// file stem (non-entry files). Bare `-o` renames inside that directory;
/// path-like `-o` is used as-is relative to the current directory.
/// (`zz run` without `--native` is the only command that executes
/// through the VM, leaving no build artifacts.)
pub(crate) fn build_cmd(args: &[String]) -> Result<(), String> {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "usage: zz build [-p|--release|-O3|--optimize|-O|--static|--dynamic|--full|--pgo|--optimize-max] [--target <triple>] [--cc <clang|zig>] [--embed <dir>] [--features <list>|--all-features] [-o <name>] [<file.zz>]\n\
             \n\
             compile a native binary (cached; defaults to a static self-contained build).\n\
             \n\
             MODES:\n  \
               (default)            static build (self-contained)\n  \
               -p, --release        optimized build (-O3 -flto=thin, dynamic, stripped)\n  \
               --dynamic            fast dynamic debug build (-O0 -g)\n  \
               --static             static build, explicit\n  \
               --full               max optimization (full LTO; with `-- <args>` runs PGO training first)\n  \
               --pgo                profile-guided optimization build\n  \
               --optimize-max       maximum optimization: full LTO + PGO use + native CPU + relaxed float\n\
             \n\
             FLAGS:\n  \
               --optimize, -O       HIR middle-end optimization (inlining + constant folding; default on for release modes)\n  \
               --target <triple>    cross-compile via clang --target=\n  \
               --cc <clang|zig>     select the Clang provider\n  \
               --embed <dir>        bake a static asset directory into the binary\n  \
               --features <list>    enable project features (comma-separated)\n  \
               --all-features       enable every declared [features] entry\n  \
               -o, --output <name>  name the output binary\n  \
               --verbose            print the exact clang command line\n  \
               -h, --help           show this help"
        );
        return Ok(());
    }
    if args.iter().any(|a| a == "--emit-ir") {
        return emit_ir_cmd(args);
    }
    // Feature gates (#488): strip before positional-path parsing so the
    // feature value never looks like a file, then thread the stripped
    // args into flag/positional parsing and the cache + loader.
    let (features, build_args) = extract_feature_flags(args)?;

    // Training args for `--full -- <program args>`: everything after the
    // first `--` belongs to the training run, never to flag parsing —
    // so the split happens before any flag is read. A bare `--` still
    // triggers the PGO pipeline (training with no args is valid).
    let dashdash = build_args.iter().position(|a| a == "--");
    let (flag_args, train_args) = split_train_args(&build_args);
    let flag_args: Vec<String> = flag_args.to_vec();

    // `--daemon`: delegate the build to the long-lived compilation server.
    // The daemon holds the checked program in memory across edits; the
    // frontend step is skipped entirely on no-change rebuilds.
    let use_daemon = flag_args.iter().any(|a| a == "--daemon");

    if flag_args.iter().any(|a| a == "--dev") {
        return Err(
            "`--dev` was removed: use `--dynamic` for the fast dynamic debug build\n\
             hint: drop --dev (default is static; -p/--release optimizes)"
                .to_string(),
        );
    }
    let release = flag_args
        .iter()
        .any(|a| a == "-p" || a == "--release" || a == "-O3");
    let is_static = flag_args.iter().any(|a| a == "--static");
    let is_dynamic = flag_args.iter().any(|a| a == "--dynamic");
    let is_full = flag_args.iter().any(|a| a == "--full");
    if is_static && is_dynamic {
        return Err("cannot combine `--static` and `--dynamic`\n\
             hint: drop one flag (default is static where possible)"
            .to_string());
    }
    if is_full && is_static {
        return Err("cannot combine `--full` and `--static`\n\
             hint: --full needs a dynamic link (full LTO + profile runtime); drop --static"
            .to_string());
    }
    if is_full && is_dynamic {
        return Err("cannot combine `--full` and `--dynamic`\n\
             hint: --full implies an optimized base; drop --dynamic"
            .to_string());
    }
    let is_pgo = flag_args.iter().any(|a| a == "--pgo");
    let is_optimize_max = flag_args.iter().any(|a| a == "--optimize-max");
    if is_full && is_pgo {
        return Err("cannot combine `--full` and `--pgo`\n\
             hint: --full runs its own instrument-train-optimize pipeline; pass training args after `--` instead"
            .to_string());
    }
    if is_optimize_max && (is_full || is_pgo || is_static || is_dynamic) {
        return Err(
            "cannot combine `--optimize-max` with `--full`, `--pgo`, `--static`, or `--dynamic`\n\
             hint: --optimize-max is a standalone max-optimization mode"
                .to_string(),
        );
    }
    let verbose = flag_args.iter().any(|a| a == "--verbose");
    let optimize = flag_args.iter().any(|a| a == "--optimize" || a == "-O");
    let allow_source_builds = flag_args.iter().any(|a| a == "--allow-source-builds");
    let allow_hooks = flag_args.iter().any(|a| a == "--allow-hooks");
    let target = parse_flag_value(&flag_args, "--target");
    let cc = parse_flag_value(&flag_args, "--cc");
    let embed = parse_flag_value(&flag_args, "--embed").map(PathBuf::from);
    let output = parse_flag_value(&flag_args, "--output")
        .or_else(|| parse_flag_value(&flag_args, "-o"))
        .map(PathBuf::from);
    if !train_args.is_empty() && !is_full {
        return Err("training args need `--full`\n\
             usage: zz build --release --full <file.zz> -- <program args>\n\
             hint: args after `--` run the PGO training workload"
            .to_string());
    }
    // Positional path: first non-flag arg, skipping values consumed by
    // `--target <triple>` / `--cc <name>` / `--embed <dir>` /
    // `-o <name>` (space form). Omitted inside a project: build the
    // conventional entry (`src/main.zz`, then `main.zz`).
    let mut skip_next = false;
    let path: String = match flag_args
        .iter()
        .find(|a| {
            if skip_next {
                skip_next = false;
                return false;
            }
            if a.to_string().as_str() == "--target"
                || a.to_string().as_str() == "--cc"
                || a.to_string().as_str() == "--embed"
                || a.to_string().as_str() == "-o"
                || a.to_string().as_str() == "--output"
            {
                skip_next = true;
                return false;
            }
            !a.starts_with('-')
        })
        .cloned() {
        Some(p) => p,
        None => super::helpers::resolve_run_entry(
            None,
            "zz build [-p|--release|-O3|--static|--dynamic|--full|--pgo] [--target <triple>] [--cc <clang|zig>] [--embed <dir>] [-o <name>] [<file.zz>]",
            "provide the path to a .zz file to build (or run inside a project)",
        )?,
    };
    let path = path.as_str();
    let p = Path::new(path);

    // Fail fast on an unsatisfied `[package] zz` compiler requirement.
    enforce_project_zz(p)?;
    zz_loader::validate_feature_selection(p, &features)?;

    // Default (no flags) is a static self-contained build; `--full`
    // selects max optimization (full LTO; plus PGO when training args
    // follow `--`); -p is the dynamic optimized build, --dynamic the
    // fast dynamic debug build. --static/--pgo select their own option
    // sets. Guards (PGO-cross, explicit-static-macOS) in validate()
    // apply uniformly; default-static downgrade paths (macOS, missing
    // static syslibs) fall back to dynamic with a note instead.
    let mode = if is_pgo {
        BuildMode::Pgo
    } else if is_static {
        BuildMode::Static
    } else if is_full {
        BuildMode::Full
    } else if is_optimize_max {
        BuildMode::OptimizeMax
    } else if release {
        BuildMode::Release
    } else if is_dynamic {
        BuildMode::Dev
    } else {
        BuildMode::Static
    };
    let allow_downgrade = mode == BuildMode::Static && !is_static;
    let mut provider = match cc.as_deref() {
        None => ClangProvider::Any,
        Some(name) => ClangProvider::parse(name).ok_or_else(|| {
            format!(
                "unknown --cc provider `{name}`\n\
                 hint: use --cc clang or --cc zig"
            )
        })?,
    };
    // PGO instrumentation requires a real Clang: zig cc accepts
    // -fprofile-generate/-fprofile-instr-generate for clang compatibility
    // but does not emit LLVM profile counters, so training produces zero
    // profile data and llvm-profdata merge fails with "no profile data
    // collected". Force system clang for PGO modes; reject --cc zig + PGO.
    // PGO actually happens for: `--pgo`, `--full -- <train args>`, and
    // `--optimize-max`. Plain `--full` (no `--`) is full LTO without PGO.
    let is_pgo_mode = is_pgo || (is_full && dashdash.is_some()) || is_optimize_max;
    match provider {
        ClangProvider::Zig if is_pgo_mode => {
            return Err(
                "PGO instrumentation requires system clang; zig cc does not emit profile counters\n\
                 hint: drop `--cc zig` (or use `--cc clang`) so `zz build --pgo` / `--full --` / \
                 `--optimize-max` can instrument the binary"
                    .to_string(),
            );
        }
        ClangProvider::Any if is_pgo_mode => {
            provider = ClangProvider::Clang;
        }
        _ => {}
    }
    let rel = ReleaseOptions {
        target,
        provider,
        verbose,
        embed,
        allow_source_builds,
        allow_hooks,
        allow_static_downgrade: allow_downgrade,
        output: output.clone(),
        features: features.clone(),
        observer: zz_build::ObserverSlot::default(),
        optimize: optimize.then_some(true),
    };
    let mode_str = match mode {
        BuildMode::Dev => "dev",
        BuildMode::Release => "release",
        BuildMode::Static => "static",
        BuildMode::Pgo | BuildMode::PgoUse => "pgo",
        BuildMode::Full | BuildMode::FullPgo => "full",
        BuildMode::OptimizeMax => "optimize-max",
    };
    // `--full -- <train args>`: max optimization with PGO —
    // instrument, train, merge, rebuild optimized (mirrors `zz profile`
    // phases but lands full-LTO output). Without train args the single
    // Full build below is the whole story.
    if is_full && dashdash.is_some() {
        return build_full_with_training(path, &rel, &train_args);
    }
    // `--optimize-max`: instrument, train (no args — standalone mode),
    // merge, rebuild optimized with full LTO + PGO use + native CPU +
    // relaxed float.
    if is_optimize_max {
        return build_optimize_max(path, &rel);
    }
    // Phased output (#629): one numbered, timed line per build step. The
    // header names the target — the package for a project build, the file
    // for a loose one — so `zz build` never shows an internal path.
    let target = zz_build::build_target(p);
    crate::ui::header(&format!("building {} ({mode_str})", target.label()));
    let progress = std::sync::Arc::new(crate::build_progress::BuildProgress::new(
        crate::build_progress::Style::Top,
    ));
    if use_daemon {
        let dest = crate::daemon::daemon_build(p, mode)?;
        crate::ui::ok(&format!("built {} (daemon)", dest.display()));
        println!("built {}", dest.display());
        return Ok(());
    }
    let rel = ReleaseOptions {
        observer: zz_build::ObserverSlot::new(progress.clone()),
        ..rel
    };
    // `build_release` probes the build cache first and short-circuits on a
    // hit (no frontend, no `[1/5]`), and otherwise runs the full pipeline
    // through `rel.observer` (`progress`) so all five steps render.
    let dest = zz_build::build_release(p, mode, &rel, None).map_err(|e| e.to_string())?;
    let meta = fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
    // A cache short-circuit never ran the pipeline: close step 5
    // explicitly so the output still names the published binary.
    progress.after_cache_hit(&dest, meta);
    crate::ui::ok(&format!(
        "built {} ({mode_str}, {})",
        dest.display(),
        crate::ui::human_bytes(meta)
    ));
    println!("built {}", dest.display());
    Ok(())
}

/// `zz build --release --full <file.zz> -- <program args>`: max
/// optimization with PGO — instrument, train, merge, rebuild optimized
/// with full LTO. Mirrors the `zz profile` phases below (same
/// training-run contract and `default.profdata` handling) but lands
/// `FullPgo` output instead of plain `PgoUse`.
fn build_full_with_training(
    path: &str,
    rel: &zz_build::ReleaseOptions,
    train_args: &[String],
) -> Result<(), String> {
    // Fail fast: merging needs llvm-profdata, and there is no point
    // spending a full instrumented build without it.
    if Command::new("llvm-profdata")
        .arg("--version")
        .output()
        .map(|o| !o.status.success())
        .unwrap_or(true)
    {
        return Err("llvm-profdata not found\n\
            hint: install LLVM tools (apt: llvm, brew: llvm) to use `--full -- <args>`"
            .to_string());
    }
    let p = Path::new(path);
    enforce_project_zz(p)?;

    // Same header rule as plain `zz build`: the package name, not the path.
    let target = zz_build::build_target(p);
    crate::ui::header(&format!("building {} (full+profile)", target.label()));
    // Both legs render their five steps indented under the outer
    // `[i/4]` pipeline (#629).
    let progress = Arc::new(crate::build_progress::BuildProgress::new(
        crate::build_progress::Style::Nested,
    ));
    let pgo_rel = ReleaseOptions {
        observer: zz_build::ObserverSlot::new(progress.clone()),
        ..rel.clone()
    };
    crate::ui::step(1, 4, "Instrumented build");
    let instrumented = zz_build::build_release(p, BuildMode::Pgo, &pgo_rel, None)?;
    crate::ui::ok("instrumented build done");

    crate::ui::step(2, 4, "Training run");
    let prof_dir = env::temp_dir().join(format!("zz-full-profile-{}", std::process::id()));
    if prof_dir.exists() {
        let _ = fs::remove_dir_all(&prof_dir);
    }
    fs::create_dir_all(&prof_dir).map_err(|e| format!("cannot create profile dir: {e}"))?;
    let profraw = prof_dir.join("zz.profraw");
    let status = Command::new(&instrumented)
        .args(train_args)
        .env("LLVM_PROFILE_FILE", &profraw)
        .status()
        .map_err(|e| format!("cannot run training binary: {e}"))?;
    if !status.success() {
        let _ = fs::remove_dir_all(&prof_dir);
        return Err(format!(
            "training run failed (exit {})\n\
              hint: the workload must succeed for profile data to be valid",
            status.code().unwrap_or(-1)
        ));
    }

    crate::ui::step(3, 4, "Merging profile");
    let mut raw_files: Vec<PathBuf> = fs::read_dir(&prof_dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("profraw"))
                .collect()
        })
        .unwrap_or_default();
    raw_files.sort();
    if raw_files.is_empty() {
        let _ = fs::remove_dir_all(&prof_dir);
        return Err("no profile data collected\n\
            hint: the training run must execute instrumented code (check its args)"
            .to_string());
    }
    let cwd = env::current_dir().map_err(|e| format!("cannot get cwd: {e}"))?;
    let profdata = cwd.join("default.profdata");
    let merge = Command::new("llvm-profdata")
        .arg("merge")
        .arg("-o")
        .arg(&profdata)
        .args(&raw_files)
        .output()
        .map_err(|e| format!("cannot run llvm-profdata: {e}"))?;
    let _ = fs::remove_dir_all(&prof_dir);
    if !merge.status.success() {
        return Err(format!(
            "llvm-profdata merge failed: {}\n\
              hint: inspect {} and retry",
            String::from_utf8_lossy(&merge.stderr).trim(),
            profdata.display()
        ));
    }

    crate::ui::step(4, 4, "Optimized build (full LTO + PGO)");
    let dest = match zz_build::build_release(p, BuildMode::FullPgo, &pgo_rel, None) {
        Ok(dest) => {
            let meta = fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
            progress.after_cache_hit(&dest, meta);
            crate::ui::ok(&format!(
                "built {} (full, {})",
                dest.display(),
                crate::ui::human_bytes(meta)
            ));
            dest
        }
        Err(e) => {
            return Err(format!(
                "{e}\nhint: {} left in place — fix and re-run to retry phase 2",
                profdata.display()
            ));
        }
    };
    let _ = fs::remove_file(&profdata);
    println!("built {}", dest.display());
    Ok(())
}

/// `zz build --optimize-max <file.zz>`: maximum optimization — instrument,
/// train (no args), merge, rebuild optimized with full LTO + PGO use +
/// native CPU + relaxed float.
fn build_optimize_max(path: &str, rel: &zz_build::ReleaseOptions) -> Result<(), String> {
    // Fail fast: merging needs llvm-profdata.
    if Command::new("llvm-profdata")
        .arg("--version")
        .output()
        .map(|o| !o.status.success())
        .unwrap_or(true)
    {
        return Err("llvm-profdata not found\n\
            hint: install LLVM tools (apt: llvm, brew: llvm) to use `--optimize-max`"
            .to_string());
    }
    let p = Path::new(path);
    enforce_project_zz(p)?;
    let target = zz_build::build_target(p);
    crate::ui::header(&format!("building {} (optimize-max)", target.label()));
    let progress = Arc::new(crate::build_progress::BuildProgress::new(
        crate::build_progress::Style::Nested,
    ));
    let pgo_rel = ReleaseOptions {
        observer: zz_build::ObserverSlot::new(progress.clone()),
        ..rel.clone()
    };
    crate::ui::step(1, 4, "Instrumented build");
    let instrumented = zz_build::build_release(p, BuildMode::Pgo, &pgo_rel, None)?;
    crate::ui::ok("instrumented build done");

    crate::ui::step(2, 4, "Training run");
    let prof_dir = env::temp_dir().join(format!("zz-om-profile-{}", std::process::id()));
    if prof_dir.exists() {
        let _ = fs::remove_dir_all(&prof_dir);
    }
    fs::create_dir_all(&prof_dir).map_err(|e| format!("cannot create profile dir: {e}"))?;
    let profraw = prof_dir.join("zz.profraw");
    let status = Command::new(&instrumented)
        .env("LLVM_PROFILE_FILE", &profraw)
        .status()
        .map_err(|e| format!("cannot run training binary: {e}"))?;
    if !status.success() {
        let _ = fs::remove_dir_all(&prof_dir);
        return Err(format!(
            "training run failed (exit {})\n\
              hint: the workload must succeed for profile data to be valid",
            status.code().unwrap_or(-1)
        ));
    }

    crate::ui::step(3, 4, "Merging profile");
    let mut raw_files: Vec<PathBuf> = fs::read_dir(&prof_dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("profraw"))
                .collect()
        })
        .unwrap_or_default();
    raw_files.sort();
    if raw_files.is_empty() {
        let _ = fs::remove_dir_all(&prof_dir);
        return Err("no profile data collected\n\
            hint: the training run must execute instrumented code"
            .to_string());
    }
    let cwd = env::current_dir().map_err(|e| format!("cannot get cwd: {e}"))?;
    let profdata = cwd.join("default.profdata");
    let merge = Command::new("llvm-profdata")
        .arg("merge")
        .arg("-o")
        .arg(&profdata)
        .args(&raw_files)
        .output()
        .map_err(|e| format!("cannot run llvm-profdata: {e}"))?;
    let _ = fs::remove_dir_all(&prof_dir);
    if !merge.status.success() {
        return Err(format!(
            "llvm-profdata merge failed: {}\n\
              hint: inspect {} and retry",
            String::from_utf8_lossy(&merge.stderr).trim(),
            profdata.display()
        ));
    }

    crate::ui::step(
        4,
        4,
        "Optimized build (full LTO + PGO + native CPU + relaxed float)",
    );
    // Tell build_release where to find the merged profile data so clang
    // uses -fprofile-use=<path> instead of -fprofile-use (which looks for
    // default.profdata in clang's CWD).
    env::set_var("ZZ_PGO_PROFILE", &profdata);
    let dest = match zz_build::build_release(p, BuildMode::OptimizeMax, &pgo_rel, None) {
        Ok(dest) => {
            let meta = fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
            progress.after_cache_hit(&dest, meta);
            crate::ui::ok(&format!(
                "built {} (optimize-max, {})",
                dest.display(),
                crate::ui::human_bytes(meta)
            ));
            dest
        }
        Err(e) => {
            env::remove_var("ZZ_PGO_PROFILE");
            return Err(format!(
                "{e}\nhint: {} left in place — fix and re-run to retry phase 2",
                profdata.display()
            ));
        }
    };
    env::remove_var("ZZ_PGO_PROFILE");
    let _ = fs::remove_file(&profdata);
    println!("built {}", dest.display());
    Ok(())
}

/// `zz profile [<file.zz>] [-- args]`: PGO end to end.
///
/// Phase 1 instruments (`-fprofile-generate`), the training run executes
/// with the given args, `llvm-profdata` merges coverage, and phase 2
/// rebuilds optimized (`-fprofile-use`). Profile files are cleaned up on
/// success; on failure they are left in place with a hint.
pub(crate) fn profile_cmd(args: &[String]) -> Result<(), String> {
    let (left, train_args) = split_train_args(args);
    let path: String = match left.iter().find(|a| !a.starts_with('-')).cloned() {
        Some(p) => p,
        None => super::helpers::resolve_run_entry(
            None,
            "zz profile [<file.zz>] [-- args]",
            "provide the path to a .zz file to profile (or run inside a project)",
        )?,
    };
    if left.iter().any(|a| a.starts_with('-')) {
        return Err("zz profile takes no build flags\n\
            hint: instrument + optimize modes are fixed; use `zz build` for custom flags"
            .to_string());
    }
    // Fail fast: merging needs llvm-profdata, and there is no point
    // spending a full instrumented build without it.
    if Command::new("llvm-profdata")
        .arg("--version")
        .output()
        .map(|o| !o.status.success())
        .unwrap_or(true)
    {
        return Err("llvm-profdata not found\n\
            hint: install LLVM tools (apt: llvm, brew: llvm) to use `zz profile`"
            .to_string());
    }
    let p = Path::new(path.as_str());
    let rel = ReleaseOptions::default();

    crate::ui::header(&format!("profiling {path}"));
    // Nested steps: the outer `[i/4]` pipeline owns the numbering (#629).
    let progress = Arc::new(crate::build_progress::BuildProgress::new(
        crate::build_progress::Style::Nested,
    ));
    let pgo_rel = ReleaseOptions {
        observer: zz_build::ObserverSlot::new(progress.clone()),
        ..rel.clone()
    };
    crate::ui::step(1, 4, "Instrumented build");
    let instrumented = zz_build::build_release(p, BuildMode::Pgo, &pgo_rel, None)?;
    crate::ui::ok("instrumented build done");

    crate::ui::step(2, 4, "Training run");
    let prof_dir = env::temp_dir().join(format!("zz-profile-{}", std::process::id()));
    if prof_dir.exists() {
        let _ = fs::remove_dir_all(&prof_dir);
    }
    fs::create_dir_all(&prof_dir).map_err(|e| format!("cannot create profile dir: {e}"))?;
    let profraw = prof_dir.join("zz.profraw");
    let status = Command::new(&instrumented)
        .args(&train_args)
        .env("LLVM_PROFILE_FILE", &profraw)
        .status()
        .map_err(|e| format!("cannot run training binary: {e}"))?;
    if !status.success() {
        let _ = fs::remove_dir_all(&prof_dir);
        return Err(format!(
            "training run failed (exit {})\n\
              hint: the workload must succeed for profile data to be valid",
            status.code().unwrap_or(-1)
        ));
    }

    crate::ui::step(3, 4, "Merging profile");
    let mut raw_files: Vec<PathBuf> = fs::read_dir(&prof_dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("profraw"))
                .collect()
        })
        .unwrap_or_default();
    raw_files.sort();
    if raw_files.is_empty() {
        let _ = fs::remove_dir_all(&prof_dir);
        return Err("no profile data collected\n\
            hint: the training run must execute instrumented code (check its args)"
            .to_string());
    }
    let cwd = env::current_dir().map_err(|e| format!("cannot get cwd: {e}"))?;
    let profdata = cwd.join("default.profdata");
    let merge = Command::new("llvm-profdata")
        .arg("merge")
        .arg("-o")
        .arg(&profdata)
        .args(&raw_files)
        .output()
        .map_err(|e| format!("cannot run llvm-profdata: {e}"))?;
    let _ = fs::remove_dir_all(&prof_dir);
    if !merge.status.success() {
        return Err(format!(
            "llvm-profdata merge failed: {}\n\
              hint: inspect {} and retry",
            String::from_utf8_lossy(&merge.stderr).trim(),
            profdata.display()
        ));
    }

    crate::ui::step(4, 4, "Optimized build");
    let dest = match zz_build::build_release(p, BuildMode::PgoUse, &pgo_rel, None) {
        Ok(dest) => {
            let meta = fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
            progress.after_cache_hit(&dest, meta);
            crate::ui::ok(&format!(
                "built {} (pgo, {})",
                dest.display(),
                crate::ui::human_bytes(meta)
            ));
            dest
        }
        Err(e) => {
            return Err(format!(
                "{e}\nhint: {} left in place — fix and re-run to retry phase 2",
                profdata.display()
            ));
        }
    };
    let _ = fs::remove_file(&profdata);
    println!("built {}", dest.display());
    Ok(())
}

/// `zz build --emit-ir -o <file.zzc> <file.zz>`: type-check, lower one
/// module to `.zzc`, and write it. Multi-module programs are rejected:
/// one `.zzc` holds exactly one module (multi-entry is future work).
fn emit_ir_cmd(args: &[String]) -> Result<(), String> {
    if args.iter().any(|a| a == "--") {
        return Err("training args need `--full`\n\
             usage: zz build --emit-ir -o <file.zzc> <file.zz>"
            .to_string());
    }
    let output = parse_flag_value(args, "--output")
        .or_else(|| parse_flag_value(args, "-o"))
        .map(PathBuf::from)
        .ok_or_else(|| {
            "missing output\n\n\
             usage: zz build --emit-ir -o <file.zzc> <file.zz>"
                .to_string()
        })?;
    // Positional path: first non-flag arg, skipping values consumed by
    // `--output` / `-o` / `--embed` / `--target` / `--cc` (space form).
    let mut skip_next = false;
    let path = args
        .iter()
        .find(|a| {
            if skip_next {
                skip_next = false;
                return false;
            }
            if a.to_string().as_str() == "--output"
                || a.to_string().as_str() == "-o"
                || a.to_string().as_str() == "--embed"
                || a.to_string().as_str() == "--target"
                || a.to_string().as_str() == "--cc"
                || a.to_string().as_str() == "--emit-ir"
            {
                if !a.starts_with("--emit-ir") {
                    skip_next = true;
                }
                return false;
            }
            !a.starts_with('-')
        })
        .ok_or_else(|| {
            "missing file argument\n\n\
             usage: zz build --emit-ir -o <file.zzc> <file.zz>"
                .to_string()
        })?;
    let prep = crate::commands::run::prepare_run(path, &[], None)?;
    if prep.programs.len() != 1 {
        return Err(format!(
            "zz: --emit-ir needs a single-module program, found {} modules\n\
             hint: multi-module .zzc is future work; run each module through --bytecode instead",
            prep.programs.len()
        ));
    }
    let native_names: Arc<HashSet<String>> =
        Arc::new(prep.interp.natives.keys().cloned().collect());
    let chunk = zz_runtime::vm::Compiler::compile_program_typed_with_resolutions(
        &prep.programs[0],
        prep.types.clone(),
        HashMap::new(),
        prep.structs.clone(),
        prep.enums.clone(),
        native_names,
        prep.resolutions.clone(),
    );
    let module = zz_ir::lower::lower_typed(&chunk, &prep.funcs)
        .map_err(|e| format!("zz: ir lower failed: {e}"))?;
    let bytes = zz_ir::codec::encode(&module);
    fs::write(&output, &bytes)
        .map_err(|e| format!("zz: cannot write {}: {e}", output.display()))?;
    eprintln!(
        "zz: wrote {} ({} bytes, {} funcs)",
        output.display(),
        bytes.len(),
        module.funcs.len()
    );
    Ok(())
}

#[cfg(test)]
mod profile_tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn splits_training_args() {
        let a = args(&["app.zz", "--", "input.txt", "--fast"]);
        let (left, train) = split_train_args(&a);
        assert_eq!(left, &["app.zz".to_string()]);
        assert_eq!(train, vec!["input.txt".to_string(), "--fast".to_string()]);
    }

    #[test]
    fn no_separator_means_no_training_args() {
        let a = args(&["app.zz"]);
        let (left, train) = split_train_args(&a);
        assert_eq!(left, &["app.zz".to_string()]);
        assert!(train.is_empty());
    }

    #[test]
    fn trailing_separator_is_empty() {
        let a = args(&["app.zz", "--"]);
        let (left, train) = split_train_args(&a);
        assert_eq!(left, &["app.zz".to_string()]);
        assert!(train.is_empty());
    }
}
